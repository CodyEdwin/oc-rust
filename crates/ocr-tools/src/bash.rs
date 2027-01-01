//! Shell command tool with timeout, workspace cwd and bounded output.

use crate::{require_str, truncate_output, Tool, ToolContext, ToolError, MAX_TOOL_OUTPUT_CHARS};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// Maximum command runtime in seconds when no timeout is supplied.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;
/// Upper bound for command runtime in seconds.
pub const MAX_TIMEOUT_SECS: u64 = 600;

/// Toolchain bin dirs (relative to `$HOME`) prepended to the shell tool's PATH.
///
/// The shell tool runs `<shell> -c` without a login shell, so `~/.cargo/env` is
/// never sourced and a Rust-only workspace could not run `cargo` at all
/// (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
const TOOLCHAIN_BIN_DIRS: [&str; 2] = [".cargo/bin", ".local/bin"];

/// PATH for shell tool commands.
///
/// The inherited PATH with the toolchain bin dirs that exist and are not already
/// present prepended, so `cargo`, `rustup` and `~/.local/bin` tools resolve.
pub fn toolchain_path() -> String {
    let inherited = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var_os("HOME");
    toolchain_path_for(home.as_deref().map(Path::new), &inherited)
}

/// Pure core of [`toolchain_path`], split out so tests can pass a fake home.
fn toolchain_path_for(home: Option<&Path>, inherited: &str) -> String {
    let mut parts: Vec<PathBuf> = Vec::new();
    if let Some(home) = home {
        for rel in TOOLCHAIN_BIN_DIRS {
            let dir = home.join(rel);
            if dir.is_dir() {
                parts.push(dir);
            }
        }
    }
    let existing: Vec<PathBuf> = std::env::split_paths(inherited).collect();
    // Never duplicate a dir that is already on the inherited PATH.
    parts.retain(|dir| !existing.iter().any(|entry| entry == dir));
    parts.extend(existing);
    std::env::join_paths(parts)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| inherited.to_string())
}

/// Shell prologue prepended to every command.
///
/// Two divergences of the user's login shell are neutralised here instead of in
/// every command Cody Reichenbach types:
///
/// 1. rsh ships an `env` builtin that prints the whole environment as ONE JSON
///    line, shadowing `/usr/bin/env`; a POSIX `env` function restores
///    one-`KEY=value`-per-line output for `env | grep`, `env | wc -l`, etc.
/// 2. `~/.cargo/env` is never sourced by `<shell> -c` (see [`toolchain_path`]).
fn shell_prologue(shell: &str) -> String {
    let mut prologue = String::new();
    if posix_like_shell(shell) && Path::new("/usr/bin/env").exists() {
        prologue.push_str("env() { /usr/bin/env \"$@\"; }\n");
    }
    prologue
}

/// True when the shell understands POSIX shell-function syntax.
///
/// `fish` and PowerShell do not, so they get no prologue rather than a syntax
/// error on every command.
fn posix_like_shell(shell: &str) -> bool {
    let name = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(shell)
        .trim_start_matches('-');
    matches!(
        name,
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "rsh"
    )
}

/// Read a child pipe to EOF, keeping at most a bounded prefix in memory.
///
/// Generic over the pipe so stdout and stderr share one implementation. The
/// buffer is capped (the repo's RAM budget is ~8 MiB idle), but the pipe keeps
/// being drained *past* the cap so the child never blocks on a full pipe — and
/// whatever it printed before a timeout kill survives.
async fn drain_capped<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> String {
    use tokio::io::AsyncReadExt;

    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if kept.len() < MAX_TOOL_OUTPUT_CHARS * 4 {
                    let room = MAX_TOOL_OUTPUT_CHARS * 4 - kept.len();
                    kept.extend_from_slice(&buf[..n.min(room)]);
                }
            }
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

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
        // The prologue is prepended to the command (not run in a separate shell):
        // `<shell> -c "<prologue><command>"` keeps one process and one exit code.
        let script = format!("{}{command}", shell_prologue(ctx.shell));
        let mut child = Command::new(ctx.shell)
            .arg("-c")
            .arg(script)
            .current_dir(ctx.workspace)
            .env("PATH", toolchain_path())
            .env("OCR_SESSION_ID", ctx.session_id)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| ToolError::Failed(format!("failed to start shell: {e}")))?;
        // Both pipes are drained by their own task so the child can never block on a
        // full pipe buffer, and so whatever it printed **before** a kill is still
        // available afterwards. `wait_with_output()` used to throw it all away: a
        // command killed at the timeout returned "(no output)" even when it had
        // logged hundreds of lines (Cody Reichenbach's report, 2027-01-01,
        // ~/rsh_issues.md issue 3).
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdout_task = tokio::spawn(drain_capped(stdout));
        let stderr_task = tokio::spawn(drain_capped(stderr));
        let (exit_code, timed_out) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), child.wait()).await {
                Ok(Ok(status)) => (status.code().unwrap_or(-1), false),
                Ok(Err(error)) => {
                    return Err(ToolError::Failed(format!("command failed to run: {error}")));
                }
                Err(_) => {
                    // Kill the child, then close its pipes so the readers finish. Both
                    // steps are best effort: the output we already have is the point.
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    (-1, true)
                }
            };
        let stdout = stdout_task.await.unwrap_or_default();
        let stderr = stderr_task.await.unwrap_or_default();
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell tool's PATH must include the toolchain bin dirs, so `cargo`
    /// resolves in a plain shell call even though `<shell> -c` never sources
    /// `~/.cargo/env` (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
    #[test]
    fn toolchain_path_prepends_existing_cargo_and_local_bin_once() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(home.join(".cargo/bin")).unwrap();
        std::fs::create_dir_all(home.join(".local/bin")).unwrap();
        let inherited = "/usr/bin:/bin";
        let path = toolchain_path_for(Some(home), inherited);
        let parts: Vec<&str> = path.split(':').collect();
        assert_eq!(parts[0], home.join(".cargo/bin").to_string_lossy());
        assert_eq!(parts[1], home.join(".local/bin").to_string_lossy());
        assert!(parts.contains(&"/usr/bin"), "inherited PATH is kept: {path}");
        // A dir already on PATH is never duplicated.
        let inherited_with_cargo = format!("{}:/usr/bin", home.join(".cargo/bin").display());
        let path = toolchain_path_for(Some(home), &inherited_with_cargo);
        assert_eq!(
            path.matches(home.join(".cargo/bin").to_string_lossy().as_ref())
                .count(),
            1,
            "the cargo bin dir must appear once: {path}"
        );
        // A home without the dirs changes nothing.
        let empty_home = tempfile::tempdir().unwrap();
        assert_eq!(
            toolchain_path_for(Some(empty_home.path()), inherited),
            "/usr/bin:/bin"
        );
    }

    /// rsh's `env` builtin prints the whole environment as one JSON line. A POSIX
    /// `env` function in the prologue restores one `KEY=value` per line, so
    /// `env | grep '^PATH='` and `env | wc -l` behave like `/usr/bin/env`.
    #[test]
    fn posix_like_shells_get_the_env_shim_and_others_do_not() {
        assert!(posix_like_shell("/usr/bin/rsh"));
        assert!(posix_like_shell("bash"));
        assert!(posix_like_shell("/bin/sh"));
        assert!(!posix_like_shell("/usr/bin/fish"));
        assert!(!posix_like_shell("pwsh"));

        let prologue = shell_prologue("/usr/bin/rsh");
        assert!(prologue.contains("/usr/bin/env"), "{prologue}");
        assert_eq!(shell_prologue("/usr/bin/fish"), "", "fish gets no prologue");
    }
}
