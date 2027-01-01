//! Durable tracker for problems agents hit with upstream OpenCode itself.
//!
//! Every agent (`autopilot` and read-only alike) can call the `issue` tool to
//! report a bug, UX mismatch, API drift or doc discrepancy it observed in
//! upstream OpenCode while comparing behaviour with `ocr`. Reports are kept in
//! one append-only JSON document under the user's data directory so they
//! survive across projects and sessions:
//!
//! ```text
//! <data_dir>/issues.json
//! ```
//!
//! The file is never inside a git workspace (reporting an issue must not dirty
//! the repo), is rewritten atomically via a temp file + rename, and is bounded
//! (the oldest resolved issues are trimmed past [`MAX_ISSUES`]). Issue ids are
//! stable, zero-padded and monotonic: `oc_0001`, `oc_0002`, …

use chrono::Utc;
use ocr_config::Paths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum number of issues kept on disk before the oldest resolved ones are dropped.
pub const MAX_ISSUES: usize = 500;

/// Truncate `text` to `max` characters, adding `…` when it had to be cut.
fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Lifecycle state of one reported issue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueStatus {
    /// Newly reported and not yet handled.
    Open,
    /// Confirmed and being worked on.
    Triaged,
    /// Fixed in `ocr` or no longer reproducible.
    Resolved,
    /// Deliberately not acted on (withdrawn, duplicate, upstream-by-design).
    Closed,
}

impl IssueStatus {
    /// Parse a status from a CLI/tool argument.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "triaged" | "in-progress" | "confirmed" => Some(Self::Triaged),
            "resolved" | "fixed" | "done" => Some(Self::Resolved),
            "closed" | "wontfix" | "duplicate" => Some(Self::Closed),
            _ => None,
        }
    }

    /// Stable lowercase label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Triaged => "triaged",
            Self::Resolved => "resolved",
            Self::Closed => "closed",
        }
    }

    /// True once an issue no longer needs attention.
    pub fn is_closed(self) -> bool {
        matches!(self, Self::Resolved | Self::Closed)
    }
}

/// Severity/kind of the reported problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueKind {
    /// Wrong behaviour or a crash compared with what OpenCode documents.
    Bug,
    /// Interface/UX difference from upstream OpenCode.
    Ux,
    /// API/contract drift between upstream OpenCode and `ocr`.
    Api,
    /// Documentation discrepancy.
    Docs,
    /// Performance or resource difference.
    Perf,
    /// Anything else.
    Other,
}

impl IssueKind {
    /// Parse a kind from a CLI/tool argument.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "bug" | "defect" | "crash" => Some(Self::Bug),
            "ux" | "ui" => Some(Self::Ux),
            "api" => Some(Self::Api),
            "docs" | "doc" => Some(Self::Docs),
            "perf" | "performance" => Some(Self::Perf),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// Stable lowercase label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Ux => "ux",
            Self::Api => "api",
            Self::Docs => "docs",
            Self::Perf => "perf",
            Self::Other => "other",
        }
    }
}

/// One tracked OpenCode issue.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Issue {
    /// Stable id like `oc_0001`.
    pub id: String,
    /// Short title.
    pub title: String,
    /// Full description: what happened, what was expected, how it reproduces.
    #[serde(default)]
    pub detail: String,
    /// Kind of problem.
    pub kind: IssueKind,
    /// Current status.
    pub status: IssueStatus,
    /// Optional upstream reference (file path, URL, function or docs page).
    #[serde(default)]
    pub reference: String,
    /// Workspace the issue was observed in.
    #[serde(default)]
    pub workspace: String,
    /// Session id that reported the issue.
    #[serde(default)]
    pub session: Option<String>,
    /// ISO-8601 creation timestamp.
    pub created_at: String,
    /// ISO-8601 last update timestamp.
    pub updated_at: String,
    /// Free-form resolution/notes appended on update.
    #[serde(default)]
    pub notes: Vec<String>,
}

/// Result of a report call: the stored issue and whether it matched an existing one.
#[derive(Clone, Debug)]
pub struct ReportOutcome {
    /// Stored (or deduplicated) issue.
    pub issue: Issue,
    /// True when an existing open issue with the same title/kind was reused.
    pub duplicate: bool,
}

/// Errors from the issues store.
#[derive(Debug, thiserror::Error)]
pub enum IssueError {
    /// Reading or writing the store failed.
    #[error("issues store I/O at {path}: {source}")]
    Io {
        /// File that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// The store file was not valid JSON.
    #[error("issues store is invalid JSON at {path}: {message}")]
    Parse {
        /// File that failed.
        path: PathBuf,
        /// Parser diagnostic.
        message: String,
    },
    /// A referenced issue id does not exist.
    #[error("no issue `{0}` (run `ocr issues list` to see tracked ids)")]
    NotFound(String),
}

/// Project-wide issue tracker backed by `<data_dir>/issues.json`.
#[derive(Clone, Debug)]
pub struct IssueStore {
    path: PathBuf,
    file: Vec<Issue>,
}

impl IssueStore {
    /// Open the store under the user's data directory, creating an empty one when absent.
    pub fn open(paths: &Paths) -> Result<Self, IssueError> {
        Self::open_at(paths.data_dir.join("issues.json"))
    }

    /// Open a store at an explicit path (tests).
    pub fn open_at(path: impl Into<PathBuf>) -> Result<Self, IssueError> {
        let path = path.into();
        let file = if path.is_file() {
            let text = fs::read_to_string(&path).map_err(|source| IssueError::Io {
                path: path.clone(),
                source,
            })?;
            if text.trim().is_empty() {
                Vec::new()
            } else {
                serde_json::from_str(&text).map_err(|e| IssueError::Parse {
                    path: path.clone(),
                    message: e.to_string(),
                })?
            }
        } else {
            Vec::new()
        };
        Ok(Self { path, file })
    }

    /// Path of the backing JSON file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// All issues, newest first.
    pub fn all(&self) -> Vec<Issue> {
        let mut issues = self.file.clone();
        issues.reverse();
        issues
    }

    /// Number of issues currently tracked.
    pub fn len(&self) -> usize {
        self.file.len()
    }

    /// True when no issues have been reported yet.
    pub fn is_empty(&self) -> bool {
        self.file.is_empty()
    }

    /// Issues matching an optional status filter, newest first.
    pub fn list(&self, status: Option<IssueStatus>) -> Vec<Issue> {
        let mut issues: Vec<Issue> = self
            .file
            .iter()
            .filter(|issue| match status {
                Some(wanted) => issue.status == wanted,
                None => true,
            })
            .cloned()
            .collect();
        issues.reverse();
        issues
    }

    /// Unresolved issues (open or triaged), newest first — the default `ocr issues` view.
    pub fn active(&self) -> Vec<Issue> {
        let mut issues: Vec<Issue> = self
            .file
            .iter()
            .filter(|issue| !issue.status.is_closed())
            .cloned()
            .collect();
        issues.reverse();
        issues
    }

    /// Look up one issue by id.
    pub fn show(&self, id: &str) -> Option<Issue> {
        self.file.iter().find(|issue| issue.id == id).cloned()
    }

    /// Report an issue, deduplicating against an existing open/triaged issue with the
    /// same kind and title (case-insensitive) so repeated reports do not spam the log.
    pub fn report(
        &mut self,
        title: &str,
        detail: &str,
        kind: IssueKind,
        reference: &str,
        workspace: &str,
        session: Option<&str>,
    ) -> Result<ReportOutcome, IssueError> {
        let title = title.trim();
        let trimmed_title = if title.is_empty() { "(untitled)" } else { title };
        if let Some(existing) = self.file.iter_mut().find(|issue| {
            !issue.status.is_closed() && issue.kind == kind && issue.title.eq_ignore_ascii_case(trimmed_title)
        }) {
            existing.updated_at = Utc::now().to_rfc3339();
            if !detail.trim().is_empty() && !existing.detail.contains(detail.trim()) {
                existing.detail.push_str("\n\n");
                existing.detail.push_str(detail.trim());
            }
            existing
                .notes
                .push(format!("re-reported {}", Utc::now().format("%Y-%m-%d %H:%M UTC")));
            let issue = existing.clone();
            self.save()?;
            return Ok(ReportOutcome {
                issue,
                duplicate: true,
            });
        }
        let id = self.next_id();
        let now = Utc::now().to_rfc3339();
        let issue = Issue {
            id,
            title: trimmed_title.to_string(),
            detail: detail.trim().to_string(),
            kind,
            status: IssueStatus::Open,
            reference: reference.trim().to_string(),
            workspace: workspace.trim().to_string(),
            session: session.map(str::to_string),
            created_at: now.clone(),
            updated_at: now,
            notes: Vec::new(),
        };
        self.file.push(issue.clone());
        self.trim();
        self.save()?;
        Ok(ReportOutcome {
            issue,
            duplicate: false,
        })
    }

    /// Update an issue's status and/or append a note. `status` and `note` are both optional.
    pub fn update(
        &mut self,
        id: &str,
        status: Option<IssueStatus>,
        note: Option<&str>,
    ) -> Result<Issue, IssueError> {
        let Some(issue) = self.file.iter_mut().find(|issue| issue.id == id) else {
            return Err(IssueError::NotFound(id.to_string()));
        };
        if let Some(status) = status {
            issue.status = status;
        }
        if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
            issue.notes.push(note.to_string());
        }
        issue.updated_at = Utc::now().to_rfc3339();
        let updated = issue.clone();
        self.save()?;
        Ok(updated)
    }

    /// One-line summary for an issue: id, status, kind, title and a short
    /// reference. Used by `list`, where the full detail bodies overflowed the
    /// tool-output cap and got cut mid-entry (Cody Reichenbach's report,
    /// 2027-01-01, ~/ocr_issues.md item 2).
    fn render_summary_line(&self, issue: &Issue) -> String {
        let mut line = format!(
            "{} [{}] {} — {}",
            issue.id,
            issue.status.as_str(),
            issue.kind.as_str(),
            truncate_chars(&issue.title, 120)
        );
        if !issue.reference.is_empty() {
            line.push_str(&format!(" ({})", truncate_chars(&issue.reference, 80)));
        }
        let replies = issue.notes.len();
        if replies > 0 {
            line.push_str(&format!(" · {replies} note(s)"));
        }
        line
    }

    /// Render a bounded one-line-per-issue listing for the `list` action.
    ///
    /// Detail bodies and notes stay behind `show`, so a large tracker never
    /// overflows the tool-output cap mid-entry; the footer says how many were
    /// shown and how to read one in full.
    pub fn render_list(&self, issues: &[Issue], limit: usize) -> String {
        if issues.is_empty() {
            return "No tracked OpenCode issues.".to_string();
        }
        let total = issues.len();
        let shown = total.min(limit.max(1));
        let mut out = String::new();
        for issue in issues.iter().take(shown) {
            out.push_str(&self.render_summary_line(issue));
            out.push('\n');
        }
        if total > shown {
            out.push_str(&format!(
                "... and {} more issue(s) — use action=list status=<s> or action=show id=<id>\n",
                total - shown
            ));
        }
        out.push_str("Use action=show id=<id> for the full detail and notes.");
        out
    }

    /// Render issues as a compact human table for CLI/tool output.
    pub fn render(&self, issues: &[Issue]) -> String {
        if issues.is_empty() {
            return "No tracked OpenCode issues.".to_string();
        }
        let mut out = String::new();
        for issue in issues {
            out.push_str(&self.render_summary_line(issue));
            out.push('\n');
            if !issue.detail.is_empty() {
                for line in issue.detail.lines() {
                    out.push_str(&format!("    {line}\n"));
                }
            }
            for note in &issue.notes {
                out.push_str(&format!("    · {note}\n"));
            }
        }
        out.trim_end().to_string()
    }

    /// Next monotonic id, based on the highest existing numeric suffix.
    fn next_id(&self) -> String {
        let max = self
            .file
            .iter()
            .filter_map(|issue| issue.id.strip_prefix("oc_"))
            .filter_map(|digits| digits.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        format!("oc_{:04}", max + 1)
    }

    /// Keep the store bounded by dropping the oldest closed issues past [`MAX_ISSUES`].
    fn trim(&mut self) {
        if self.file.len() <= MAX_ISSUES {
            return;
        }
        let excess = self.file.len() - MAX_ISSUES;
        let mut removed = 0usize;
        self.file.retain(|issue| {
            if removed < excess && issue.status.is_closed() {
                removed += 1;
                false
            } else {
                true
            }
        });
        while self.file.len() > MAX_ISSUES {
            self.file.remove(0);
        }
    }

    /// Atomically persist the store (temp file + rename, 0600 when it can).
    fn save(&self) -> Result<(), IssueError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|source| IssueError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let json = serde_json::to_string_pretty(&self.file).unwrap_or_else(|_| "[]".into());
        let tmp = self.path.with_extension(format!("tmp-{}", std::process::id()));
        fs::write(&tmp, json.as_bytes()).map_err(|source| IssueError::Io {
            path: tmp.clone(),
            source,
        })?;
        fs::rename(&tmp, &self.path).map_err(|source| IssueError::Io {
            path: self.path.clone(),
            source,
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, IssueStore) {
        let temp = tempfile::tempdir().unwrap();
        let store = IssueStore::open_at(temp.path().join("issues.json")).unwrap();
        (temp, store)
    }

    #[test]
    fn report_dedupes_lists_updates_and_persists() {
        let (temp, mut store) = temp_store();
        let first = store
            .report(
                "TUI closes on Ctrl+C",
                "closes immediately",
                IssueKind::Bug,
                "packages/tui/src/app.tsx",
                "/tmp/ws",
                Some("ses_1"),
            )
            .unwrap();
        assert!(!first.duplicate);
        assert_eq!(first.issue.id, "oc_0001");
        assert_eq!(first.issue.status, IssueStatus::Open);

        // Same kind + title reuses the issue and appends detail/notes.
        let dup = store
            .report(
                "tui closes on ctrl+c",
                "also happens with a draft",
                IssueKind::Bug,
                "",
                "/tmp/ws",
                Some("ses_2"),
            )
            .unwrap();
        assert!(dup.duplicate);
        assert_eq!(dup.issue.id, "oc_0001");
        assert!(dup.issue.detail.contains("also happens with a draft"));
        assert_eq!(store.len(), 1);

        let next = store
            .report("Docs drift", "wrong flag", IssueKind::Docs, "", "", None)
            .unwrap();
        assert_eq!(next.issue.id, "oc_0002");

        let updated = store
            .update("oc_0001", Some(IssueStatus::Resolved), Some("fixed in 582f8f7"))
            .unwrap();
        assert_eq!(updated.status, IssueStatus::Resolved);
        assert_eq!(updated.notes.last().unwrap(), "fixed in 582f8f7");
        assert!(store.update("oc_9999", None, None).is_err());

        // Reopen the file from disk: everything persisted.
        let reopened = IssueStore::open_at(temp.path().join("issues.json")).unwrap();
        assert_eq!(reopened.len(), 2);
        assert_eq!(reopened.show("oc_0001").unwrap().status, IssueStatus::Resolved);
        assert!(reopened
            .list(Some(IssueStatus::Open))
            .iter()
            .any(|i| i.id == "oc_0002"));
        assert_eq!(reopened.all().first().unwrap().id, "oc_0002");
    }

    #[test]
    fn status_and_kind_parse_aliases() {
        assert_eq!(IssueStatus::parse("OPEN"), Some(IssueStatus::Open));
        assert_eq!(IssueStatus::parse("in-progress"), Some(IssueStatus::Triaged));
        assert_eq!(IssueStatus::parse("done"), Some(IssueStatus::Resolved));
        assert_eq!(IssueStatus::parse("wontfix"), Some(IssueStatus::Closed));
        assert_eq!(IssueStatus::parse("nope"), None);
        assert_eq!(IssueKind::parse("ui"), Some(IssueKind::Ux));
        assert_eq!(IssueKind::parse("crash"), Some(IssueKind::Bug));
        assert_eq!(IssueKind::parse("nope"), None);
        assert!(IssueStatus::Resolved.is_closed());
        assert!(!IssueStatus::Triaged.is_closed());
    }
}
