//! Model-callable `issue` tool: report and track problems agents hit in upstream
//! OpenCode itself.
//!
//! Every agent gets this tool regardless of read-only restrictions, mirroring how
//! the `memory` tool works. The durable store lives in
//! [`crate::issues::IssueStore`] under `<data_dir>/issues.json` so reports survive
//! across projects and sessions and can be reviewed with `ocr issues`.

use crate::issues::{IssueKind, IssueStatus, IssueStore};
use crate::{Tool, ToolContext, ToolError};
use async_trait::async_trait;
use serde_json::{json, Value};

/// Default number of issues the `list` action summarises before it stops and
/// points at `action=show`. The list is one summary line per issue, so even the
/// full default stays far below the tool-output cap.
const LIST_DEFAULT_LIMIT: usize = 40;

/// The always-available `issue` tool.
///
/// The store location is injected from the runtime's [`ocr_config::Paths`] so
/// tests can point it at a temp directory and agents always write to the same
/// `~/.local/share/ocr/issues.json` the `ocr issues` CLI reads.
pub struct IssueTool {
    paths: ocr_config::Paths,
}

impl IssueTool {
    /// Create the tool backed by the data directory in `paths`.
    pub fn new(paths: ocr_config::Paths) -> Self {
        Self { paths }
    }
}

impl Default for IssueTool {
    fn default() -> Self {
        Self::new(ocr_config::Paths::discover())
    }
}

fn required_str(args: &Value, key: &str) -> Result<String, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| ToolError::Invalid(format!("missing required string argument `{key}`")))
}

fn opt_str(args: &Value, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

#[async_trait]
impl Tool for IssueTool {
    fn name(&self) -> &'static str {
        "issue"
    }

    fn description(&self) -> &'static str {
        "Report a problem you found in upstream OpenCode itself (bug, UX mismatch, API drift, docs discrepancy) so it is tracked durably. Actions:\n- report: record a new issue (title, detail, kind, optional reference).\n- list: one-line summaries per issue (optional status filter, limit); use show for the full detail.\n- show: full detail for an issue id.\n- update: change status (open|triaged|resolved|closed) and/or append a note.\n- resolve: mark an issue resolved with an optional note.\n- reopen: move a resolved/closed issue back to open.\nOnly report things about OpenCode/upstream behaviour, not about your own task."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["report", "list", "show", "update", "resolve", "reopen"],
                    "description": "What to do."
                },
                "title": {"type": "string", "description": "Short issue title (report)."},
                "detail": {"type": "string", "description": "What happened, what was expected, and how to reproduce (report/update note)."},
                "kind": {
                    "type": "string",
                    "enum": ["bug", "ux", "api", "docs"],
                    "description": "Issue kind (default bug)."
                },
                "reference": {"type": "string", "description": "Upstream reference such as a file path, URL or function name."},
                "id": {"type": "string", "description": "Issue id like oc_0001 (show/update/resolve/reopen)."},
                "status": {
                    "type": "string",
                    "enum": ["open", "triaged", "resolved", "closed"],
                    "description": "New status (update; resolve/reopen set it automatically)."
                },
                "note": {"type": "string", "description": "Optional note appended to the issue (update/resolve)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum issues summarised by list (default 40)."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn permission_target(&self, args: &Value) -> String {
        args.get("action")
            .and_then(Value::as_str)
            .unwrap_or("list")
            .to_string()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let action = required_str(&args, "action")?;
        let mut store = IssueStore::open(&self.paths)
            .map_err(|error| ToolError::Failed(format!("issue store: {error}")))?;
        let workspace = ctx.workspace.display().to_string();
        match action.as_str() {
            "report" => {
                let title = required_str(&args, "title")?;
                let detail = opt_str(&args, "detail");
                let kind = IssueKind::parse(&opt_str(&args, "kind")).unwrap_or(IssueKind::Bug);
                let reference = opt_str(&args, "reference");
                let outcome = store
                    .report(
                        &title,
                        &detail,
                        kind,
                        &reference,
                        &workspace,
                        Some(ctx.session_id),
                    )
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                if outcome.duplicate {
                    Ok(format!(
                        "Already tracked as {} — appended a note instead of duplicating.\n\n{}",
                        outcome.issue.id,
                        store.render(std::slice::from_ref(&outcome.issue))
                    ))
                } else {
                    Ok(format!(
                        "Reported as {}.\n\n{}",
                        outcome.issue.id,
                        store.render(std::slice::from_ref(&outcome.issue))
                    ))
                }
            }
            "list" => {
                let status = args
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(IssueStatus::parse);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(LIST_DEFAULT_LIMIT);
                let issues = store.list(status);
                if issues.is_empty() {
                    Ok("No tracked issues.".to_string())
                } else {
                    Ok(store.render_list(&issues, limit))
                }
            }
            "show" => {
                let id = required_str(&args, "id")?;
                match store.show(&id) {
                    Some(issue) => Ok(store.render(std::slice::from_ref(&issue))),
                    None => Err(ToolError::Failed(format!("no issue `{id}`"))),
                }
            }
            "update" => {
                let id = required_str(&args, "id")?;
                let status = args
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(IssueStatus::parse);
                let note = args
                    .get("note")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                let issue = store
                    .update(&id, status, note)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                Ok(store.render(std::slice::from_ref(&issue)))
            }
            "resolve" => {
                let id = required_str(&args, "id")?;
                let note = args
                    .get("note")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty());
                let issue = store
                    .update(&id, Some(IssueStatus::Resolved), note)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                Ok(format!(
                    "Resolved {}.\n\n{}",
                    issue.id,
                    store.render(std::slice::from_ref(&issue))
                ))
            }
            "reopen" => {
                let id = required_str(&args, "id")?;
                let issue = store
                    .update(&id, Some(IssueStatus::Open), None)
                    .map_err(|error| ToolError::Failed(error.to_string()))?;
                Ok(format!(
                    "Reopened {}.\n\n{}",
                    issue.id,
                    store.render(std::slice::from_ref(&issue))
                ))
            }
            other => Err(ToolError::Invalid(format!(
                "unknown issue action `{other}`; use report, list, show, update, resolve or reopen"
            ))),
        }
    }
}
