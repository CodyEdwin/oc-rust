//! Shell command tool with timeout, workspace cwd and bounded output.

use crate::{require_str, truncate_output, Tool, ToolContext, ToolError, MAX_TOOL_OUTPUT_CHARS};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Maximum command runtime in seconds when no timeout is supplied.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Upper bound for command runtime in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// Run a shell command in the workspace.
pub struct BashTool;

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn description(&self) -> &'static str {
        "Run a shell command in the workspace with `<shell> -c`: the user's login shell ($SHELL, e.g. rsh), a config `shell` or OCR_SHELL override, or `sh`. Returns the exit code and combined stdout/stderr. Commands are killed after timeout seconds (default 120, max 600)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to run."},
                "timeout": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS, "description": "Timeout in seconds (default 120)."},
                "description": {"type": "string", "description": "Short description of what the command does."}
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        args.get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let command = require_str(&args, "command")?;
        let timeout_secs = args
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let child = Command::new(ctx.shell)
            .arg("-c")
            .arg(command)
            .current_dir(ctx.workspace)
            .env("OCR_SESSION_ID", ctx.session_id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ToolError::Failed(format!("failed to start shell: {e}")))?;
        let output = tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait_with_output()).await;
        let (exit_code, stdout, stderr, timed_out) = match output {
            Ok(Ok(output)) => (
                output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&output.stdout).into_owned(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
                false,
            ),
            Ok(Err(error)) => return Err(ToolError::Failed(format!("command failed to run: {error}"))),
            Err(_) => (-1, String::new(), String::new(), true),
        };
        let mut combined = String::new();
        if !stdout.is_empty() {
            combined.push_str(stdout.trim_end());
        }
        if !stderr.is_empty() {
            if !combined.is_empty() {
                combined.push('\n');
            }
            combined.push_str("[stderr]\n");
            combined.push_str(stderr.trim_end());
        }
        if combined.is_empty() {
            combined.push_str("(no output)");
        }
        let combined = truncate_output(&combined, MAX_TOOL_OUTPUT_CHARS);
        if timed_out {
            Ok(format!(
                "exit_code: -1\ncommand timed out after {timeout_secs}s\n{combined}"
            ))
        } else {
            Ok(format!("exit_code: {exit_code}\n{combined}"))
        }
    }
}
