//! Compact, crash-friendly session persistence for `ocr`.
//!
//! Each session is two files under `<data_dir>/sessions/`:
//! - `<id>.json` — metadata (small; read when listing)
//! - `<id>.jsonl` — append-only message log with text, reasoning and tool parts
//!
//! Only the active session is ever held in memory, and metadata lives in its own
//! file so `ocr sessions list` never parses giant transcripts.

use chrono::{SecondsFormat, Utc};
use ocr_config::Paths;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Errors from session storage.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Filesystem failure.
    #[error("session storage error at {path}: {source}")]
    Io {
        /// Involved path.
        path: PathBuf,
        /// Underlying I/O failure.
        source: std::io::Error,
    },
    /// Invalid session id.
    #[error("invalid session id `{0}`")]
    InvalidId(String),
    /// Session does not exist.
    #[error("session not found: {0}")]
    NotFound(String),
    /// Corrupt session file.
    #[error("invalid session data in {path}: {message}")]
    Corrupt {
        /// File that failed.
        path: PathBuf,
        /// Diagnostic.
        message: String,
    },
}

/// Token totals accumulated across a session.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenTotals {
    /// Fresh input tokens.
    pub input_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// Cached input tokens read.
    pub cache_read_tokens: u64,
    /// Cache-write input tokens.
    pub cache_write_tokens: u64,
}

impl TokenTotals {
    /// Add one model call's usage.
    pub fn add(&mut self, other: &TokenTotals) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
    }

    /// Sum of all token fields.
    pub fn total(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_read_tokens + self.cache_write_tokens
    }
}

/// Session metadata stored in `<id>.json`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    /// Session id (`ses_<32 hex>`); also sent as `x-opencode-session`.
    pub id: String,
    /// Title (derived locally from the first prompt, or renamed).
    pub title: String,
    /// Working directory where the session started.
    pub directory: String,
    /// Creation timestamp (ISO-8601 UTC).
    pub created_at: String,
    /// Last update timestamp (ISO-8601 UTC).
    pub updated_at: String,
    /// Last model used (`provider/model`).
    #[serde(default)]
    pub model: Option<String>,
    /// Last agent used.
    #[serde(default)]
    pub agent: Option<String>,
    /// Parent session for future subagent support.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Accumulated token usage.
    #[serde(default)]
    pub tokens: TokenTotals,
    /// Number of messages in the transcript.
    #[serde(default)]
    pub message_count: u64,
}

impl SessionMeta {
    /// Header label with the first occurrence of Cody's configured user name when relevant.
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(12)]
    }
}

/// One part of a message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    /// Visible assistant or user text.
    Text {
        /// Text content.
        text: String,
    },
    /// Assistant reasoning / thinking content.
    Reasoning {
        /// Reasoning text.
        text: String,
    },
    /// A tool call and its result.
    Tool {
        /// Provider call id.
        call_id: String,
        /// Tool name.
        name: String,
        /// Parsed input JSON (or string if parsing failed).
        input: serde_json::Value,
        /// Result text when completed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// Error text when the tool failed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// `completed` or `error`.
        #[serde(default)]
        status: String,
    },
}

impl Part {
    /// Text part.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
    /// Reasoning part.
    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::Reasoning { text: text.into() }
    }
}

/// One transcript message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Message {
    /// Message id (`msg_<hex>`).
    pub id: String,
    /// `user` or `assistant`.
    pub role: String,
    /// Creation timestamp (ISO-8601 UTC).
    pub created_at: String,
    /// Model reference for assistant messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Provider id for assistant messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Ordered content parts.
    #[serde(default)]
    pub parts: Vec<Part>,
    /// Token usage for this assistant turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenTotals>,
    /// Error text if the turn failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Message {
    /// Construct a user message with one text part.
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            id: new_id("msg"),
            role: "user".into(),
            created_at: now_iso(),
            model: None,
            provider: None,
            parts: vec![Part::text(text)],
            usage: None,
            error: None,
        }
    }

    /// Construct an empty assistant message to be filled by the agent loop.
    pub fn assistant(model: Option<String>, provider: Option<String>) -> Self {
        Self {
            id: new_id("msg"),
            role: "assistant".into(),
            created_at: now_iso(),
            model,
            provider,
            parts: Vec::new(),
            usage: None,
            error: None,
        }
    }

    /// Concatenate all text parts.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let Part::Text { text } = part {
                out.push_str(text);
            }
        }
        out
    }

    /// Concatenate all reasoning parts.
    pub fn reasoning(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let Part::Reasoning { text } = part {
                out.push_str(text);
            }
        }
        out
    }

    /// All tool parts in order.
    pub fn tools(
        &self,
    ) -> impl Iterator<Item = (&str, &str, &serde_json::Value, Option<&str>, Option<&str>)> {
        self.parts.iter().filter_map(|part| match part {
            Part::Tool {
                call_id,
                name,
                input,
                output,
                error,
                ..
            } => Some((
                call_id.as_str(),
                name.as_str(),
                input,
                output.as_deref(),
                error.as_deref(),
            )),
            _ => None,
        })
    }
}

/// A fully loaded session.
#[derive(Clone, Debug)]
pub struct Session {
    /// Metadata.
    pub meta: SessionMeta,
    /// Transcript messages in order.
    pub messages: Vec<Message>,
}

impl Session {
    /// Whether this session has no messages.
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

/// One session plus its messages, for export.
#[derive(Clone, Debug)]
pub struct FullSession {
    /// Metadata.
    pub meta: SessionMeta,
    /// Messages.
    pub messages: Vec<Message>,
}

/// Aggregate statistics across all sessions.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionStats {
    /// Number of sessions.
    pub sessions: usize,
    /// Total messages.
    pub messages: u64,
    /// Total token usage.
    pub tokens: TokenTotals,
    /// Sessions grouped by model reference.
    pub by_model: Vec<(String, usize)>,
}

/// Directory-backed session store.
#[derive(Clone, Debug)]
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// Use the sessions directory from [`Paths`].
    pub fn new(paths: &Paths) -> Self {
        Self {
            dir: paths.sessions_dir(),
        }
    }

    /// Use an explicit directory (tests/embedders).
    pub fn with_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Directory holding session files.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ensure_dir(&self) -> Result<(), SessionError> {
        fs::create_dir_all(&self.dir).map_err(|source| SessionError::Io {
            path: self.dir.clone(),
            source,
        })
    }

    fn validate_id(id: &str) -> Result<(), SessionError> {
        if id.starts_with("ses_")
            && id.len() <= 80
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            Ok(())
        } else {
            Err(SessionError::InvalidId(id.to_string()))
        }
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn messages_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    /// Create and persist a new session with a locally generated title.
    pub fn create(
        &self,
        directory: &Path,
        model: Option<&str>,
        agent: &str,
    ) -> Result<Session, SessionError> {
        self.ensure_dir()?;
        let now = now_iso();
        let meta = SessionMeta {
            id: new_id("ses"),
            title: "New session".into(),
            directory: directory.display().to_string(),
            created_at: now.clone(),
            updated_at: now,
            model: model.map(str::to_string),
            agent: Some(agent.to_string()),
            parent_id: None,
            tokens: TokenTotals::default(),
            message_count: 0,
        };
        self.save_meta(&meta)?;
        Ok(Session {
            meta,
            messages: Vec::new(),
        })
    }

    /// Write metadata atomically (temp file + rename).
    pub fn save_meta(&self, meta: &SessionMeta) -> Result<(), SessionError> {
        Self::validate_id(&meta.id)?;
        self.ensure_dir()?;
        let path = self.meta_path(&meta.id);
        let tmp = self
            .dir
            .join(format!("{}.json.tmp-{}", meta.id, std::process::id()));
        let json = serde_json::to_vec_pretty(meta).map_err(|e| SessionError::Corrupt {
            path: path.clone(),
            message: e.to_string(),
        })?;
        fs::write(&tmp, json).map_err(|source| SessionError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &path).map_err(|source| SessionError::Io { path, source })?;
        Ok(())
    }

    /// Load a session and its transcript.
    pub fn load(&self, id: &str) -> Result<Session, SessionError> {
        Self::validate_id(id)?;
        let meta_path = self.meta_path(id);
        let text = fs::read_to_string(&meta_path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                SessionError::NotFound(id.to_string())
            } else {
                SessionError::Io {
                    path: meta_path.clone(),
                    source,
                }
            }
        })?;
        let meta: SessionMeta = serde_json::from_str(&text).map_err(|e| SessionError::Corrupt {
            path: meta_path.clone(),
            message: e.to_string(),
        })?;
        let mut messages = Vec::new();
        let msg_path = self.messages_path(id);
        match fs::read_to_string(&msg_path) {
            Ok(log) => {
                for (line_no, line) in log.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let message: Message = serde_json::from_str(line).map_err(|e| SessionError::Corrupt {
                        path: msg_path.clone(),
                        message: format!("line {}: {e}", line_no + 1),
                    })?;
                    messages.push(message);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SessionError::Io {
                    path: msg_path,
                    source,
                })
            }
        }
        Ok(Session { meta, messages })
    }

    /// Append a message to the log and update metadata. The message's text determines
    /// the session title until it is renamed by the user.
    pub fn append_message(&self, session: &mut Session, mut message: Message) -> Result<(), SessionError> {
        Self::validate_id(&session.meta.id)?;
        self.ensure_dir()?;
        if message.id.is_empty() {
            message.id = new_id("msg");
        }
        let path = self.messages_path(&session.meta.id);
        let mut line = serde_json::to_string(&message).map_err(|e| SessionError::Corrupt {
            path: path.clone(),
            message: e.to_string(),
        })?;
        line.push('\n');
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|source| SessionError::Io {
                path: path.clone(),
                source,
            })?;
        file.write_all(line.as_bytes())
            .map_err(|source| SessionError::Io {
                path: path.clone(),
                source,
            })?;
        let _ = file.sync_data();
        if session.meta.title == "New session" && message.role == "user" {
            let text = message.text();
            if !text.trim().is_empty() {
                session.meta.title = title_from_prompt(&text);
            }
        }
        if message.role == "assistant" {
            if let Some(usage) = &message.usage {
                session.meta.tokens.add(usage);
            }
        }
        session.meta.message_count += 1;
        session.meta.updated_at = now_iso();
        session.messages.push(message);
        self.save_meta(&session.meta)?;
        Ok(())
    }

    /// List session metadata, newest updated first. Corrupt files are skipped.
    pub fn list(&self) -> Vec<SessionMeta> {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut metas: Vec<SessionMeta> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(meta) = serde_json::from_str::<SessionMeta>(&text) else {
                continue;
            };
            if meta.id.starts_with("ses_") {
                metas.push(meta);
            }
        }
        metas.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| b.id.cmp(&a.id)));
        metas
    }

    /// Most recently updated session for a directory.
    pub fn latest_for(&self, directory: &Path) -> Option<SessionMeta> {
        let wanted = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
        let wanted_str = wanted.display().to_string();
        self.list()
            .into_iter()
            .find(|meta| meta.directory == wanted_str || Path::new(&meta.directory) == directory)
    }

    /// Rename a session.
    pub fn rename(&self, id: &str, title: &str) -> Result<SessionMeta, SessionError> {
        let title = title.trim();
        if title.is_empty() {
            return Err(SessionError::Corrupt {
                path: self.meta_path(id),
                message: "title cannot be empty".into(),
            });
        }
        let session = self.load(id)?;
        let mut meta = session.meta;
        meta.title = title.chars().take(120).collect();
        meta.updated_at = now_iso();
        self.save_meta(&meta)?;
        Ok(meta)
    }

    /// Replace a session's transcript with `messages`, archiving the old log.
    ///
    /// Used by `/compact`: the old transcript is kept on disk as
    /// `<id>.jsonl.bak` (so a compaction is never destructive) and the live log
    /// is rewritten atomically via a temporary file. Message count and token
    /// totals are recomputed from the new transcript; the session title is left
    /// alone, since it is the operator's name for the conversation.
    pub fn replace_messages(
        &self,
        session: &mut Session,
        messages: Vec<Message>,
    ) -> Result<(), SessionError> {
        Self::validate_id(&session.meta.id)?;
        self.ensure_dir()?;
        let path = self.messages_path(&session.meta.id);
        // Keep the pre-compaction transcript recoverable; a second compaction
        // overwrites this backup with the then-current log, so it never grows.
        if path.exists() {
            let backup = self.dir.join(format!("{}.jsonl.bak", session.meta.id));
            let _ = fs::copy(&path, &backup);
        }
        let mut body = String::new();
        for message in &messages {
            let line = serde_json::to_string(message).map_err(|e| SessionError::Corrupt {
                path: path.clone(),
                message: e.to_string(),
            })?;
            body.push_str(&line);
            body.push('\n');
        }
        let temporary = self.dir.join(format!("{}.jsonl.tmp", session.meta.id));
        fs::write(&temporary, body.as_bytes()).map_err(|source| SessionError::Io {
            path: temporary.clone(),
            source,
        })?;
        fs::rename(&temporary, &path).map_err(|source| SessionError::Io {
            path: path.clone(),
            source,
        })?;
        session.messages = messages;
        session.meta.message_count = session.messages.len() as u64;
        let mut tokens = TokenTotals::default();
        for message in &session.messages {
            if let Some(usage) = &message.usage {
                tokens.add(usage);
            }
        }
        session.meta.tokens = tokens;
        session.meta.updated_at = now_iso();
        self.save_meta(&session.meta)?;
        Ok(())
    }

    /// Delete a session's metadata and transcript.
    pub fn delete(&self, id: &str) -> Result<bool, SessionError> {
        Self::validate_id(id)?;
        let meta = self.meta_path(id);
        let messages = self.messages_path(id);
        let existed = meta.exists() || messages.exists();
        if !existed {
            return Ok(false);
        }
        for path in [meta, messages] {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => return Err(SessionError::Io { path, source }),
            }
        }
        Ok(true)
    }

    /// Export a session as Markdown (text, reasoning collapsed, tool calls with output).
    pub fn export_markdown(&self, id: &str) -> Result<String, SessionError> {
        let session = self.load(id)?;
        Ok(render_markdown(&session))
    }

    /// Export the full session as pretty JSON.
    pub fn export_json(&self, id: &str) -> Result<String, SessionError> {
        let session = self.load(id)?;
        #[derive(Serialize)]
        struct Export<'a> {
            meta: &'a SessionMeta,
            messages: &'a [Message],
        }
        serde_json::to_string_pretty(&Export {
            meta: &session.meta,
            messages: &session.messages,
        })
        .map_err(|e| SessionError::Corrupt {
            path: self.meta_path(id),
            message: e.to_string(),
        })
    }

    /// Aggregate statistics from metadata files.
    pub fn stats(&self) -> SessionStats {
        let list = self.list();
        let mut stats = SessionStats {
            sessions: list.len(),
            ..Default::default()
        };
        let mut models: BTreeMap<String, usize> = BTreeMap::new();
        for meta in list {
            stats.messages += meta.message_count;
            stats.tokens.add(&meta.tokens);
            if let Some(model) = meta.model {
                *models.entry(model).or_default() += 1;
            }
        }
        let mut by_model: Vec<(String, usize)> = models.into_iter().collect();
        by_model.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        stats.by_model = by_model;
        stats
    }
}

/// Render a session as Markdown.
pub fn render_markdown(session: &Session) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", session.meta.title));
    out.push_str(&format!(
        "- Session: `{}`\n- Directory: `{}`\n- Model: `{}`\n- Agent: `{}`\n- Created: {}\n- Updated: {}\n- Tokens: {}\n\n",
        session.meta.id,
        session.meta.directory,
        session.meta.model.as_deref().unwrap_or("-"),
        session.meta.agent.as_deref().unwrap_or("-"),
        session.meta.created_at,
        session.meta.updated_at,
        session.meta.tokens.total()
    ));
    for message in &session.messages {
        let who = if message.role == "user" {
            "User"
        } else {
            "Assistant"
        };
        out.push_str(&format!("## {who}\n\n"));
        for part in &message.parts {
            match part {
                Part::Text { text } => {
                    out.push_str(text.trim_end());
                    out.push_str("\n\n");
                }
                Part::Reasoning { text } => {
                    out.push_str("<details><summary>Reasoning</summary>\n\n");
                    out.push_str(text.trim());
                    out.push_str("\n\n</details>\n\n");
                }
                Part::Tool {
                    call_id,
                    name,
                    input,
                    output,
                    error,
                    status,
                } => {
                    out.push_str(&format!("### Tool: `{name}` ({call_id}, {status})\n\n"));
                    out.push_str("Input:\n```json\n");
                    out.push_str(&serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string()));
                    out.push_str("\n```\n\n");
                    if let Some(error) = error {
                        out.push_str(&format!("Error: {error}\n\n"));
                    }
                    if let Some(output) = output {
                        out.push_str("Output:\n```text\n");
                        out.push_str(output.trim_end());
                        out.push_str("\n```\n\n");
                    }
                }
            }
        }
        if let Some(error) = &message.error {
            out.push_str(&format!("> Error: {error}\n\n"));
        }
    }
    out
}

/// Derive a short local title from the first prompt (no extra model call).
pub fn title_from_prompt(prompt: &str) -> String {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("Session");
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= 60 {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(59).collect();
        out.push('…');
        out
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let counter = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let a = mix64(nanos ^ pid.rotate_left(17) ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let b = mix64(a ^ counter ^ 0xD1B5_4A32_D192_ED03);
    format!("{prefix}_{a:016x}{b:016x}")
}

fn mix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(temp: &tempfile::TempDir) -> SessionStore {
        SessionStore::with_dir(temp.path().join("sessions"))
    }

    #[test]
    fn round_trip_messages_tools_usage_title_and_reload() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp);
        let dir = temp.path().join("project");
        fs::create_dir_all(&dir).unwrap();
        let mut session = store
            .create(&dir, Some("opencode-go/kimi-k3"), "autopilot")
            .unwrap();
        assert!(session.meta.id.starts_with("ses_"));
        assert_eq!(session.meta.id.len(), 4 + 32);
        assert_eq!(session.meta.title, "New session");

        let user = Message::user("  Please explain   this repository's memory design  \nsecond line");
        store.append_message(&mut session, user).unwrap();
        assert_eq!(
            session.meta.title,
            "Please explain this repository's memory design"
        );
        assert_eq!(session.meta.message_count, 1);

        let mut assistant =
            Message::assistant(Some("opencode-go/kimi-k3".into()), Some("opencode-go".into()));
        assistant.parts.push(Part::reasoning("check files"));
        assistant.parts.push(Part::text("Here is the answer."));
        assistant.parts.push(Part::Tool {
            call_id: "call_1".into(),
            name: "read".into(),
            input: serde_json::json!({"path": "README.md"}),
            output: Some("contents".into()),
            error: None,
            status: "completed".into(),
        });
        assistant.usage = Some(TokenTotals {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 30,
            cache_write_tokens: 5,
        });
        store.append_message(&mut session, assistant).unwrap();
        assert_eq!(session.meta.tokens.total(), 155);
        assert_eq!(session.meta.message_count, 2);

        let loaded = store.load(&session.meta.id).unwrap();
        assert_eq!(loaded.meta, session.meta);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[1].text(), "Here is the answer.");
        assert_eq!(loaded.messages[1].reasoning(), "check files");
        assert_eq!(loaded.messages[1].tools().count(), 1);
        let (_, name, input, output, error) = loaded.messages[1].tools().next().unwrap();
        assert_eq!(name, "read");
        assert_eq!(input["path"], "README.md");
        assert_eq!(output, Some("contents"));
        assert!(error.is_none());

        // JSONL is append-only, one JSON object per message.
        let log = fs::read_to_string(store.messages_path(&session.meta.id)).unwrap();
        assert_eq!(log.lines().count(), 2);
    }

    #[test]
    fn list_latest_rename_delete_export_and_stats() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp);
        let dir_a = temp.path().join("a");
        let dir_b = temp.path().join("b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let mut s1 = store
            .create(&dir_a, Some("opencode-go/deepseek-v4.1-flash"), "autopilot")
            .unwrap();
        store
            .append_message(&mut s1, Message::user("first session prompt"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut s2 = store
            .create(&dir_b, Some("opencode-go/kimi-k3"), "build")
            .unwrap();
        store
            .append_message(&mut s2, Message::user("second session prompt"))
            .unwrap();

        let list = store.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, s2.meta.id, "newest updated first");
        assert_eq!(store.latest_for(&dir_a).unwrap().id, s1.meta.id);

        let renamed = store.rename(&s1.meta.id, "  Better title  ").unwrap();
        assert_eq!(renamed.title, "Better title");
        assert!(store.rename(&s1.meta.id, "   ").is_err());

        let md = store.export_markdown(&s1.meta.id).unwrap();
        assert!(md.contains("# Better title"));
        assert!(md.contains("first session prompt"));
        assert!(md.contains(&s1.meta.id));
        let json: serde_json::Value = serde_json::from_str(&store.export_json(&s1.meta.id).unwrap()).unwrap();
        assert_eq!(json["meta"]["id"], s1.meta.id);
        assert_eq!(json["messages"].as_array().unwrap().len(), 1);

        let stats = store.stats();
        assert_eq!(stats.sessions, 2);
        assert_eq!(stats.messages, 2);
        assert_eq!(stats.by_model.len(), 2);

        assert!(store.delete(&s2.meta.id).unwrap());
        assert!(!store.delete(&s2.meta.id).unwrap());
        assert_eq!(store.list().len(), 1);
        assert!(matches!(store.load(&s2.meta.id), Err(SessionError::NotFound(_))));
    }

    #[test]
    fn rejects_invalid_ids_and_handles_export_of_tool_error_and_reasoning() {
        let temp = tempfile::tempdir().unwrap();
        let store = store(&temp);
        assert!(matches!(
            store.load("../etc/passwd"),
            Err(SessionError::InvalidId(_))
        ));
        assert!(matches!(store.delete("nope"), Err(SessionError::InvalidId(_))));
        let dir = temp.path().join("p");
        fs::create_dir_all(&dir).unwrap();
        let mut s = store.create(&dir, None, "plan").unwrap();
        store.append_message(&mut s, Message::user("hello")).unwrap();
        let mut a = Message::assistant(None, None);
        a.parts.push(Part::reasoning("thinking"));
        a.parts.push(Part::Tool {
            call_id: "c1".into(),
            name: "bash".into(),
            input: serde_json::json!({"command": "false"}),
            output: None,
            error: Some("denied".into()),
            status: "error".into(),
        });
        a.error = Some("turn failed".into());
        store.append_message(&mut s, a).unwrap();
        let md = store.export_markdown(&s.meta.id).unwrap();
        assert!(md.contains("<details><summary>Reasoning</summary>"));
        assert!(md.contains("Error: denied"));
        assert!(md.contains("turn failed"));
        assert!(title_from_prompt("").chars().count() > 0);
    }
}
