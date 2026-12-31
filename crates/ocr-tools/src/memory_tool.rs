//! The always-available `memory` tool backed by the project's SQLite store.
//!
//! Modelled on Cody Reichenbach's `opencode-memory` plugin. Every agent gets
//! this tool regardless of its read-only restrictions, and the runtime also
//! injects [`ocr_memory::MemoryStore::digest`] into every system prompt.

use crate::{Tool, ToolContext, ToolError};
use async_trait::async_trait;
use ocr_memory::{
    format_memory, MemoryStore, RememberInput, SearchInput, UpdateInput, DEFAULT_DIGEST_CHARS,
    MAX_CONTENT_CHARS, MEMORY_KINDS,
};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Memory tool handle sharing the project's store with the runtime.
pub struct MemoryTool {
    store: Arc<Mutex<MemoryStore>>,
}

impl MemoryTool {
    /// Wrap a shared memory store.
    pub fn new(store: Arc<Mutex<MemoryStore>>) -> Self {
        Self { store }
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn tags_arg(args: &Value) -> Vec<String> {
    args.get("tags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn limit_arg(args: &Value) -> Option<usize> {
    args.get("limit").and_then(Value::as_u64).map(|v| v as usize)
}

fn search_input(args: &Value, default_limit: usize) -> SearchInput {
    let query = str_arg(args, "query").map(str::to_string);
    SearchInput {
        query: query.clone(),
        kind: str_arg(args, "kind").map(str::to_string),
        tag: str_arg(args, "tag").map(str::to_string),
        pinned: args.get("pinned").and_then(Value::as_bool),
        run_id: str_arg(args, "run_id").map(str::to_string),
        include_archived: args
            .get("include_archived")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        limit: limit_arg(args).or(Some(default_limit)),
        touch: query.is_some(),
    }
}

#[async_trait]
impl Tool for MemoryTool {
    fn name(&self) -> &'static str {
        "memory"
    }

    fn description(&self) -> &'static str {
        "Per-project persistent memory backed by SQLite. This tool is ALWAYS available and MUST be used by every agent: call action=recall before acting or guessing, and action=remember for durable facts, decisions, preferences, conventions, progress and handoffs. The project's active lifecycle state, pinned memories and recent memories are also auto-injected into every model call.\nActions:\n- remember: store a memory (content required; kind, title, tags, importance 1-5, pinned, run_id optional). Active duplicates are deduplicated.\n- recall: search memories by query and/or kind/tag/pinned/run_id filters; updates access stats.\n- get: return one memory in full by id.\n- list: list recent/pinned memories with filters.\n- update: edit title/content/kind/tags/importance/pinned by id.\n- archive / restore: soft-delete or recover a memory by id.\n- status: project identity, database path, counts and last lifecycle sync.\n- recap: render the memory + lifecycle digest currently injected into context.\n- sync_lifecycle: re-read .ocr/lifecycle and .opencode/lifecycle artifacts into memory."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["remember", "recall", "get", "list", "update", "archive", "restore", "status", "recap", "sync_lifecycle"],
                    "description": "Memory action to perform."
                },
                "content": {"type": "string", "description": "Memory text for remember/update (max 20,000 chars). Be specific and self-contained."},
                "title": {"type": "string", "description": "Short title for remember/update (auto-derived when omitted)."},
                "kind": {"type": "string", "description": format!("Memory kind ({} or another short slug).", MEMORY_KINDS.join(", "))},
                "tags": {"type": "array", "items": {"type": "string"}, "description": "Lowercase tags for filtering."},
                "importance": {"type": "integer", "minimum": 1, "maximum": 5, "description": "1 (low) to 5 (critical). Default 3."},
                "pinned": {"type": "boolean", "description": "Pin so the memory is always injected into context."},
                "query": {"type": "string", "description": "Search text for recall."},
                "id": {"type": "string", "description": "Memory id for get/update/archive/restore."},
                "tag": {"type": "string", "description": "Filter by tag."},
                "run_id": {"type": "string", "description": "Attach to or filter by a lifecycle run id."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "Max results (default 8 for recall with query, 20 otherwise)."},
                "include_archived": {"type": "boolean", "description": "Include archived memories in recall/list."}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn permission_target(&self, args: &Value) -> String {
        str_arg(args, "action").unwrap_or("").to_string()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext<'_>) -> Result<String, ToolError> {
        let action = str_arg(&args, "action")
            .ok_or_else(|| ToolError::Invalid("memory requires an `action`".into()))?
            .trim()
            .to_lowercase();
        let mut store = self.store.lock().await;
        match action.as_str() {
            "remember" => {
                let content = str_arg(&args, "content")
                    .ok_or_else(|| ToolError::Invalid("memory remember requires non-empty `content`".into()))?
                    .to_string();
                if content.chars().count() > MAX_CONTENT_CHARS {
                    return Err(ToolError::Invalid(format!(
                        "memory content exceeds {MAX_CONTENT_CHARS} characters"
                    )));
                }
                let memory = store
                    .remember(RememberInput {
                        content,
                        title: str_arg(&args, "title").map(str::to_string),
                        kind: str_arg(&args, "kind").map(str::to_string),
                        tags: tags_arg(&args),
                        importance: args.get("importance").and_then(Value::as_i64),
                        pinned: args.get("pinned").and_then(Value::as_bool),
                        run_id: str_arg(&args, "run_id").map(str::to_string),
                        session_id: Some(ctx.session_id.to_string()),
                        source: Some("manual".into()),
                        source_ref: None,
                    })
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                let note = if memory.deduplicated { " (existing memory refreshed)" } else { "" };
                Ok(format!("Remembered{note}:\n{}", format_memory(&memory, true)))
            }
            "recall" => {
                let query = str_arg(&args, "query");
                let input = search_input(&args, if query.is_some() { 8 } else { 20 });
                let memories = store.search(&input).map_err(|e| ToolError::Failed(e.to_string()))?;
                if memories.is_empty() {
                    return Ok(format!(
                        "No matching memories in project \"{}\"{}. Try a broader query, drop filters, or use action=remember.",
                        store.project_name,
                        query.map(|q| format!(" for query \"{q}\"")).unwrap_or_default()
                    ));
                }
                let body: Vec<String> = memories.iter().map(|m| format_memory(m, false)).collect();
                Ok(format!(
                    "Found {} {} in project \"{}\" (use action=get with an id for full content):\n\n{}",
                    memories.len(),
                    if memories.len() == 1 { "memory" } else { "memories" },
                    store.project_name,
                    body.join("\n\n")
                ))
            }
            "list" => {
                let input = search_input(&args, 20);
                let memories = store.search(&input).map_err(|e| ToolError::Failed(e.to_string()))?;
                if memories.is_empty() {
                    return Ok(format!("No memories in project \"{}\" yet. Use action=remember to add one.", store.project_name));
                }
                let body: Vec<String> = memories.iter().map(|m| format_memory(m, false)).collect();
                Ok(body.join("\n\n"))
            }
            "get" => {
                let id = str_arg(&args, "id").ok_or_else(|| ToolError::Invalid("memory get requires an `id`".into()))?;
                match store.get(id, true).map_err(|e| ToolError::Failed(e.to_string()))? {
                    Some(memory) => Ok(format_memory(&memory, true)),
                    None => Err(ToolError::Failed(format!("memory not found: {id}"))),
                }
            }
            "update" => {
                let id = str_arg(&args, "id").ok_or_else(|| ToolError::Invalid("memory update requires an `id`".into()))?;
                let patch = UpdateInput {
                    title: args.get("title").and_then(Value::as_str).map(str::to_string),
                    content: args.get("content").and_then(Value::as_str).map(str::to_string),
                    kind: args.get("kind").and_then(Value::as_str).map(str::to_string),
                    tags: args.get("tags").and_then(Value::as_array).map(|_| tags_arg(&args)),
                    importance: args.get("importance").and_then(Value::as_i64),
                    pinned: args.get("pinned").and_then(Value::as_bool),
                };
                let memory = store.update(id, patch).map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(format!("Updated:\n{}", format_memory(&memory, true)))
            }
            "archive" => {
                let id = str_arg(&args, "id").ok_or_else(|| ToolError::Invalid("memory archive requires an `id`".into()))?;
                let memory = store.archive(id).map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(format!("Archived {id}.\n{}", format_memory(&memory, false)))
            }
            "restore" => {
                let id = str_arg(&args, "id").ok_or_else(|| ToolError::Invalid("memory restore requires an `id`".into()))?;
                let memory = store.restore(id).map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(format!("Restored {id}.\n{}", format_memory(&memory, false)))
            }
            "status" => {
                let status = store.status().map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(status.render())
            }
            "recap" => store
                .digest(DEFAULT_DIGEST_CHARS, Some(ctx.session_id))
                .map_err(|e| ToolError::Failed(e.to_string())),
            "sync_lifecycle" => {
                let summary = store.sync_lifecycle().map_err(|e| ToolError::Failed(e.to_string()))?;
                let dirs = if summary.dirs.is_empty() { "(no lifecycle directories found)".to_string() } else { summary.dirs.join(", ") };
                Ok(format!(
                    "Lifecycle sync complete for \"{}\"\nDirectories: {dirs}\nRuns scanned: {} · created: {} · updated: {} · unchanged: {}",
                    store.project_name, summary.scanned, summary.created, summary.updated, summary.unchanged
                ))
            }
            other => Err(ToolError::Invalid(format!(
                "unknown memory action `{other}`; use remember, recall, get, list, update, archive, restore, status, recap or sync_lifecycle"
            ))),
        }
    }
}
