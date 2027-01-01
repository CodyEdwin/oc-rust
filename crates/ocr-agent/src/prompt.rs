//! System prompt assembly, user-name injection, mandatory memory rules,
//! transcript conversion and bounded context fitting.

use chrono::Utc;
use ocr_config::{AgentDef, Config, InstructionFile};
use ocr_provider::{Model, ProviderMessage, Role, ToolCall};
use ocr_session::{Message, Part, Session};

/// Maximum characters reserved for project instructions in the system prompt.
pub const MAX_INSTRUCTIONS_CHARS: usize = 36_000;

/// Replace `{user_name}` with the configured name (default `Cody Reichenbach`).
pub fn render_user_name(template: &str, user_name: &str) -> String {
    template.replace("{user_name}", user_name)
}

/// Build the full system prompt for one model call.
///
/// The memory digest is inserted verbatim and refreshed before every step, so
/// lifecycle changes made by tool calls show up on the next model request.
pub fn build_system_prompt(
    agent: &AgentDef,
    config: &Config,
    workspace: &std::path::Path,
    model: &Model,
    instructions: &[InstructionFile],
    memory_digest: &str,
) -> String {
    let user_name = config.user_name();
    let mut prompt = String::new();
    prompt.push_str(&format!(
        "You are ocr, a low-memory Rust coding agent (author: Cody Reichenbach) running as the `{}` agent.\n\
         You work directly in the user's workspace with tools, streaming answers and persisting sessions.\n\n",
        agent.name
    ));
    prompt.push_str(&format!(
        "## How to address the user\n\
         Always address the person you are helping as {user_name}. Never call them \"user\" or a generic placeholder.\n\
         Use their name the same way in your private reasoning and visible replies.\n\n"
    ));
    prompt.push_str(
        "## Mandatory memory (every agent, every task)\n\
         You MUST use the `memory` tool in every task, including read-only agents:\n\
         - Before acting, exploring, or asking the user to repeat anything, call memory with action=recall for relevant context.\n\
         - When you learn a durable fact, decision, preference, convention, progress update or handoff, call memory with action=remember.\n\
         - The project's pinned memories, recent memories and active lifecycle state are auto-injected below as <context key=\"ocr-memory\"> and refreshed before each model call. Use action=recall or action=get for full details.\n\
         - Never claim something is remembered unless a memory tool call succeeded.\n\n",
    );
    prompt.push_str("## Agent instructions\n");
    let rendered = render_user_name(&agent.prompt, &user_name);
    prompt.push_str(rendered.trim());
    prompt.push_str("\n\n");
    prompt.push_str(&format!(
        "## Environment\n\
         - Workspace: {}\n\
         - Platform: {}\n\
         - Date (UTC): {}\n\
         - Model: {} ({})\n\
         - Active agent: {}\n\
         - Allowed tools: {}\n\n",
        workspace.display(),
        std::env::consts::OS,
        Utc::now().format("%Y-%m-%d"),
        model.id,
        model.reference(),
        agent.name,
        agent.allowed_tools().join(", ")
    ));
    prompt.push_str(
        "Use tools to inspect first, make focused changes, and verify your work. Prefer absolute certainty over guessing.\n",
    );

    if !instructions.is_empty() {
        prompt.push_str("\n## Project and global instructions\n");
        let mut budget = MAX_INSTRUCTIONS_CHARS;
        for file in instructions {
            if budget == 0 {
                break;
            }
            let header = format!("\n### {}\n", file.path);
            let body = if file.content.chars().count() > budget {
                file.content.chars().take(budget).collect::<String>()
            } else {
                file.content.clone()
            };
            budget = budget.saturating_sub(header.chars().count() + body.chars().count());
            prompt.push_str(&header);
            prompt.push_str(body.trim());
            prompt.push('\n');
        }
    }

    prompt.push_str("\n## Project memory (auto-injected, always on)\n");
    prompt.push_str(memory_digest.trim());
    prompt.push('\n');
    prompt
}

/// Convert persisted session messages into provider-neutral messages.
///
/// Assistant tool parts become `tool_calls`, and each tool part also becomes a
/// following tool-result message. Empty assistant messages (for example failed
/// calls) are skipped so providers never receive malformed turns.
pub fn transcript_messages(session: &Session) -> Vec<ProviderMessage> {
    let mut out = Vec::new();
    for message in &session.messages {
        match message.role.as_str() {
            "user" => {
                let text = message.text();
                if !text.trim().is_empty() {
                    out.push(ProviderMessage::user(text));
                }
            }
            "assistant" => {
                let text = message.text();
                let calls: Vec<ToolCall> = message
                    .tools()
                    .map(|(call_id, name, input, _, _)| ToolCall {
                        id: call_id.to_string(),
                        name: name.to_string(),
                        arguments: serde_json::to_string(input).unwrap_or_else(|_| "{}".into()),
                    })
                    .collect();
                if text.trim().is_empty() && calls.is_empty() {
                    continue;
                }
                out.push(ProviderMessage::assistant(text, None, calls));
                for (call_id, name, _, output, error) in message.tools() {
                    let result = output.or(error).unwrap_or("(no output)");
                    out.push(ProviderMessage::tool_result(call_id, name, result));
                }
            }
            _ => {}
        }
    }
    out
}

/// Fit a transcript into a character budget while preserving message structure.
///
/// Older tool outputs shrink first, then older assistant text, then older user
/// turns; the newest user prompt is preserved unless it alone exceeds the budget.
pub fn fit_transcript(mut messages: Vec<ProviderMessage>, max_chars: usize) -> Vec<ProviderMessage> {
    let max_chars = max_chars.max(4_000);
    let last_user = messages.iter().rposition(|m| m.role == Role::User);
    let mut total = total_chars(&messages);
    if total <= max_chars {
        return messages;
    }

    // Pass 1: trim older tool results.
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(i, m)| m.role == Role::Tool && Some(*i) != last_user)
        .map(|(i, _)| i)
        .collect();
    let tool_count = tool_indices.len();
    for (position, index) in tool_indices.into_iter().enumerate() {
        if total <= max_chars {
            break;
        }
        // Keep the most recent few tool results larger.
        let target = if position + 4 >= tool_count { 6_000 } else { 2_000 };
        if shrink(&mut messages[index].text, target) {
            total = total_chars(&messages);
        }
    }

    // Pass 2: trim assistant text from oldest to newest.
    for index in 0..messages.len() {
        if total <= max_chars {
            break;
        }
        if messages[index].role == Role::Assistant && shrink(&mut messages[index].text, 4_000) {
            total = total_chars(&messages);
        }
    }

    // Pass 3: trim older user/assistant/tool text to a small floor.
    for index in 0..messages.len() {
        if total <= max_chars {
            break;
        }
        if Some(index) == last_user {
            continue;
        }
        if shrink(&mut messages[index].text, 800) {
            total = total_chars(&messages);
        }
    }

    // Last resort: the newest user prompt is itself too large (or tool args are huge).
    if total > max_chars {
        if let Some(index) = last_user {
            if messages[index].text.chars().count() > max_chars / 2 {
                let target = (max_chars / 2).max(1_000);
                shrink(&mut messages[index].text, target);
                total = total_chars(&messages);
            }
        }
    }
    if total > max_chars {
        for message in &mut messages {
            if total <= max_chars {
                break;
            }
            for call in &mut message.tool_calls {
                let before = call.arguments.chars().count();
                if before > 500 {
                    call.arguments = truncate_middle(&call.arguments, 500);
                    total = total.saturating_sub(before.saturating_sub(call.arguments.chars().count()));
                }
            }
        }
    }

    // Pass 4: drop the oldest messages until the budget is actually met.
    //
    // Shrinking alone cannot get under the budget once a session grows past a
    // few hundred turns: every message keeps an 800-char floor, so a long
    // session stays far over `max_chars` and the model is re-billed for
    // hundreds of thousands of prompt tokens on every single step (the
    // measured cost was a median of ~200k prompt tokens per request). Upstream
    // OpenCode compacts instead of replaying everything, so do the same: keep
    // the most recent messages (and always the newest user prompt), dropping
    // whole old exchanges from the front.
    if total > max_chars {
        let last_user_index = messages.iter().rposition(|m| m.role == Role::User);
        let mut dropped = 0usize;
        while total > max_chars {
            // Never drop the newest user prompt; stop when only it is left.
            let Some(index) = (0..messages.len()).find(|index| {
                Some(*index) != last_user_index && *index != last_user_index.unwrap_or(usize::MAX)
            }) else {
                break;
            };
            // Drop a leading run of messages that start at a user message or
            // tool result so the history keeps a valid shape: never lead with
            // an assistant tool-call that has no preceding prompt, and never
            // lead with a tool result whose call was dropped.
            let mut end = index + 1;
            while end < messages.len() && Some(end) != last_user_index && messages[end].role != Role::User {
                // Keep the first non-user message only when it is an
                // assistant turn with its own tool results attached.
                if messages[end].role == Role::Assistant && messages[end].tool_calls.is_empty() {
                    break;
                }
                end += 1;
            }
            total = total.saturating_sub(
                messages[index..end]
                    .iter()
                    .map(|m| {
                        m.text.chars().count()
                            + m.tool_calls
                                .iter()
                                .map(|c| c.name.chars().count() + c.arguments.chars().count())
                                .sum::<usize>()
                    })
                    .sum::<usize>(),
            );
            messages.drain(index..end);
            dropped += end - index;
            if dropped > 10_000 {
                break;
            }
        }
    }
    messages
}

fn total_chars(messages: &[ProviderMessage]) -> usize {
    messages
        .iter()
        .map(|m| {
            m.text.chars().count()
                + m.tool_calls
                    .iter()
                    .map(|c| c.name.chars().count() + c.arguments.chars().count())
                    .sum::<usize>()
        })
        .sum()
}

fn shrink(text: &mut String, target: usize) -> bool {
    if text.chars().count() <= target {
        return false;
    }
    *text = truncate_middle(text, target);
    true
}

fn truncate_middle(text: &str, target: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= target {
        return text.to_string();
    }
    let marker = "\n... [truncated] ...\n";
    let marker_len = marker.chars().count();
    if target <= marker_len + 4 {
        return chars.into_iter().take(target).collect();
    }
    let keep = target - marker_len;
    let head = keep * 2 / 3;
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push_str(marker);
    out.extend(chars[chars.len() - tail..].iter());
    out
}

/// Maximum transcript characters derived from the model's context window.
pub fn transcript_budget(model: &Model) -> usize {
    let tokens = model.context_limit.min(1_000_000) as usize;
    (tokens.saturating_mul(4).saturating_mul(55) / 100).clamp(24_000, 320_000)
}

/// Build a ProviderMessage from persisted message parts (used by tests).
pub fn assistant_from_parts(text: &str, reasoning: Option<&str>, parts: &[Part]) -> Message {
    let mut message = Message::assistant(None, None);
    message.parts.push(Part::text(text));
    if let Some(reasoning) = reasoning {
        message.parts.push(Part::Reasoning {
            text: reasoning.to_string(),
        });
    }
    message.parts.extend(parts.iter().cloned());
    message
}

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_config::builtin_agents;

    fn model(context: u64) -> Model {
        Model {
            provider: "opencode-go".into(),
            id: "test-model".into(),
            name: "Test".into(),
            protocol: ocr_provider::Protocol::ChatCompletions,
            base_url: "http://x".into(),
            context_limit: context,
            output_limit: 1000,
            tools: true,
            reasoning: false,
            reasoning_efforts: vec![],
            input_modalities: vec![],
            cost_input: None,
            cost_output: None,
            cost_cache_read: None,
        }
    }

    #[test]
    fn prompt_injects_user_name_memory_rules_digest_and_instructions() {
        let agents = builtin_agents();
        let agent = agents.iter().find(|a| a.name == "autopilot").unwrap();
        let mut config = Config {
            user_name: "Cody Reichenbach".into(),
            ..Default::default()
        };
        let instructions = vec![ocr_config::InstructionFile {
            path: "AGENTS.md".into(),
            content: "Use Rust for build scripts.".into(),
        }];
        let prompt = build_system_prompt(
            agent,
            &config,
            std::path::Path::new("/tmp/ws"),
            &model(100_000),
            &instructions,
            "<context key=\"ocr-memory\">Pinned: Rust-only tooling</context>",
        );
        assert!(prompt.contains("Always address the person you are helping as Cody Reichenbach"));
        assert!(prompt.contains("MUST use the `memory` tool"));
        assert!(prompt.contains("<context key=\"ocr-memory\">Pinned: Rust-only tooling</context>"));
        assert!(prompt.contains("### AGENTS.md"));
        assert!(prompt.contains("Use Rust for build scripts."));
        assert!(!prompt.contains("{user_name}"));
        assert!(prompt.contains("autopilot"));
        assert!(prompt.contains("memory"));
        // Custom user name overrides everywhere, including agent prompt placeholders.
        config.user_name = "Ada Lovelace".into();
        let custom = build_system_prompt(
            agent,
            &config,
            std::path::Path::new("/tmp/ws"),
            &model(100_000),
            &[],
            "digest",
        );
        assert!(custom.contains("Always address the person you are helping as Ada Lovelace"));
        assert!(!custom.contains("helping as Cody Reichenbach"));
    }

    #[test]
    fn transcript_conversion_handles_tool_calls_and_results() {
        let mut session = Session {
            meta: ocr_session::SessionMeta {
                id: "ses_test".into(),
                title: "t".into(),
                directory: "/tmp".into(),
                created_at: "now".into(),
                updated_at: "now".into(),
                model: None,
                agent: None,
                parent_id: None,
                tokens: Default::default(),
                message_count: 0,
            },
            messages: vec![Message::user("hello")],
        };
        let mut assistant = Message::assistant(Some("m".into()), Some("p".into()));
        assistant.parts.push(Part::text("calling"));
        assistant.parts.push(Part::Tool {
            call_id: "call_1".into(),
            name: "read".into(),
            input: serde_json::json!({"path": "a"}),
            output: Some("contents".into()),
            error: None,
            status: "completed".into(),
        });
        session.messages.push(assistant);
        session.messages.push(Message::user("next"));
        let messages = transcript_messages(&session);
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(messages[1].tool_calls[0].id, "call_1");
        assert_eq!(messages[1].tool_calls[0].arguments, "{\"path\":\"a\"}");
        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[2].text, "contents");
        assert_eq!(messages[3].text, "next");
    }

    #[test]
    fn fit_transcript_bounds_size_and_preserves_last_user_prompt() {
        let big = "x".repeat(50_000);
        let messages = vec![
            ProviderMessage::user("old user ".to_string() + &big),
            ProviderMessage::assistant("old assistant ".to_string() + &big, None, vec![]),
            ProviderMessage::tool_result("c1", "read", "tool ".to_string() + &big),
            ProviderMessage::assistant("recent assistant ".to_string() + &big, None, vec![]),
            ProviderMessage::user("newest question: summarize"),
        ];
        let fitted = fit_transcript(messages, 10_000);
        assert!(total_chars(&fitted) <= 10_000, "total {}", total_chars(&fitted));
        assert_eq!(fitted.last().unwrap().text, "newest question: summarize");
        let huge_user = vec![ProviderMessage::user("y".repeat(30_000))];
        let fitted = fit_transcript(huge_user, 8_000);
        assert!(total_chars(&fitted) <= 8_000);
    }

    /// A long session must stay inside the budget. Before the fix, every
    /// message kept an 800-char floor so the history stayed many times over
    /// budget and the model was re-billed for ~200k prompt tokens per step.
    #[test]
    fn long_session_is_actually_bounded_and_keeps_the_newest_turns() {
        let mut messages = Vec::new();
        for turn in 0..400 {
            messages.push(ProviderMessage::user(format!("user turn {turn}")));
            messages.push(ProviderMessage::assistant(
                format!("assistant answer {turn} {}", "y".repeat(2_000)),
                None,
                vec![],
            ));
            messages.push(ProviderMessage::tool_result(
                format!("c{turn}"),
                "shell",
                format!("tool output {turn} {}", "z".repeat(8_000)),
            ));
        }
        let budget = 60_000;
        let fitted = fit_transcript(messages, budget);
        assert!(
            total_chars(&fitted) <= budget,
            "long session exceeded budget: {} > {budget}",
            total_chars(&fitted)
        );
        // The newest turns survive so the model still has working context.
        let text: String = fitted.iter().map(|m| m.text.clone()).collect();
        assert!(text.contains("user turn 399"), "newest user turn dropped");
        assert!(text.contains("assistant answer 399"), "newest answer dropped");
        // Oldest turns are dropped to keep the request cheap.
        assert!(
            !text.contains("user turn 0\n") && !text.contains("user turn 1 "),
            "old turns kept"
        );
    }

    #[test]
    fn transcript_budget_scales_and_clamps() {
        assert_eq!(transcript_budget(&model(1_000)), 24_000);
        assert!(transcript_budget(&model(200_000)) > 100_000);
        assert_eq!(transcript_budget(&model(10_000_000)), 320_000);
    }
}
