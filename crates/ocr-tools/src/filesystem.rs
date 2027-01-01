//! Filesystem, search and todo tools.

use crate::{
    display_path, names_its_own_location, optional_str, require_str, resolve_explicit, resolve_for_write,
    resolve_in_workspace, truncate_output, Tool, ToolContext, ToolError, MAX_TOOL_OUTPUT_CHARS,
};
use async_trait::async_trait;
use globset::{Glob, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_LINE_CHARS: usize = 2_000;
const MAX_READ_LIMIT: usize = 5_000;
const MAX_GLOB_RESULTS: usize = 100;
const MAX_LIST_ENTRIES: usize = 500;
const MAX_GREP_FILE_BYTES: u64 = 4 * 1024 * 1024;

fn path_target(args: &Value) -> String {
    args.get("path")
        .and_then(Value::as_str)
        .unwrap_or(".")
        .to_string()
}

/// Resolve a read-side path for `read`, `glob`, `grep` and `list`.
///
/// One policy for all five tools: a path that names its own location (absolute
/// or `~/…`) is honoured because Cody Reichenbach named it himself, so a session
/// can read back `~/ocr_issues.md` with the normal tools instead of a shell
/// heredoc; anything resolved *relative* to the workspace must still stay inside
/// it, so an accidental `../..` traversal or a planted symlink cannot escape.
/// The permission layer still gates every call.
fn resolve_read(workspace: &Path, raw: &str) -> Result<PathBuf, ToolError> {
    if names_its_own_location(raw) {
        resolve_explicit(workspace, raw)
    } else {
        resolve_in_workspace(workspace, raw)
    }
}

/// Skip dependency/build control directories during recursive walks.
fn skip_dir(entry: &ignore::DirEntry) -> bool {
    if entry.depth() == 0 || !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
        return false;
    }
    matches!(
        entry.file_name().to_str(),
        Some(".git" | "target" | "node_modules" | ".venv" | "dist" | "build")
    )
}

fn build_walker(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .follow_links(false)
        .max_depth(Some(24))
        .filter_entry(|entry| !skip_dir(entry))
        .build()
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolError> {
    Glob::new(pattern)
        .map(|glob| glob.compile_matcher())
        .map_err(|e| ToolError::Invalid(format!("invalid glob `{pattern}`: {e}")))
}

/// Read a text file with line numbers and pagination.
pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &'static str {
        "read"
    }
    fn description(&self) -> &'static str {
        "Read a UTF-8 text file. Returns line-numbered content. Relative paths resolve inside the workspace; an absolute path or `~/...` is honoured as named, so a file outside the workspace can be read too. Use offset (1-based line) and limit (default 2000) for large files."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path relative to the workspace, or an absolute/`~/...` path outside it."},
                "offset": {"type": "integer", "minimum": 1, "description": "First line to read (1-based)."},
                "limit": {"type": "integer", "minimum": 1, "maximum": MAX_READ_LIMIT, "description": "Maximum lines to return."}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let raw = require_str(&args, "path")?;
        let path = resolve_read(ctx.workspace, raw)?;
        if path.is_dir() {
            return Err(ToolError::Invalid(format!(
                "`{raw}` is a directory; use the list tool"
            )));
        }
        let bytes = fs::read(&path).map_err(|e| ToolError::Failed(format!("cannot read `{raw}`: {e}")))?;
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return Err(ToolError::Invalid(format!("`{raw}` appears to be a binary file")));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 {
            return Ok(format!("(empty file) {}", display_path(ctx.workspace, &path)));
        }
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(2000)
            .clamp(1, MAX_READ_LIMIT as u64) as usize;
        if offset > total {
            return Err(ToolError::Invalid(format!(
                "offset {offset} is beyond end of file ({total} lines)"
            )));
        }
        let start = offset - 1;
        let end = (start + limit).min(total);
        let width = total.to_string().len();
        let mut out = String::new();
        for (index, line) in lines[start..end].iter().enumerate() {
            let line = truncate_chars_inline(line, MAX_LINE_CHARS);
            out.push_str(&format!(
                "{:>width$}| {}\n",
                start + index + 1,
                line,
                width = width
            ));
        }
        if end < total {
            out.push_str(&format!(
                "\n... ({} more lines; use offset={} to continue)",
                total - end,
                end + 1
            ));
        }
        Ok(truncate_output(&out, MAX_TOOL_OUTPUT_CHARS))
    }
}

fn truncate_chars_inline(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// Create or overwrite a file, creating parent directories as needed.
pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &'static str {
        "write"
    }
    fn description(&self) -> &'static str {
        "Create or overwrite a file with the given content. Parent directories are created automatically. Absolute paths and paths outside the workspace are allowed."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File path relative to the workspace."},
                "content": {"type": "string", "description": "Full file content to write."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let raw = require_str(&args, "path")?;
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Invalid("missing required string argument `content`".into()))?;
        let path = resolve_for_write(ctx.workspace, raw)?;
        if path.is_dir() {
            return Err(ToolError::Invalid(format!("`{raw}` is a directory")));
        }
        let existed = path.exists();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ToolError::Failed(format!("cannot create parent directory: {e}")))?;
        }
        fs::write(&path, content.as_bytes())
            .map_err(|e| ToolError::Failed(format!("cannot write `{raw}`: {e}")))?;
        Ok(format!(
            "{} {} ({} bytes, {} lines)",
            if existed { "Overwrote" } else { "Created" },
            display_path(ctx.workspace, &path),
            content.len(),
            content.lines().count()
        ))
    }
}

/// Replace exact text in a UTF-8 file.
pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &'static str {
        "edit"
    }
    fn description(&self) -> &'static str {
        "Replace exact text in a file. Absolute paths and paths outside the workspace are allowed. oldString must match exactly; if it occurs more than once set replaceAll=true or provide more surrounding context."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "File to edit."},
                "oldString": {"type": "string", "description": "Exact existing text to replace."},
                "newString": {"type": "string", "description": "Replacement text (may be empty to delete)."},
                "replaceAll": {"type": "boolean", "description": "Replace every occurrence (default false)."}
            },
            "required": ["path", "oldString", "newString"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let raw = require_str(&args, "path")?;
        let old = args
            .get("oldString")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolError::Invalid("oldString must be a non-empty string".into()))?;
        let new = args
            .get("newString")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::Invalid("missing required string argument `newString`".into()))?;
        let replace_all = args.get("replaceAll").and_then(Value::as_bool).unwrap_or(false);
        let path = resolve_for_write(ctx.workspace, raw)?;
        if path.is_dir() {
            return Err(ToolError::Invalid(format!("`{raw}` is a directory")));
        }
        let text = fs::read_to_string(&path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ToolError::Invalid(format!("file not found: `{raw}`"))
            } else {
                ToolError::Failed(format!("cannot read `{raw}` as UTF-8 text: {e}"))
            }
        })?;
        let count = text.matches(old).count();
        if count == 0 {
            return Err(ToolError::Invalid(format!(
                "oldString was not found in `{raw}`; read the file and copy the exact text (including whitespace)"
            )));
        }
        if count > 1 && !replace_all {
            return Err(ToolError::Invalid(format!(
                "oldString occurs {count} times in `{raw}`; add surrounding context or set replaceAll=true"
            )));
        }
        let replaced = if replace_all {
            text.replace(old, new)
        } else {
            text.replacen(old, new, 1)
        };
        fs::write(&path, replaced.as_bytes())
            .map_err(|e| ToolError::Failed(format!("cannot write `{raw}`: {e}")))?;
        let changed = if replace_all { count } else { 1 };
        Ok(format!(
            "Edited {}: replaced {} occurrence{}",
            display_path(ctx.workspace, &path),
            changed,
            if changed == 1 { "" } else { "s" }
        ))
    }
}

/// Find files by glob pattern.
pub struct GlobTool;

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &'static str {
        "glob"
    }
    fn description(&self) -> &'static str {
        "Find files matching a glob pattern (e.g. `**/*.rs`, `src/**/*.ts`) under the workspace or a subdirectory; an absolute path or `~/...` is honoured as named. Results are newest first, capped at 100."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Glob pattern to match relative paths."},
                "path": {"type": "string", "description": "Directory or file to search (default workspace root)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let pattern = require_str(&args, "pattern")?;
        let matcher = compile_glob(pattern)?;
        let root = resolve_read(ctx.workspace, optional_str(&args, "path").unwrap_or("."))?;
        if !root.exists() {
            return Err(ToolError::Invalid(format!(
                "search path does not exist: `{}`",
                path_target(&args)
            )));
        }
        let mut matches: Vec<(PathBuf, SystemTime)> = Vec::new();
        if root.is_file() {
            let name = root.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matcher.is_match(name) || matcher.is_match(display_path(ctx.workspace, &root)) {
                matches.push((
                    root.clone(),
                    fs::metadata(&root)
                        .and_then(|m| m.modified())
                        .unwrap_or(SystemTime::UNIX_EPOCH),
                ));
            }
        } else {
            for entry in build_walker(&root).flatten() {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                let rel_to_root = path.strip_prefix(&root).unwrap_or(path);
                let rel_to_workspace = path.strip_prefix(ctx.workspace).unwrap_or(path);
                if matcher.is_match(rel_to_root) || matcher.is_match(rel_to_workspace) {
                    let modified = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(SystemTime::UNIX_EPOCH);
                    matches.push((path.to_path_buf(), modified));
                }
            }
        }
        if matches.is_empty() {
            return Ok(format!("No files matched `{pattern}`."));
        }
        matches.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let total = matches.len();
        matches.truncate(MAX_GLOB_RESULTS);
        let mut out: Vec<String> = matches
            .iter()
            .map(|(path, _)| display_path(ctx.workspace, path))
            .collect();
        if total > MAX_GLOB_RESULTS {
            out.push(format!("... ({} more matches)", total - MAX_GLOB_RESULTS));
        }
        Ok(out.join("\n"))
    }
}

/// Search file contents with a regular expression.
pub struct GrepTool;

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &'static str {
        "grep"
    }
    fn description(&self) -> &'static str {
        "Search files with a regular expression. Optional `include` glob filters filenames (e.g. `*.rs`). The search root is the workspace by default; an absolute path or `~/...` is honoured as named. Returns path:line: text, capped at `limit` matches."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Regular expression to search for."},
                "path": {"type": "string", "description": "File or directory to search (default workspace root)."},
                "include": {"type": "string", "description": "Optional glob for filenames, e.g. `*.rs` or `**/*.md`."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum matches (default 100)."}
            },
            "required": ["pattern"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let pattern = require_str(&args, "pattern")?;
        let regex = RegexBuilder::new(pattern)
            .size_limit(2 * 1024 * 1024)
            .build()
            .map_err(|e| ToolError::Invalid(format!("invalid regex `{pattern}`: {e}")))?;
        let include = match optional_str(&args, "include") {
            Some(glob) => Some(compile_glob(glob)?),
            None => None,
        };
        let root = resolve_read(ctx.workspace, optional_str(&args, "path").unwrap_or("."))?;
        if !root.exists() {
            return Err(ToolError::Invalid(format!(
                "search path does not exist: `{}`",
                path_target(&args)
            )));
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 500) as usize;
        let mut files: Vec<PathBuf> = Vec::new();
        if root.is_file() {
            files.push(root.clone());
        } else {
            for entry in build_walker(&root).flatten() {
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                if let Some(matcher) = &include {
                    let rel_to_root = path.strip_prefix(&root).unwrap_or(path);
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if !(matcher.is_match(rel_to_root) || matcher.is_match(name)) {
                        continue;
                    }
                }
                files.push(path.to_path_buf());
            }
        }
        files.sort();
        let mut matches: Vec<String> = Vec::new();
        let mut hit_limit = false;
        'files: for file in files {
            let Some(meta) = fs::metadata(&file).ok() else {
                continue;
            };
            if meta.len() > MAX_GREP_FILE_BYTES || meta.len() == 0 {
                continue;
            }
            let Ok(bytes) = fs::read(&file) else { continue };
            if bytes.iter().take(8192).any(|b| *b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let display = display_path(ctx.workspace, &file);
            for (number, line) in text.lines().enumerate() {
                if regex.is_match(line) {
                    matches.push(format!(
                        "{display}:{}: {}",
                        number + 1,
                        truncate_chars_inline(line.trim_end(), 500)
                    ));
                    if matches.len() >= limit {
                        hit_limit = true;
                        break 'files;
                    }
                }
            }
        }
        if matches.is_empty() {
            return Ok(format!("No matches found for `{pattern}`."));
        }
        let mut out = matches.join("\n");
        if hit_limit {
            out.push_str(&format!("\n... (stopped at limit {limit})"));
        }
        Ok(truncate_output(&out, MAX_TOOL_OUTPUT_CHARS))
    }
}

/// List a directory.
pub struct ListTool;

#[async_trait]
impl Tool for ListTool {
    fn name(&self) -> &'static str {
        "list"
    }
    fn description(&self) -> &'static str {
        "List entries in a directory (directories end with `/`). Defaults to the workspace; an absolute path or `~/...` is honoured as named."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": "Directory to list (default workspace root)."}},
            "additionalProperties": false
        })
    }
    fn permission_target(&self, args: &Value) -> String {
        path_target(args)
    }
    fn read_only(&self) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let raw = optional_str(&args, "path").unwrap_or(".");
        let path = resolve_read(ctx.workspace, raw)?;
        if !path.exists() {
            return Err(ToolError::Invalid(format!("path does not exist: `{raw}`")));
        }
        if path.is_file() {
            return Ok(display_path(ctx.workspace, &path));
        }
        let mut entries: Vec<(String, bool)> = Vec::new();
        for entry in
            fs::read_dir(&path).map_err(|e| ToolError::Failed(format!("cannot list `{raw}`: {e}")))?
        {
            let entry = entry.map_err(|e| ToolError::Failed(e.to_string()))?;
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let display = display_path(ctx.workspace, &entry.path());
            entries.push((format!("{display}{}", if is_dir { "/" } else { "" }), is_dir));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        if entries.is_empty() {
            return Ok("(empty directory)".into());
        }
        let total = entries.len();
        entries.truncate(MAX_LIST_ENTRIES);
        let mut out: Vec<String> = entries.into_iter().map(|(name, _)| name).collect();
        if total > MAX_LIST_ENTRIES {
            out.push(format!("... ({} more entries)", total - MAX_LIST_ENTRIES));
        }
        Ok(out.join("\n"))
    }
}

/// Validate and render a structured todo list (mirrors OpenCode's todowrite).
pub struct TodoWriteTool;

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &'static str {
        "todowrite"
    }
    fn description(&self) -> &'static str {
        "Record or update the task list for the current work. Each todo has content, status (pending|in_progress|completed) and optional priority (high|medium|low)."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "maxItems": 100,
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string"},
                            "content": {"type": "string"},
                            "status": {"type": "string", "enum": ["pending", "in_progress", "completed"]},
                            "priority": {"type": "string", "enum": ["high", "medium", "low"]}
                        },
                        "required": ["content", "status"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["todos"],
            "additionalProperties": false
        })
    }
    fn permission_target(&self, _args: &Value) -> String {
        "todos".into()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let todos = args
            .get("todos")
            .and_then(Value::as_array)
            .ok_or_else(|| ToolError::Invalid("missing required array argument `todos`".into()))?;
        if todos.len() > 100 {
            return Err(ToolError::Invalid("at most 100 todos are allowed".into()));
        }
        let mut lines = Vec::new();
        let mut done = 0usize;
        for (index, todo) in todos.iter().enumerate() {
            let content = todo
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| ToolError::Invalid(format!("todo {} is missing content", index + 1)))?;
            let status = todo.get("status").and_then(Value::as_str).unwrap_or("pending");
            let mark = match status {
                "completed" => {
                    done += 1;
                    "x"
                }
                "in_progress" => "~",
                "pending" => " ",
                other => return Err(ToolError::Invalid(format!("invalid todo status `{other}`"))),
            };
            let priority = todo
                .get("priority")
                .and_then(Value::as_str)
                .filter(|p| matches!(*p, "high" | "medium" | "low"));
            let suffix = priority.map(|p| format!(" ({p})")).unwrap_or_default();
            lines.push(format!(
                "[{mark}] {}{}",
                truncate_chars_inline(content, 200),
                suffix
            ));
            let _ = ctx.session_id;
        }
        Ok(format!(
            "Todo list updated: {}/{} completed\n{}",
            done,
            todos.len(),
            lines.join("\n")
        ))
    }
}
