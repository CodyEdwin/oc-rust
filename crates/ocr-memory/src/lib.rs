//! Per-project SQLite memory for `ocr`, modelled on Cody Reichenbach's
//! `opencode-memory` plugin.
//!
//! Every workspace gets its own database outside the repository (so memory
//! writes never dirty git or invalidate lifecycle evidence):
//!
//! ```text
//! <data_dir>/memory/registry.db
//! <data_dir>/memory/projects/<project-key>/memory.db
//! ```
//!
//! `project-key` is the first 16 hex characters of SHA-256 over the canonical
//! workspace path. The active session and every model call use the bounded
//! [`MemoryStore::digest`] (also injected into the system prompt), and every
//! agent can call the `memory` tool for remember/recall/get/list/update/
//! archive/restore/status/recap/sync_lifecycle.

use chrono::{SecondsFormat, Utc};
use ocr_config::paths::Paths;
use ocr_lifecycle::Lifecycle;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Maximum stored memory content in characters.
pub const MAX_CONTENT_CHARS: usize = 20_000;
/// Default digest size injected into model context.
pub const DEFAULT_DIGEST_CHARS: usize = 4_500;
/// Kinds highlighted in tool descriptions and documentation.
pub const MEMORY_KINDS: &[&str] = &[
    "note",
    "fact",
    "decision",
    "preference",
    "convention",
    "task",
    "progress",
    "handoff",
    "lifecycle",
    "learning",
    "snippet",
    "question",
    "reference",
];

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors from memory storage or tool actions.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// SQLite failure.
    #[error("memory database error: {0}")]
    Db(#[from] rusqlite::Error),
    /// Filesystem failure.
    #[error("memory filesystem error at {path}: {source}")]
    Io {
        /// Involved path.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Invalid action input.
    #[error("{0}")]
    Invalid(String),
    /// Requested memory id does not exist.
    #[error("memory not found: {0}")]
    NotFound(String),
}

/// A stored memory record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Memory {
    /// Stable id (`mem_<hex>_<hex>`).
    pub id: String,
    /// Kind slug (`note`, `decision`, `handoff`, ...).
    pub kind: String,
    /// Short title.
    pub title: String,
    /// Full content.
    pub content: String,
    /// Lowercase tags.
    pub tags: Vec<String>,
    /// Importance 1-5.
    pub importance: i64,
    /// Pinned memories are always injected into context.
    pub pinned: bool,
    /// `manual` or `lifecycle`.
    pub source: String,
    /// Unique reference for lifecycle-synced records.
    pub source_ref: Option<String>,
    /// Originating session, when known.
    pub session_id: Option<String>,
    /// Related lifecycle run, when known.
    pub lifecycle_run_id: Option<String>,
    /// Creation timestamp (ISO-8601 UTC).
    pub created_at: String,
    /// Last update timestamp (ISO-8601 UTC).
    pub updated_at: String,
    /// Last recall/get timestamp.
    pub last_accessed_at: Option<String>,
    /// Number of times recalled or fetched.
    pub access_count: i64,
    /// Soft-deleted flag.
    pub archived: bool,
    /// True when remember matched an existing active memory and refreshed it.
    #[serde(skip)]
    pub deduplicated: bool,
}

/// Input for [`MemoryStore::remember`].
#[derive(Clone, Debug, Default)]
pub struct RememberInput {
    /// Required memory text.
    pub content: String,
    /// Optional title (derived from content when absent).
    pub title: Option<String>,
    /// Optional kind.
    pub kind: Option<String>,
    /// Optional tags.
    pub tags: Vec<String>,
    /// Importance 1-5 (default 3).
    pub importance: Option<i64>,
    /// Pin into always-on context.
    pub pinned: Option<bool>,
    /// Attach to a lifecycle run.
    pub run_id: Option<String>,
    /// Originating session id.
    pub session_id: Option<String>,
    /// `manual` (default) or `lifecycle`.
    pub source: Option<String>,
    /// Unique source reference for upserts.
    pub source_ref: Option<String>,
}

/// Filter and ranking input for recall/list.
#[derive(Clone, Debug, Default)]
pub struct SearchInput {
    /// Optional full-text-ish query (all query terms are searched; more matches rank higher).
    pub query: Option<String>,
    /// Filter by exact kind.
    pub kind: Option<String>,
    /// Filter by tag.
    pub tag: Option<String>,
    /// Filter by pinned state.
    pub pinned: Option<bool>,
    /// Filter by lifecycle run.
    pub run_id: Option<String>,
    /// Include archived memories.
    pub include_archived: bool,
    /// Maximum results (1-50; defaults 8 with query, 20 without).
    pub limit: Option<usize>,
    /// Update access stats for returned records.
    pub touch: bool,
}

/// Patch for [`MemoryStore::update`].
#[derive(Clone, Debug, Default)]
pub struct UpdateInput {
    /// Optional new title.
    pub title: Option<String>,
    /// Optional new content.
    pub content: Option<String>,
    /// Optional new kind.
    pub kind: Option<String>,
    /// Optional replacement tags.
    pub tags: Option<Vec<String>>,
    /// Optional importance.
    pub importance: Option<i64>,
    /// Optional pinned flag.
    pub pinned: Option<bool>,
}

/// Summary of a lifecycle sync.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncSummary {
    /// Number of state files found.
    pub scanned: usize,
    /// Memories created.
    pub created: usize,
    /// Existing memories updated.
    pub updated: usize,
    /// Existing memories unchanged.
    pub unchanged: usize,
    /// Directories scanned.
    pub dirs: Vec<String>,
}

/// Handle to one project's memory database.
pub struct MemoryStore {
    /// Canonical workspace path.
    pub workspace: PathBuf,
    /// 16-hex project key.
    pub project_key: String,
    /// Project directory name.
    pub project_name: String,
    /// Directory containing registry and project databases.
    pub data_dir: PathBuf,
    /// This project's database path.
    pub db_path: PathBuf,
    /// SQLite connection (single-threaded; wrap in a mutex for async use).
    pub conn: Connection,
}

impl MemoryStore {
    /// Open (creating if needed) the memory database for `workspace`.
    pub fn open(workspace: &Path, paths: &Paths) -> Result<Self, MemoryError> {
        let workspace_canon = fs::canonicalize(workspace).unwrap_or_else(|_| absolute_path(workspace));
        let key = project_key(&workspace_canon);
        let data_dir = memory_data_dir(paths);
        let project_dir = data_dir.join("projects").join(&key);
        fs::create_dir_all(&project_dir).map_err(|source| MemoryError::Io {
            path: project_dir.clone(),
            source,
        })?;
        let db_path = project_dir.join("memory.db");
        let conn = Connection::open(&db_path)?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        let _ = conn.pragma_update(None, "synchronous", "NORMAL");
        // Keep SQLite's page cache small: the default is 2000 KiB (about 2 MiB) per
        // connection, which is a quarter of this process' whole idle footprint and far
        // more than a per-project memory table ever needs. -256 = 256 KiB, enough for
        // the digest query and a couple of writes without spilling to disk.
        let _ = conn.pragma_update(None, "cache_size", -256);
        conn.execute_batch(PROJECT_SCHEMA)?;
        let project_name = workspace_canon
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("project")
            .to_string();
        let now = now_iso();
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', '1')",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('project_key', ?1)",
            params![key],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('project_path', ?1)",
            params![workspace_canon.to_string_lossy()],
        )?;

        // Shared registry of projects (best effort; never blocks memory use).
        let registry_path = data_dir.join("registry.db");
        if let Ok(registry) = Connection::open(&registry_path) {
            // Same page-cache cap as the project DB: the registry is opened on every
            // startup and only ever does one upsert, so SQLite's 2 MiB default cache is
            // pure resident memory for nothing.
            let _ = registry.pragma_update(None, "cache_size", -256);
            let _ = registry.execute_batch(REGISTRY_SCHEMA);
            let _ = registry.execute(
                "INSERT INTO projects (key, name, path, db_path, created_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)
                 ON CONFLICT(key) DO UPDATE SET name = excluded.name, path = excluded.path,
                   db_path = excluded.db_path, last_seen_at = excluded.last_seen_at",
                params![
                    key,
                    project_name,
                    workspace_canon.to_string_lossy(),
                    db_path.to_string_lossy(),
                    now
                ],
            );
        }
        Ok(Self {
            workspace: workspace_canon,
            project_key: key,
            project_name,
            data_dir,
            db_path,
            conn,
        })
    }

    /// Store a memory, deduplicating manual memories by kind + normalized content
    /// and upserting lifecycle memories by `source_ref`.
    pub fn remember(&mut self, input: RememberInput) -> Result<Memory, MemoryError> {
        let content = validate_content(&input.content)?;
        let kind = sanitize_kind(input.kind.as_deref().unwrap_or("note"));
        let title = input
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| truncate_chars(t, 120))
            .unwrap_or_else(|| derive_title(&content));
        let tags = normalize_tags(&input.tags);
        let importance = input.importance.unwrap_or(3).clamp(1, 5);
        let pinned = input.pinned.unwrap_or(false);
        let source = input.source.unwrap_or_else(|| "manual".into());
        let session_id = input.session_id;
        let run_id = input.run_id;
        let now = now_iso();

        if let Some(source_ref) = input.source_ref.as_deref().filter(|s| !s.trim().is_empty()) {
            return self.upsert_by_source_ref(
                source_ref,
                &kind,
                &title,
                &content,
                &tags,
                importance,
                pinned,
                &source,
                session_id.as_deref(),
                run_id.as_deref(),
                &now,
            );
        }

        let fingerprint = fingerprint(&kind, &content);
        let existing = self
            .conn
            .query_row(
                "SELECT id FROM memories WHERE fingerprint = ?1 AND archived = 0 LIMIT 1",
                params![fingerprint],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let old = self
                .get(&id, false)?
                .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
            let mut merged_tags: BTreeSet<String> = old.tags.iter().cloned().collect();
            merged_tags.extend(tags);
            // Refresh metadata while keeping the original content (they normalize equal).
            let new_title = if input
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .is_some()
            {
                title
            } else {
                old.title
            };
            self.conn.execute(
                "UPDATE memories SET title = ?1, tags = ?2, importance = ?3, pinned = ?4,
                   session_id = COALESCE(?5, session_id), lifecycle_run_id = COALESCE(?6, lifecycle_run_id),
                   updated_at = ?7 WHERE id = ?8",
                params![
                    new_title,
                    json_tags(&merged_tags.into_iter().collect::<Vec<_>>()),
                    importance.max(old.importance),
                    old.pinned || pinned,
                    session_id,
                    run_id,
                    now,
                    id
                ],
            )?;
            self.event(
                "memory.remembered",
                &format!("refreshed [{kind}] {id}"),
                session_id.as_deref(),
                run_id.as_deref(),
            )?;
            let mut memory = self
                .get(&id, false)?
                .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
            memory.deduplicated = true;
            return Ok(memory);
        }

        let id = new_id();
        self.conn.execute(
            "INSERT INTO memories (id, kind, title, content, tags, importance, pinned, source, source_ref,
               session_id, lifecycle_run_id, fingerprint, created_at, updated_at, access_count, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10, ?11, ?12, ?12, 0, 0)",
            params![
                id,
                kind,
                title,
                content,
                json_tags(&tags),
                importance,
                pinned as i64,
                source,
                session_id,
                run_id,
                fingerprint,
                now
            ],
        )?;
        self.event(
            "memory.remembered",
            &format!("remembered [{kind}] {title}"),
            session_id.as_deref(),
            run_id.as_deref(),
        )?;
        self.get(&id, false)?.ok_or_else(|| MemoryError::NotFound(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_by_source_ref(
        &mut self,
        source_ref: &str,
        kind: &str,
        title: &str,
        content: &str,
        tags: &[String],
        importance: i64,
        pinned: bool,
        source: &str,
        session_id: Option<&str>,
        run_id: Option<&str>,
        now: &str,
    ) -> Result<Memory, MemoryError> {
        let existing: Option<(String, String, String, String, i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT id, title, content, tags, importance, pinned, archived FROM memories WHERE source_ref = ?1",
                params![source_ref],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, old_title, old_content, old_tags, old_importance, old_pinned, old_archived)) =
            existing
        {
            let same = old_title == title
                && old_content == content
                && old_tags == json_tags(tags)
                && old_importance == importance
                && old_pinned == i64::from(pinned)
                && old_archived == 0
                && run_id
                    .map(|r| self.lifecycle_run_of(&id).ok().flatten().as_deref() == Some(r))
                    .unwrap_or(true);
            if same {
                let memory = self
                    .get(&id, false)?
                    .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
                return Ok(memory);
            }
            self.conn.execute(
                "UPDATE memories SET kind = ?1, title = ?2, content = ?3, tags = ?4, importance = ?5,
                   pinned = ?6, archived = 0, fingerprint = ?7, session_id = COALESCE(?8, session_id),
                   lifecycle_run_id = COALESCE(?9, lifecycle_run_id), updated_at = ?10 WHERE id = ?11",
                params![
                    kind,
                    title,
                    content,
                    json_tags(tags),
                    importance,
                    pinned as i64,
                    fingerprint(kind, content),
                    session_id,
                    run_id,
                    now,
                    id
                ],
            )?;
            self.event(
                "memory.updated",
                &format!("synced [{kind}] {title}"),
                session_id,
                run_id,
            )?;
            let mut memory = self
                .get(&id, false)?
                .ok_or_else(|| MemoryError::NotFound(id.clone()))?;
            memory.deduplicated = true;
            return Ok(memory);
        }
        let id = new_id();
        self.conn.execute(
            "INSERT INTO memories (id, kind, title, content, tags, importance, pinned, source, source_ref,
               session_id, lifecycle_run_id, fingerprint, created_at, updated_at, access_count, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, ?12, 0, 0)",
            params![
                id,
                kind,
                title,
                content,
                json_tags(tags),
                importance,
                pinned as i64,
                source,
                source_ref,
                session_id,
                run_id,
                now
            ],
        )?;
        self.event(
            "memory.remembered",
            &format!("remembered [{kind}] {title}"),
            session_id,
            run_id,
        )?;
        self.get(&id, false)?.ok_or_else(|| MemoryError::NotFound(id))
    }

    fn lifecycle_run_of(&self, id: &str) -> rusqlite::Result<Option<String>> {
        self.conn.query_row(
            "SELECT lifecycle_run_id FROM memories WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
    }

    /// Fetch one memory in full, optionally updating access stats.
    pub fn get(&mut self, id: &str, touch: bool) -> Result<Option<Memory>, MemoryError> {
        let mut memory = self
            .conn
            .query_row("SELECT * FROM memories WHERE id = ?1", params![id], row_to_memory)
            .optional()?;
        if let Some(m) = &mut memory {
            if touch {
                let now = now_iso();
                self.conn.execute(
                    "UPDATE memories SET access_count = access_count + 1, last_accessed_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
                m.access_count += 1;
                m.last_accessed_at = Some(now);
            }
        }
        Ok(memory)
    }

    /// Search or list memories with filters, ranking and optional access-stat updates.
    pub fn search(&mut self, input: &SearchInput) -> Result<Vec<Memory>, MemoryError> {
        let limit = input
            .limit
            .unwrap_or(if input.query.is_some() { 8 } else { 20 })
            .clamp(1, 50);
        let mut sql = String::from("SELECT * FROM memories WHERE 1=1");
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if !input.include_archived {
            sql.push_str(" AND archived = 0");
        }
        if let Some(kind) = input.kind.as_deref().filter(|k| !k.trim().is_empty()) {
            sql.push_str(" AND kind = ?");
            values.push(sanitize_kind(kind).into());
        }
        if let Some(pinned) = input.pinned {
            sql.push_str(" AND pinned = ?");
            values.push((pinned as i64).into());
        }
        if let Some(run) = input.run_id.as_deref().filter(|r| !r.trim().is_empty()) {
            sql.push_str(" AND lifecycle_run_id = ?");
            values.push(run.trim().to_string().into());
        }
        sql.push_str(" ORDER BY pinned DESC, importance DESC, updated_at DESC");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values.iter()), row_to_memory)?;
        let mut memories: Vec<Memory> = rows.collect::<Result<Vec<_>, _>>()?;

        if let Some(tag) = input
            .tag
            .as_deref()
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
        {
            memories.retain(|m| m.tags.contains(&tag));
        }
        let terms: Vec<String> = input
            .query
            .as_deref()
            .map(|q| q.to_lowercase().split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        if !terms.is_empty() {
            memories.retain(|m| {
                let haystack = format!("{} {} {}", m.title, m.content, m.tags.join(" ")).to_lowercase();
                terms.iter().any(|term| haystack.contains(term))
            });
            memories.sort_by(|a, b| {
                let score = |m: &Memory| {
                    let haystack = format!("{} {} {}", m.title, m.content, m.tags.join(" ")).to_lowercase();
                    terms
                        .iter()
                        .filter(|term| haystack.contains(term.as_str()))
                        .count()
                };
                b.pinned
                    .cmp(&a.pinned)
                    .then_with(|| score(b).cmp(&score(a)))
                    .then_with(|| b.importance.cmp(&a.importance))
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
            });
        }
        memories.truncate(limit);
        if input.touch && !memories.is_empty() {
            let now = now_iso();
            for memory in &mut memories {
                self.conn.execute(
                    "UPDATE memories SET access_count = access_count + 1, last_accessed_at = ?1 WHERE id = ?2",
                    params![now, memory.id],
                )?;
                memory.access_count += 1;
                memory.last_accessed_at = Some(now.clone());
            }
        }
        Ok(memories)
    }

    /// Edit fields of an existing memory.
    pub fn update(&mut self, id: &str, patch: UpdateInput) -> Result<Memory, MemoryError> {
        let old = self
            .get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))?;
        let empty_patch = patch.title.is_none()
            && patch.content.is_none()
            && patch.kind.is_none()
            && patch.tags.is_none()
            && patch.importance.is_none()
            && patch.pinned.is_none();
        if empty_patch {
            return Err(MemoryError::Invalid(
                "memory update requires at least one of title, content, kind, tags, importance, pinned"
                    .into(),
            ));
        }
        let content = match patch.content {
            Some(value) => validate_content(&value)?,
            None => old.content.clone(),
        };
        let kind = patch
            .kind
            .as_deref()
            .map(sanitize_kind)
            .unwrap_or(old.kind.clone());
        let title = patch
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| truncate_chars(t, 120))
            .unwrap_or(old.title.clone());
        let tags = patch.tags.map(|t| normalize_tags(&t)).unwrap_or(old.tags.clone());
        let importance = patch.importance.unwrap_or(old.importance).clamp(1, 5);
        let pinned = patch.pinned.unwrap_or(old.pinned);
        let now = now_iso();
        let fingerprint = if kind == old.kind && content == old.content {
            None
        } else {
            Some(fingerprint(&kind, &content))
        };
        if let Some(fp) = &fingerprint {
            let duplicate: Option<String> = self
                .conn
                .query_row(
                    "SELECT id FROM memories WHERE fingerprint = ?1 AND archived = 0 AND id != ?2 LIMIT 1",
                    params![fp, id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(other) = duplicate {
                return Err(MemoryError::Invalid(format!(
                    "update would duplicate active memory {other}"
                )));
            }
        }
        self.conn.execute(
            "UPDATE memories SET kind = ?1, title = ?2, content = ?3, tags = ?4, importance = ?5, pinned = ?6,
               fingerprint = COALESCE(?7, fingerprint), updated_at = ?8 WHERE id = ?9",
            params![kind, title, content, json_tags(&tags), importance, pinned as i64, fingerprint, now, id],
        )?;
        self.event(
            "memory.updated",
            &format!("updated [{kind}] {title}"),
            old.session_id.as_deref(),
            old.lifecycle_run_id.as_deref(),
        )?;
        self.get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))
    }

    /// Soft-delete a memory (unpins it).
    pub fn archive(&mut self, id: &str) -> Result<Memory, MemoryError> {
        let old = self
            .get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))?;
        self.conn.execute(
            "UPDATE memories SET archived = 1, pinned = 0, updated_at = ?1 WHERE id = ?2",
            params![now_iso(), id],
        )?;
        self.event(
            "memory.archived",
            &format!("archived [{}] {}", old.kind, old.title),
            old.session_id.as_deref(),
            old.lifecycle_run_id.as_deref(),
        )?;
        self.get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))
    }

    /// Restore an archived memory.
    pub fn restore(&mut self, id: &str) -> Result<Memory, MemoryError> {
        let old = self
            .get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))?;
        self.conn.execute(
            "UPDATE memories SET archived = 0, updated_at = ?1 WHERE id = ?2",
            params![now_iso(), id],
        )?;
        self.event(
            "memory.restored",
            &format!("restored [{}] {}", old.kind, old.title),
            old.session_id.as_deref(),
            old.lifecycle_run_id.as_deref(),
        )?;
        self.get(id, false)?
            .ok_or_else(|| MemoryError::NotFound(id.to_string()))
    }

    /// Counts and health information.
    pub fn status(&self) -> Result<MemoryStatus, MemoryError> {
        let count =
            |sql: &str| -> Result<i64, MemoryError> { Ok(self.conn.query_row(sql, [], |row| row.get(0))?) };
        let total = count("SELECT COUNT(*) FROM memories WHERE archived = 0")?;
        let pinned = count("SELECT COUNT(*) FROM memories WHERE archived = 0 AND pinned = 1")?;
        let archived = count("SELECT COUNT(*) FROM memories WHERE archived = 1")?;
        let mut by_kind = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT kind, COUNT(*) FROM memories WHERE archived = 0 GROUP BY kind ORDER BY COUNT(*) DESC, kind",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
            for row in rows {
                by_kind.push(row?);
            }
        }
        let last_sync = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'lifecycle_last_sync'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(MemoryStatus {
            project_name: self.project_name.clone(),
            project_path: self.workspace.display().to_string(),
            project_key: self.project_key.clone(),
            db_path: self.db_path.display().to_string(),
            data_dir: self.data_dir.display().to_string(),
            total,
            pinned,
            archived,
            by_kind,
            last_lifecycle_sync: last_sync,
        })
    }

    /// Re-read lifecycle artifacts (`.ocr/lifecycle` and `.opencode/lifecycle`)
    /// into memories: one `lifecycle` status memory per run, one `decision`
    /// memory per decision, and a pinned `handoff` memory when `handoff.md` exists.
    pub fn sync_lifecycle(&mut self) -> Result<SyncSummary, MemoryError> {
        let mut summary = SyncSummary::default();
        let mut run_ids = Vec::new();
        for dir in [".ocr/lifecycle", ".opencode/lifecycle"] {
            if !self.workspace.join(dir).is_dir() {
                continue;
            }
            summary.dirs.push(dir.to_string());
            run_ids.extend(self.sync_lifecycle_dir(&self.workspace.join(dir), &mut summary)?);
        }
        self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('lifecycle_last_sync', ?1)",
            params![now_iso()],
        )?;
        if !run_ids.is_empty() {
            self.event(
                "lifecycle.synced",
                &format!("synced {} lifecycle run(s)", run_ids.len()),
                None,
                None,
            )?;
        }
        Ok(summary)
    }

    fn sync_lifecycle_dir(
        &mut self,
        dir: &Path,
        summary: &mut SyncSummary,
    ) -> Result<Vec<String>, MemoryError> {
        let runs_dir = dir.join("runs");
        let Ok(entries) = fs::read_dir(&runs_dir) else {
            return Ok(Vec::new());
        };
        let mut run_dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir())
            .collect();
        run_dirs.sort();
        let mut seen = Vec::new();
        for run_dir in run_dirs {
            let state_path = run_dir.join("state.json");
            let Ok(text) = fs::read_to_string(&state_path) else {
                continue;
            };
            let Ok(state) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            summary.scanned += 1;
            let run_id = state
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| run_dir.file_name().and_then(|n| n.to_str()).map(str::to_string))
                .unwrap_or_else(|| "run".into());
            seen.push(run_id.clone());
            let now = now_iso();
            let title = state
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Lifecycle run");
            let goal = state.get("goal").and_then(Value::as_str).unwrap_or("");
            let phase = state.get("phase").and_then(Value::as_str).unwrap_or("?");
            let status = state.get("status").and_then(Value::as_str).unwrap_or("?");
            let target = state.get("target").and_then(Value::as_str).unwrap_or("released");
            let mut lines = vec![
                format!("Run: {run_id} · {title}"),
                format!("Goal: {goal}"),
                format!("Phase: {phase} · Status: {status} · Target: {target}"),
            ];
            if let Some(brief) = state.get("brief").and_then(Value::as_str) {
                lines.push(format!("Brief: {}", truncate_chars(brief, 600)));
            }
            if let Some(plan) = state.get("summary").and_then(Value::as_str) {
                lines.push(format!("Summary: {}", truncate_chars(plan, 600)));
            }
            if let Some(tasks) = state.get("tasks").and_then(Value::as_array) {
                let open: Vec<String> = tasks
                    .iter()
                    .filter(|t| !matches!(t.get("status").and_then(Value::as_str), Some("done" | "skipped")))
                    .map(|t| {
                        format!(
                            "{} [{}] {}",
                            t.get("id").and_then(Value::as_str).unwrap_or("?"),
                            t.get("status").and_then(Value::as_str).unwrap_or("?"),
                            t.get("title").and_then(Value::as_str).unwrap_or("")
                        )
                    })
                    .collect();
                if !open.is_empty() {
                    lines.push(format!("Open tasks ({}): {}", open.len(), open.join("; ")));
                } else {
                    lines.push(format!("Tasks: all {} done/skipped", tasks.len()));
                }
            }
            if let Some(criteria) = state.get("criteria").and_then(Value::as_array) {
                let open: Vec<String> = criteria
                    .iter()
                    .filter(|c| c.get("status").and_then(Value::as_str) != Some("met"))
                    .map(|c| {
                        format!(
                            "{} {}",
                            c.get("id").and_then(Value::as_str).unwrap_or("?"),
                            truncate_chars(c.get("text").and_then(Value::as_str).unwrap_or(""), 120)
                        )
                    })
                    .collect();
                if !open.is_empty() {
                    lines.push(format!("Open criteria ({}): {}", open.len(), open.join("; ")));
                }
            }
            if let Some(findings) = state.get("findings").and_then(Value::as_array) {
                let open: Vec<String> = findings
                    .iter()
                    .filter(|f| f.get("status").and_then(Value::as_str) == Some("open"))
                    .map(|f| {
                        format!(
                            "{} [{}] {}",
                            f.get("id").and_then(Value::as_str).unwrap_or("?"),
                            f.get("severity").and_then(Value::as_str).unwrap_or("?"),
                            f.get("title").and_then(Value::as_str).unwrap_or("")
                        )
                    })
                    .collect();
                if !open.is_empty() {
                    lines.push(format!("Open findings: {}", open.join("; ")));
                }
            }
            if let Some(root) = state.get("root_cause").and_then(Value::as_object) {
                if let Some(summary_text) = root.get("summary").and_then(Value::as_str) {
                    lines.push(format!("Root cause: {summary_text}"));
                }
            }
            let handoff_path = run_dir.join("handoff.md");
            let handoff = fs::read_to_string(&handoff_path)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if let Some(handoff_text) = &handoff {
                lines.push(format!("Handoff: {}", truncate_chars(handoff_text, 800)));
            }
            let content = lines.join("\n");
            let source_ref = format!("lc:{run_id}:status");
            let before = self.source_ref_snapshot(&source_ref)?;
            let title_string = format!("Lifecycle {run_id}: {title}");
            self.remember(RememberInput {
                content,
                title: Some(title_string),
                kind: Some("lifecycle".into()),
                tags: vec!["lifecycle".into(), phase.into(), status.into()],
                importance: Some(4),
                pinned: Some(false),
                run_id: Some(run_id.clone()),
                session_id: None,
                source: Some("lifecycle".into()),
                source_ref: Some(source_ref),
            })?;
            self.count_sync(&before, &format!("lc:{run_id}:status"), summary)?;

            if let Some(decisions) = state.get("decisions").and_then(Value::as_array) {
                for (index, decision) in decisions.iter().enumerate() {
                    let did = decision
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("d{}", index + 1));
                    let dtitle = decision
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Decision")
                        .to_string();
                    let choice = decision.get("choice").and_then(Value::as_str).unwrap_or("");
                    let rationale = decision.get("rationale").and_then(Value::as_str).unwrap_or("");
                    let source_ref = format!("lc:{run_id}:decision:{did}");
                    let before = self.source_ref_snapshot(&source_ref)?;
                    self.remember(RememberInput {
                        content: format!("Decision {did}: {dtitle}\nChoice: {choice}\nRationale: {rationale}\nRun: {run_id}"),
                        title: Some(format!("Decision: {dtitle}")),
                        kind: Some("decision".into()),
                        tags: vec!["lifecycle".into(), "decision".into()],
                        importance: Some(4),
                        pinned: Some(false),
                        run_id: Some(run_id.clone()),
                        session_id: None,
                        source: Some("lifecycle".into()),
                        source_ref: Some(source_ref.clone()),
                    })?;
                    self.count_sync(&before, &source_ref, summary)?;
                }
            }
            if let Some(handoff_text) = handoff {
                let source_ref = format!("lc:{run_id}:handoff");
                let before = self.source_ref_snapshot(&source_ref)?;
                self.remember(RememberInput {
                    content: handoff_text,
                    title: Some(format!("Handoff: {title}")),
                    kind: Some("handoff".into()),
                    tags: vec!["lifecycle".into(), "handoff".into()],
                    importance: Some(5),
                    pinned: Some(true),
                    run_id: Some(run_id),
                    session_id: None,
                    source: Some("lifecycle".into()),
                    source_ref: Some(source_ref.clone()),
                })?;
                self.count_sync(&before, &source_ref, summary)?;
            }
            let _ = now;
        }
        Ok(seen)
    }

    fn source_ref_snapshot(&self, source_ref: &str) -> Result<Option<String>, MemoryError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id || '|' || title || '|' || content || '|' || tags || '|' || pinned FROM memories WHERE source_ref = ?1",
                params![source_ref],
                |row| row.get::<_, String>(0),
            )
            .optional()?)
    }

    fn count_sync(
        &self,
        before: &Option<String>,
        source_ref: &str,
        summary: &mut SyncSummary,
    ) -> Result<(), MemoryError> {
        let after = self.source_ref_snapshot(source_ref)?;
        match (before, after) {
            (None, Some(_)) => summary.created += 1,
            (Some(a), Some(b)) if *a == b => summary.unchanged += 1,
            (Some(_), Some(_)) => summary.updated += 1,
            _ => {}
        }
        Ok(())
    }

    /// Build the bounded memory + lifecycle digest injected into every model call.
    pub fn digest(&mut self, max_chars: usize, session_id: Option<&str>) -> Result<String, MemoryError> {
        let max_chars = max_chars.max(512);
        let mut text = String::new();
        text.push_str(&format!(
            "<context key=\"ocr-memory\" project=\"{}\">\n",
            xml_escape(&self.project_name)
        ));
        text.push_str("Per-project memory is always on. Recall it before guessing; use the memory tool to remember durable facts, decisions and handoffs, and to look up details.\n");

        // Lifecycle state first (most actionable).
        if let Some(state) = Lifecycle::new(&self.workspace).current().ok().flatten() {
            text.push_str("\nLifecycle:\n");
            text.push_str(&format!(
                "- Run {} — {} | phase={} status={} target={} autonomy={}\n",
                state.id,
                state.title,
                state.phase.as_str(),
                state.status,
                state.target,
                state.autonomy
            ));
            let doing: Vec<String> = state
                .tasks
                .iter()
                .filter(|t| t.status == "doing")
                .map(|t| format!("{} {}", t.id, t.title))
                .collect();
            if !doing.is_empty() {
                text.push_str(&format!("- Doing now: {}\n", doing.join("; ")));
            }
            let open_tasks: Vec<String> = state
                .tasks
                .iter()
                .filter(|t| t.status != "done" && t.status != "skipped")
                .take(4)
                .map(|t| format!("{} [{}] {}", t.id, t.status, t.title))
                .collect();
            if !open_tasks.is_empty() {
                text.push_str(&format!("- Open tasks: {}\n", open_tasks.join("; ")));
            }
            let open_criteria: Vec<String> = state
                .criteria
                .iter()
                .filter(|c| c.status != "met")
                .take(4)
                .map(|c| format!("{} {}", c.id, truncate_chars(&c.text, 100)))
                .collect();
            if !open_criteria.is_empty() {
                text.push_str(&format!("- Open criteria: {}\n", open_criteria.join("; ")));
            }
            if state.blocking_findings() > 0 {
                let names: Vec<String> = state
                    .findings
                    .iter()
                    .filter(|f| f.status == "open" && matches!(f.severity.as_str(), "blocker" | "major"))
                    .take(3)
                    .map(|f| format!("{} [{}] {}", f.id, f.severity, f.title))
                    .collect();
                text.push_str(&format!("- Blocking findings: {}\n", names.join("; ")));
            }
            if let Some(reason) = &state.blocked_reason {
                text.push_str(&format!("- Blocked: {}\n", truncate_chars(reason, 240)));
            }
            if let Some(decision) = state.decisions.last() {
                text.push_str(&format!(
                    "- Latest decision: {} -> {}\n",
                    truncate_chars(&decision.title, 90),
                    truncate_chars(&decision.choice, 180)
                ));
            }
            if let Some(next) = lifecycle_next_step(&state) {
                text.push_str(&format!("- Next step: {next}\n"));
            }
        }

        let pinned = self.search(&SearchInput {
            pinned: Some(true),
            limit: Some(50),
            ..Default::default()
        })?;
        let pinned: Vec<Memory> = pinned
            .into_iter()
            .filter(|m| m.source != "lifecycle" || m.kind == "handoff")
            .collect();
        if !pinned.is_empty() {
            text.push_str("\nPinned memories:\n");
            for memory in pinned {
                text.push_str(&format!(
                    "- [{}] ({}) {}: {}\n",
                    memory.id,
                    memory.kind,
                    truncate_chars(&memory.title, 100),
                    truncate_chars(&collapse_ws(&memory.content), 300)
                ));
            }
        }
        let recent = self.search(&SearchInput {
            limit: Some(20),
            ..Default::default()
        })?;
        let recent: Vec<Memory> = recent
            .into_iter()
            .filter(|m| m.source != "lifecycle")
            .take(12)
            .collect();
        if !recent.is_empty() {
            text.push_str("\nRecent memories:\n");
            for memory in recent {
                let pin = if memory.pinned { " pinned" } else { "" };
                text.push_str(&format!(
                    "- [{}] ({}, imp={}{}) {}: {}\n",
                    memory.id,
                    memory.kind,
                    memory.importance,
                    pin,
                    truncate_chars(&memory.title, 100),
                    truncate_chars(&collapse_ws(&memory.content), 240)
                ));
            }
        }
        text.push_str("</context>");
        let bounded = truncate_chars(&text, max_chars);
        // Record observability metadata (best effort, small JSON string).
        let meta = serde_json::json!({
            "at": now_iso(),
            "session_id": session_id,
            "chars": bounded.chars().count(),
        });
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('context_last_injection', ?1)",
            params![meta.to_string()],
        );
        Ok(bounded)
    }

    fn event(
        &self,
        kind: &str,
        summary: &str,
        session_id: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<(), MemoryError> {
        self.conn.execute(
            "INSERT INTO events (type, summary, session_id, run_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, summary, session_id, run_id, now_iso()],
        )?;
        Ok(())
    }
}

/// Aggregate status returned by `memory action=status`.
#[derive(Clone, Debug)]
pub struct MemoryStatus {
    /// Project name.
    pub project_name: String,
    /// Canonical workspace path.
    pub project_path: String,
    /// 16-hex project key.
    pub project_key: String,
    /// Database path.
    pub db_path: String,
    /// Data directory.
    pub data_dir: String,
    /// Active memories.
    pub total: i64,
    /// Active pinned memories.
    pub pinned: i64,
    /// Archived memories.
    pub archived: i64,
    /// Counts by kind.
    pub by_kind: Vec<(String, i64)>,
    /// Last lifecycle sync timestamp.
    pub last_lifecycle_sync: Option<String>,
}

impl MemoryStatus {
    /// Human-readable status block.
    pub fn render(&self) -> String {
        let kinds = if self.by_kind.is_empty() {
            "none".to_string()
        } else {
            self.by_kind
                .iter()
                .map(|(k, n)| format!("{k}={n}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "ocr-memory status\nProject: {} ({})\nProject key: {}\nDatabase: {}\nMemories: {} active · {} pinned · {} archived\nBy kind: {}\nLast lifecycle sync: {}\n",
            self.project_name,
            self.project_path,
            self.project_key,
            self.db_path,
            self.total,
            self.pinned,
            self.archived,
            kinds,
            self.last_lifecycle_sync.as_deref().unwrap_or("never")
        )
    }
}

/// Render one memory for tool output.
pub fn format_memory(memory: &Memory, full: bool) -> String {
    let stars = "★".repeat(memory.importance.clamp(0, 5) as usize);
    let mut meta = vec![
        format!("kind={}", memory.kind),
        format!("importance={} {}", memory.importance, stars),
    ];
    if memory.pinned {
        meta.push("pinned".into());
    }
    if memory.archived {
        meta.push("ARCHIVED".into());
    }
    if !memory.tags.is_empty() {
        meta.push(format!("tags={}", memory.tags.join(",")));
    }
    if memory.source != "manual" {
        meta.push(format!("source={}", memory.source));
    }
    if let Some(run) = &memory.lifecycle_run_id {
        meta.push(format!("run={run}"));
    }
    if let Some(session) = &memory.session_id {
        meta.push(format!("session={session}"));
    }
    let mut lines = vec![
        format!("[{}] {}", memory.id, memory.title),
        format!("  {}", meta.join(" · ")),
        format!("  updated={} accessed={}", memory.updated_at, memory.access_count),
    ];
    if full {
        lines.push(memory.content.clone());
    } else {
        lines.push(truncate_chars(&collapse_ws(&memory.content), 400));
    }
    lines.join("\n")
}

/// Compute a suggested next step for a lifecycle run (used in the digest).
fn lifecycle_next_step(state: &ocr_lifecycle::RunState) -> Option<String> {
    use ocr_lifecycle::Phase;
    if state.status == "done" {
        return Some("Run complete; start a new run only for new scope".into());
    }
    if state.status == "blocked" {
        return state
            .blocked_reason
            .as_ref()
            .map(|r| format!("Resolve blocker with the user: {}", truncate_chars(r, 180)));
    }
    match state.phase {
        Phase::Plan => {
            Some("Complete lifecycle action=plan (brief, summary, criteria, tasks), then advance".into())
        }
        Phase::Build => state
            .tasks
            .iter()
            .find(|t| t.status != "done" && t.status != "skipped")
            .map(|t| format!("Finish task {}: {}", t.id, t.title)),
        Phase::Verify => {
            let failing: Vec<&str> = {
                let mut names: Vec<&str> = state.evidence.iter().map(|e| e.name.as_str()).collect();
                names.sort_unstable();
                names.dedup();
                names
                    .into_iter()
                    .filter(|name| {
                        state
                            .evidence
                            .iter()
                            .rev()
                            .find(|e| e.name == *name)
                            .map(|e| e.status != "pass")
                            .unwrap_or(false)
                    })
                    .collect()
            };
            if failing.is_empty() {
                Some("Record fresh evidence for every required check, then advance to review (or to=debug with a reason on failure)".into())
            } else {
                Some(format!(
                    "Fix failing checks ({}), re-run them, or advance to=debug with a reason",
                    failing.join(", ")
                ))
            }
        }
        Phase::Debug => Some(
            "Record lifecycle action=root_cause (summary, reproduction, fix_plan), then advance to build"
                .into(),
        ),
        Phase::Review => {
            Some("Record a review verdict (kind=review) and resolve blocker/major findings".into())
        }
        Phase::Release => Some(
            "Finalize docs/version, re-run checks after edits, record release evidence, then advance".into(),
        ),
        Phase::Operate => {
            Some("Record health/smoke checks as evidence; capture follow-ups as findings".into())
        }
        Phase::Done => None,
    }
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

/// Data directory for memory databases.
pub fn memory_data_dir(paths: &Paths) -> PathBuf {
    if let Some(dir) = std::env::var_os("OCR_MEMORY_DATA_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    paths.data_dir.join("memory")
}

/// First 16 hex chars of SHA-256 of a canonical project path.
pub fn project_key(canonical_path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical_path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..16].to_string()
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_id() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(format!("{millis}:{}:{counter}", std::process::id()).as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    format!("mem_{millis:x}_{hex}")
}

fn validate_content(content: &str) -> Result<String, MemoryError> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(MemoryError::Invalid(
            "memory remember requires non-empty `content`".into(),
        ));
    }
    if trimmed.chars().count() > MAX_CONTENT_CHARS {
        return Err(MemoryError::Invalid(format!(
            "memory content exceeds {MAX_CONTENT_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn sanitize_kind(kind: &str) -> String {
    let cleaned: String = kind
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('_').chars().take(32).collect::<String>();
    if cleaned.is_empty() {
        "note".into()
    } else {
        cleaned
    }
}

fn normalize_tags(tags: &[String]) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for tag in tags {
        let tag = tag.trim().trim_start_matches('#').to_lowercase();
        if !tag.is_empty() && tag.chars().count() <= 40 {
            set.insert(tag);
        }
        if set.len() >= 20 {
            break;
        }
    }
    set.into_iter().collect()
}

fn derive_title(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Memory");
    truncate_chars(&collapse_ws(line), 80)
}

fn fingerprint(kind: &str, content: &str) -> String {
    let normalized = content
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let mut hasher = Sha256::new();
    hasher.update(format!("{kind}|{normalized}").as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn json_tags(tags: &[String]) -> String {
    serde_json::to_string(tags).unwrap_or_else(|_| "[]".into())
}

fn parse_tags(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Truncate to at most `max` characters on a UTF-8 boundary, appending `…` when shortened.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn row_to_memory(row: &Row<'_>) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: row.get("id")?,
        kind: row.get("kind")?,
        title: row.get("title")?,
        content: row.get("content")?,
        tags: parse_tags(&row.get::<_, String>("tags")?),
        importance: row.get("importance")?,
        pinned: row.get::<_, i64>("pinned")? != 0,
        source: row.get("source")?,
        source_ref: row.get("source_ref")?,
        session_id: row.get("session_id")?,
        lifecycle_run_id: row.get("lifecycle_run_id")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        last_accessed_at: row.get("last_accessed_at")?,
        access_count: row.get("access_count")?,
        archived: row.get::<_, i64>("archived")? != 0,
        deduplicated: false,
    })
}

const PROJECT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memories (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL DEFAULT 'note',
  title TEXT NOT NULL,
  content TEXT NOT NULL,
  tags TEXT NOT NULL DEFAULT '[]',
  importance INTEGER NOT NULL DEFAULT 3,
  pinned INTEGER NOT NULL DEFAULT 0,
  source TEXT NOT NULL DEFAULT 'manual',
  source_ref TEXT,
  session_id TEXT,
  lifecycle_run_id TEXT,
  fingerprint TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  last_accessed_at TEXT,
  access_count INTEGER NOT NULL DEFAULT 0,
  archived INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_memories_kind ON memories(kind);
CREATE INDEX IF NOT EXISTS idx_memories_archived ON memories(archived);
CREATE INDEX IF NOT EXISTS idx_memories_updated ON memories(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_memories_pinned ON memories(pinned DESC, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_memories_session ON memories(session_id);
CREATE INDEX IF NOT EXISTS idx_memories_run ON memories(lifecycle_run_id);
CREATE INDEX IF NOT EXISTS idx_memories_fingerprint ON memories(fingerprint);
CREATE INDEX IF NOT EXISTS idx_memories_source_ref ON memories(source_ref);
CREATE TABLE IF NOT EXISTS events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  type TEXT NOT NULL,
  summary TEXT,
  session_id TEXT,
  run_id TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_created ON events(created_at DESC);
"#;

const REGISTRY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
  key TEXT PRIMARY KEY,
  project_id TEXT,
  name TEXT NOT NULL,
  path TEXT NOT NULL UNIQUE,
  db_path TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_projects_seen ON projects(last_seen_at DESC);
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn paths_for(root: &Path) -> Paths {
        Paths {
            root: root.to_path_buf(),
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            legacy_config_dir: None,
            isolated: true,
        }
    }

    #[test]
    fn remember_dedupe_recall_update_archive_restore_and_persistence() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("repo");
        fs::create_dir_all(&workspace).unwrap();
        let paths = paths_for(temp.path());
        let mut store = MemoryStore::open(&workspace, &paths).unwrap();
        assert_eq!(store.project_name, "repo");
        assert_eq!(store.project_key.len(), 16);
        assert!(store
            .db_path
            .starts_with(temp.path().join("data/memory/projects")));
        assert!(temp.path().join("data/memory/registry.db").is_file());

        let first = store
            .remember(RememberInput {
                content: "Use SQLite WAL for memory".into(),
                kind: Some("decision".into()),
                tags: vec!["Storage".into(), "#memory".into()],
                importance: Some(4),
                session_id: Some("ses_1".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(first.id.starts_with("mem_"));
        assert!(!first.deduplicated);
        assert_eq!(first.kind, "decision");
        assert_eq!(first.tags, vec!["memory", "storage"]);
        // Same kind + normalized content dedupes and merges metadata.
        let dup = store
            .remember(RememberInput {
                content: "  use   sqlite wal\nfor memory ".into(),
                kind: Some("decision".into()),
                tags: vec!["pinned".into()],
                pinned: Some(true),
                importance: Some(5),
                ..Default::default()
            })
            .unwrap();
        assert!(dup.deduplicated);
        assert_eq!(dup.id, first.id);
        assert_eq!(dup.importance, 5);
        assert!(dup.pinned);
        assert!(dup.tags.contains(&"pinned".to_string()));

        store
            .remember(RememberInput {
                content: "Cody Reichenbach prefers Rust-only tooling".into(),
                kind: Some("preference".into()),
                tags: vec!["rust".into()],
                ..Default::default()
            })
            .unwrap();

        let hits = store
            .search(&SearchInput {
                query: Some("sqlite".into()),
                touch: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, first.id);
        assert_eq!(hits[0].access_count, 1);
        let filtered = store
            .search(&SearchInput {
                kind: Some("preference".into()),
                tag: Some("rust".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(filtered.len(), 1);
        let pinned = store
            .search(&SearchInput {
                pinned: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pinned.len(), 1);

        let updated = store
            .update(
                &first.id,
                UpdateInput {
                    title: Some("SQLite storage".into()),
                    importance: Some(4),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(updated.title, "SQLite storage");
        assert_eq!(updated.importance, 4);
        let archived = store.archive(&first.id).unwrap();
        assert!(archived.archived);
        assert!(!archived.pinned);
        let visible = store.search(&SearchInput::default()).unwrap();
        assert!(!visible.iter().any(|m| m.id == first.id));
        let all = store
            .search(&SearchInput {
                include_archived: true,
                ..Default::default()
            })
            .unwrap();
        assert!(all.iter().any(|m| m.id == first.id && m.archived));
        let restored = store.restore(&first.id).unwrap();
        assert!(!restored.archived);

        // A new handle reads persisted memories; another project stays isolated.
        let reopened = MemoryStore::open(&workspace, &paths).unwrap();
        let status = reopened.status().unwrap();
        assert_eq!(status.total, 2);
        assert!(status.db_path.contains(&reopened.project_key));
        let other_workspace = temp.path().join("other");
        fs::create_dir_all(&other_workspace).unwrap();
        let other = MemoryStore::open(&other_workspace, &paths).unwrap();
        assert_ne!(other.project_key, reopened.project_key);
        assert_eq!(other.status().unwrap().total, 0);
    }

    #[test]
    fn digest_is_bounded_contains_lifecycle_and_always_marked() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("repo");
        fs::create_dir_all(&workspace).unwrap();
        let paths = paths_for(temp.path());
        let mut store = MemoryStore::open(&workspace, &paths).unwrap();
        for index in 0..30 {
            store
                .remember(RememberInput {
                    content: format!("memory number {index} with some words ").repeat(3),
                    title: Some(format!("Memory {index}")),
                    pinned: Some(index == 0),
                    ..Default::default()
                })
                .unwrap();
        }
        // Create a lifecycle state through the public state machine format.
        let lc = Lifecycle::new(&workspace);
        lc.apply(ocr_lifecycle::LifecycleRequest {
            action: "start".into(),
            goal: Some("Ship memory".into()),
            title: Some("Memory run".into()),
            ..Default::default()
        })
        .unwrap();
        lc.apply(ocr_lifecycle::LifecycleRequest {
            action: "plan".into(),
            brief: Some("b".into()),
            summary: Some("s".into()),
            criteria: vec!["c1".into()],
            tasks: vec![ocr_lifecycle::TaskInput::Title("t1".into())],
            ..Default::default()
        })
        .unwrap();

        let digest = store.digest(DEFAULT_DIGEST_CHARS, Some("ses_abc")).unwrap();
        assert!(digest.chars().count() <= DEFAULT_DIGEST_CHARS);
        assert!(digest.starts_with("<context key=\"ocr-memory\""));
        assert!(digest.contains("Lifecycle:"));
        assert!(digest.contains("Memory run"));
        assert!(digest.contains("Pinned memories:"));
        assert!(digest.contains("[mem_") && digest.contains("Memory 0"));
        assert!(digest.contains("Always") || digest.contains("always on"));
        // Tiny budget still returns a bounded, tagged prefix.
        let small = store.digest(600, None).unwrap();
        assert!(small.chars().count() <= 600);
        assert!(small.starts_with("<context key=\"ocr-memory\""));
    }

    #[test]
    fn sync_lifecycle_creates_and_updates_lifecycle_decision_and_handoff_memories() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("repo");
        fs::create_dir_all(&workspace).unwrap();
        let paths = paths_for(temp.path());
        let mut store = MemoryStore::open(&workspace, &paths).unwrap();
        let lc = Lifecycle::new(&workspace);
        lc.apply(ocr_lifecycle::LifecycleRequest {
            action: "start".into(),
            goal: Some("Ship v1".into()),
            title: Some("Release run".into()),
            ..Default::default()
        })
        .unwrap();
        lc.apply(ocr_lifecycle::LifecycleRequest {
            action: "decision".into(),
            title: Some("Use SQLite".into()),
            choice: Some("rusqlite bundled".into()),
            rationale: Some("No daemon".into()),
            ..Default::default()
        })
        .unwrap();
        // handoff.md is not written by apply; create it to emulate the handoff artifact.
        let current = lc.current().unwrap().unwrap();
        fs::write(
            lc.root().join("runs").join(&current.id).join("handoff.md"),
            "Next: add web viewer",
        )
        .unwrap();

        let first = store.sync_lifecycle().unwrap();
        assert_eq!(first.scanned, 1);
        assert_eq!(first.created, 3, "status + decision + handoff");
        assert_eq!(first.updated, 0);
        let second = store.sync_lifecycle().unwrap();
        assert_eq!(second.created, 0);
        assert_eq!(second.updated, 0);
        assert_eq!(second.unchanged, 3);
        let handoffs = store
            .search(&SearchInput {
                kind: Some("handoff".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(handoffs.len(), 1);
        assert!(handoffs[0].pinned);
        assert!(handoffs[0].content.contains("Next: add web viewer"));
        let decisions = store
            .search(&SearchInput {
                kind: Some("decision".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].source, "lifecycle");
        let digest = store.digest(DEFAULT_DIGEST_CHARS, None).unwrap();
        assert!(digest.contains("Handoff"));
        assert!(digest.contains("Next: add web viewer"));
    }
}
