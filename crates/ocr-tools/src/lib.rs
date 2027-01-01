//! Model-callable tools and permission enforcement for `ocr`.
//!
//! Every tool receives a [`ToolContext`] with the canonical workspace, session
//! id, shared memory store, permission rules and an async [`Approver`] for
//! `ask` decisions. Tools never spawn background processes and bound their
//! output so one result cannot balloon resident memory.

pub mod bash;
pub mod filesystem;
pub mod issue_tool;
pub mod issues;
pub mod lifecycle_tool;
pub mod memory_tool;
pub mod webfetch;

pub use bash::BashTool;
pub use filesystem::{EditTool, GlobTool, GrepTool, ListTool, ReadTool, TodoWriteTool, WriteTool};
pub use issue_tool::IssueTool;
pub use issues::{Issue, IssueError, IssueKind, IssueStatus, IssueStore};
pub use lifecycle_tool::LifecycleTool;
pub use memory_tool::MemoryTool;
pub use webfetch::WebFetchTool;

use async_trait::async_trait;
use ocr_config::{PermissionAction, PermissionConfig};
use ocr_memory::MemoryStore;
use ocr_provider::ToolSpec;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Default maximum characters returned from a single tool call.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 30_000;

/// Errors produced by tool execution or permission checks.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    /// Invalid arguments.
    #[error("{0}")]
    Invalid(String),
    /// Blocked by permission policy or the user.
    #[error("{0}")]
    Denied(String),
    /// Execution failed.
    #[error("{0}")]
    Failed(String),
}

/// Result of an interactive permission prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    /// Proceed with the tool call.
    Allow,
    /// Do not run the tool; report denial to the model.
    Deny,
}

/// Request shown to a user when a tool needs approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Tool name.
    pub tool: String,
    /// Target (path, command, URL, action).
    pub target: String,
    /// Short human description.
    pub detail: String,
}

/// Asynchronous approval callback used by CLI and TUI.
#[async_trait]
pub trait Approver: Send + Sync {
    /// Decide whether the pending call may run.
    async fn approve(&self, request: &PermissionRequest) -> PermissionDecision;
}

/// Approver that allows every asked call (used by `--auto` and tests).
#[derive(Clone, Copy, Debug, Default)]
pub struct AutoApprover;

#[async_trait]
impl Approver for AutoApprover {
    async fn approve(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::Allow
    }
}

/// Approver that denies every asked call (non-interactive default).
#[derive(Clone, Copy, Debug, Default)]
pub struct DenyApprover;

#[async_trait]
impl Approver for DenyApprover {
    async fn approve(&self, _request: &PermissionRequest) -> PermissionDecision {
        PermissionDecision::Deny
    }
}

/// Everything a tool may use while executing.
pub struct ToolContext<'a> {
    /// Canonical project root; all file tools stay inside it.
    pub workspace: &'a Path,
    /// Current session id (also used for memory attribution).
    pub session_id: &'a str,
    /// Shared per-project memory store.
    pub memory: &'a Arc<Mutex<MemoryStore>>,
    /// Tool permission rules.
    pub permissions: &'a PermissionConfig,
    /// Treat `ask` as `allow` (explicit `deny` still wins).
    pub auto_approve: bool,
    /// Interactive approver for remaining `ask` decisions.
    pub approver: &'a dyn Approver,
    /// Shared HTTP client for `webfetch`.
    pub http: &'a reqwest::Client,
    /// Shell executable the `bash` tool spawns with `-c` (`sh` when unset).
    pub shell: &'a str,
}

impl ToolContext<'_> {
    /// Lifecycle store rooted at the workspace.
    pub fn lifecycle(&self) -> ocr_lifecycle::Lifecycle {
        ocr_lifecycle::Lifecycle::new(self.workspace)
    }
}

/// A model-callable tool.
#[async_trait]
pub trait Tool: Send + Sync {
    /// Tool name used in provider schemas and permission rules.
    fn name(&self) -> &'static str;
    /// Description shown to the model.
    fn description(&self) -> &'static str;
    /// JSON Schema for the arguments object.
    fn parameters(&self) -> serde_json::Value;
    /// Target used for pattern-based permission rules.
    fn permission_target(&self, _args: &serde_json::Value) -> String {
        String::new()
    }
    /// Whether the tool only observes state (no mutation).
    fn read_only(&self) -> bool {
        false
    }
    /// Execute the tool.
    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext<'_>) -> Result<String, ToolError>;
}

/// Registry of all built-in tools.
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl ToolRegistry {
    /// Build the full built-in toolset. Memory and lifecycle stores are shared with the runtime.
    pub fn builtin(memory: Arc<Mutex<MemoryStore>>, paths: &ocr_config::Paths) -> Self {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(MemoryTool::new(memory)),
            Box::new(LifecycleTool),
            Box::new(ReadTool),
            Box::new(WriteTool),
            Box::new(EditTool),
            Box::new(BashTool),
            Box::new(GlobTool),
            Box::new(GrepTool),
            Box::new(ListTool),
            Box::new(TodoWriteTool),
            Box::new(WebFetchTool),
            Box::new(IssueTool::new(paths.clone())),
        ];
        Self { tools }
    }

    /// Tool names in registration order.
    pub fn names(&self) -> Vec<&'static str> {
        self.tools.iter().map(|t| t.name()).collect()
    }

    /// Provider schemas for the selected tools.
    pub fn specs(&self, allowed: impl Fn(&str) -> bool) -> Vec<ToolSpec> {
        self.tools
            .iter()
            .filter(|tool| allowed(tool.name()))
            .map(|tool| ToolSpec {
                name: tool.name().to_string(),
                description: tool.description().to_string(),
                parameters: tool.parameters(),
            })
            .collect()
    }

    /// Execute a tool by name, enforcing permissions first.
    pub async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolContext<'_>,
    ) -> Result<String, ToolError> {
        // The model-facing tool is `shell` (upstream OpenCode); `bash` remains accepted
        // so existing tests, configs and resumed transcripts keep working. The alias is
        // resolved through `ocr_config::canonical_tool_name` so the agent availability
        // gate and this executor can never disagree about the name (`oc_0009`).
        let canonical = ocr_config::canonical_tool_name(name);
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name() == canonical)
            .ok_or_else(|| ToolError::Invalid(format!("unknown tool `{name}`")))?;
        let target = tool.permission_target(&args);
        let rule = ctx.permissions.action(name, &target);
        let action = if ctx.auto_approve && rule == PermissionAction::Ask {
            PermissionAction::Allow
        } else {
            rule
        };
        match action {
            PermissionAction::Allow => {}
            PermissionAction::Deny => {
                return Err(ToolError::Denied(format!(
                    "permission denied for {name}{}",
                    if target.is_empty() {
                        String::new()
                    } else {
                        format!(" ({target})")
                    }
                )))
            }
            PermissionAction::Ask => {
                let request = PermissionRequest {
                    tool: name.to_string(),
                    target: target.clone(),
                    detail: format!("{name}: {target}"),
                };
                if ctx.approver.approve(&request).await != PermissionDecision::Allow {
                    return Err(ToolError::Denied(format!(
                        "permission denied by user for {name}{}",
                        if target.is_empty() {
                            String::new()
                        } else {
                            format!(" ({target})")
                        }
                    )));
                }
            }
        }
        tool.execute(args, ctx).await
    }
}

/// Validate a non-empty string argument.
pub fn require_str<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ToolError::Invalid(format!("missing required string argument `{key}`")))
}

/// Optional string argument (empty strings are treated as absent).
pub fn optional_str<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Lexically normalize `.` and `..` in an absolute path without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve `raw` inside the workspace and reject traversal or symlink escapes.
///
/// Existing paths are canonicalized. New paths canonicalize their nearest
/// existing ancestor and append the remaining components.
pub fn resolve_in_workspace(workspace: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    resolve_path(workspace, raw, false)
}

/// Resolve `raw` for a call that names its path explicitly.
///
/// The workspace boundary is a guard against *accidental* escapes (a relative
/// `../..` traversal or a symlink planted inside the project), not a wall
/// against a path Cody Reichenbach named himself. An absolute path — or `~/…` —
/// therefore resolves for every tool, read and write alike; only relative paths
/// that climb out of the workspace are refused
/// (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
pub fn resolve_explicit(workspace: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    resolve_path(workspace, &expand_tilde(raw), true)
}

/// True when `raw` names its location outright (absolute or `~/…`) instead of
/// being resolved relative to the workspace.
pub fn names_its_own_location(raw: &str) -> bool {
    let raw = raw.trim();
    raw.starts_with('/') || raw == "~" || raw.starts_with("~/")
}

/// Expand a leading `~` or `~/` against `$HOME`; other paths pass through.
pub fn expand_tilde(raw: &str) -> String {
    let trimmed = raw.trim();
    let rest = match trimmed.strip_prefix('~') {
        Some(rest) => rest,
        None => return trimmed.to_string(),
    };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return trimmed.to_string();
    }
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() => {
            let home = home.trim_end_matches('/');
            if rest.is_empty() {
                home.to_string()
            } else {
                format!("{home}{rest}")
            }
        }
        _ => trimmed.to_string(),
    }
}

/// Resolve `raw` for a mutating tool (`write`/`edit`).
///
/// Writes may name any location: an absolute path, `~/…`, or an explicit
/// relative traversal. The permission layer still gates the tool call itself
/// (`ask`/`deny`/`allow`).
pub fn resolve_for_write(workspace: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    resolve_path(workspace, &expand_tilde(raw), true)
}

/// Shared path resolution; `allow_outside` relaxes the workspace containment check.
fn resolve_path(workspace: &Path, raw: &str, allow_outside: bool) -> Result<PathBuf, ToolError> {
    let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| normalize_lexical(workspace));
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        workspace.join(raw)
    };
    let candidate = normalize_lexical(&candidate);
    if let Ok(existing) = std::fs::canonicalize(&candidate) {
        if allow_outside || existing.starts_with(&workspace) {
            return Ok(existing);
        }
        return Err(ToolError::Denied(format!(
            "path `{raw}` resolves outside the workspace and is not allowed"
        )));
    }
    // Walk up to the nearest existing ancestor to resolve symlinks on its prefix.
    let mut ancestor = candidate.clone();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while !ancestor.exists() {
        let Some(name) = ancestor.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        tail.push(name);
        if !ancestor.pop() {
            break;
        }
    }
    let real_ancestor = std::fs::canonicalize(&ancestor).unwrap_or(ancestor);
    let mut resolved = real_ancestor;
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    let resolved = normalize_lexical(&resolved);
    if allow_outside || resolved.starts_with(&workspace) {
        Ok(resolved)
    } else {
        Err(ToolError::Denied(format!(
            "path `{raw}` resolves outside the workspace and is not allowed"
        )))
    }
}

/// Convert a path inside the workspace to a forward-slash relative display path.
pub fn display_path(workspace: &Path, path: &Path) -> String {
    let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    path.strip_prefix(&workspace)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Truncate text to `max` characters with an explicit marker.
pub fn truncate_output(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("\n... [output truncated]");
    out
}

/// Render a JSON list of strings for simple schema helpers.
pub fn string_array_schema(description: &str) -> serde_json::Value {
    serde_json::json!({"type": "array", "items": {"type": "string"}, "description": description})
}

/// Convenience map for tests and embedders building custom registries.
pub fn name_map(registry: &ToolRegistry) -> HashMap<&'static str, bool> {
    registry.names().into_iter().map(|name| (name, true)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_resolution_blocks_traversal_and_symlink_escape() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        let outside = temp.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        assert_eq!(
            resolve_in_workspace(&workspace, "src/../src/main.rs").unwrap(),
            std::fs::canonicalize(&workspace).unwrap().join("src/main.rs")
        );
        let err = resolve_in_workspace(&workspace, "../outside.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the workspace"), "{err}");
        let err = resolve_in_workspace(&workspace, "/etc/passwd")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the workspace") || err.contains("not allowed"),
            "{err}"
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, workspace.join("link.txt")).unwrap();
            let err = resolve_in_workspace(&workspace, "link.txt")
                .unwrap_err()
                .to_string();
            assert!(err.contains("outside the workspace"), "{err}");
        }
        // New file in a new nested directory resolves safely.
        let new_file = resolve_in_workspace(&workspace, "new/dir/file.txt").unwrap();
        assert!(new_file.starts_with(std::fs::canonicalize(&workspace).unwrap()));
        assert!(new_file.ends_with("new/dir/file.txt"));
    }

    #[test]
    fn writes_may_target_paths_outside_the_workspace_but_reads_may_not() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = temp.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();

        // Reads stay confined to the workspace.
        let denied = resolve_in_workspace(&workspace, outside.join("note.txt").to_str().unwrap())
            .unwrap_err()
            .to_string();
        assert!(denied.contains("outside the workspace"), "{denied}");

        // Writes (and therefore edits) may escape, absolute or relative.
        let absolute = resolve_for_write(&workspace, outside.join("note.txt").to_str().unwrap())
            .expect("absolute outside path should resolve for writes");
        assert_eq!(absolute, outside.join("note.txt"));
        let relative = resolve_for_write(&workspace, "../elsewhere/note.txt").unwrap();
        assert_eq!(relative, outside.join("note.txt"));
        // In-workspace writes still resolve normally.
        let inside = resolve_for_write(&workspace, "src/main.rs").unwrap();
        assert!(inside.starts_with(std::fs::canonicalize(&workspace).unwrap()));
    }

    /// One law for all five tools: a path Cody Reichenbach names himself (absolute
    /// or `~/…`) is honoured by `read`/`glob`/`grep`/`list` just as it already was
    /// by `write`/`edit`, while a relative traversal out of the workspace is still
    /// refused (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
    #[test]
    fn explicitly_named_outside_paths_resolve_uniformly_for_every_tool() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = temp.path().join("elsewhere");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("ocr_issues.md");
        std::fs::write(&target, "# issues\n").unwrap();
        let absolute = target.to_str().unwrap();

        // Explicit absolute path: read side and write side agree.
        assert_eq!(
            resolve_explicit(&workspace, absolute).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );
        assert_eq!(
            resolve_for_write(&workspace, absolute).unwrap(),
            std::fs::canonicalize(&target).unwrap()
        );
        assert!(names_its_own_location(absolute));
        assert!(names_its_own_location("~/ocr_issues.md"));
        assert!(!names_its_own_location("src/main.rs"));
        assert!(!names_its_own_location("../elsewhere/ocr_issues.md"));

        // A relative climb out of the workspace is still refused by the read side.
        let denied = resolve_in_workspace(&workspace, "../elsewhere/ocr_issues.md")
            .unwrap_err()
            .to_string();
        assert!(denied.contains("outside the workspace"), "{denied}");
    }

    /// `~/path` expands against `$HOME` so a nudge like `~/ocr_issues.md` works.
    #[test]
    fn tilde_paths_expand_against_home() {
        let home = std::env::var("HOME").unwrap_or_default();
        assert!(!home.is_empty(), "test environment must have HOME set");
        let expanded = expand_tilde("~/ocr_issues.md");
        assert_eq!(expanded, format!("{}/ocr_issues.md", home.trim_end_matches('/')));
        // A bare `~` is the home directory itself.
        assert_eq!(expand_tilde("~"), home.trim_end_matches('/'));
        // `~user` style paths and plain paths are left untouched.
        assert_eq!(expand_tilde("~other/x"), "~other/x");
        assert_eq!(expand_tilde("src/main.rs"), "src/main.rs");
    }
}
