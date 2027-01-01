//! System prompt assembly, user-name injection, mandatory memory rules,
//! transcript conversion and bounded context fitting.

use chrono::Utc;
use ocr_config::{AgentDef, Config, InstructionFile};
use ocr_provider::{Model, ProviderMessage, Role, ToolCall};
use ocr_session::{Message, Part, Session};

/// Maximum characters kept for a tool result in the replayed transcript.
///
/// Fixed per message so a result is never re-truncated as the session grows
/// (a moving cap rewrites the middle of an already-cached prompt prefix).
///
/// Sized so a full `memory recall` / `read` result survives: at 2 000 chars the
/// tail of every recall was cut off, so the model could not see what it had
/// just fetched and re-ran the same query forever (a live session looped
/// `memory recall` + `lifecycle status` for 1 500+ steps). It stays uniform
/// across ages on purpose — an age-based allowance re-truncates a message as
/// it ages and re-bills the whole cached prefix, which is the bug the
/// fixed per-role caps were introduced to fix.
pub const TOOL_TEXT_CAP: usize = 12_000;

/// Maximum characters kept for an assistant message in the replayed transcript.
pub const ASSISTANT_TEXT_CAP: usize = 4_000;

/// Maximum characters kept for any older (non-last-user) message body.
pub const TEXT_FLOOR_CHARS: usize = 800;

/// Maximum characters kept for a tool call's JSON arguments in the replay.
pub const MAX_TOOL_ARG_CHARS: usize = 500;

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
    // Cody Reichenbach's rule: a message he sends mid-turn is additive. The
    // wording is fixed system-prompt text (never derived from the message) so it
    // stays prompt-cache stable and applies to every mid-turn user message, even
    // when a provider rewrites or drops the steered message's framing.
    prompt.push_str(
        "## Mid-turn messages are additive\n\
         Cody Reichenbach may send a message while a turn is running. Such a message is delivered\n\
         as a user message without cancelling the turn, and it is ALWAYS additive:\n\
         - Keep doing what you were already doing: same run, plan, phases, tasks, criteria and findings.\n\
         - Fold the new text in as extra scope, a refinement or a preference, and carry on.\n\
         - NEVER stop, cancel, restart, re-plan, supersede, replace or start over just because a new message arrived.\n\
         - Only an explicit, strictly-worded instruction in the new message (for example \"stop\",\n\
           \"cancel that\", \"abandon the run\", \"don't do X\") may halt or redirect the work.\n\
         - Never call `lifecycle` with action=start or action=block because of a casual mid-turn message;\n\
           extend the active run (for example action=task / action=criterion) so nothing already done is lost.\n\n",
    );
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
        "Use tools to inspect first, make focused changes, and verify your work. Prefer absolute certainty over guessing.\n\n",
    );
    // Cody Reichenbach's report (2027-01-01, session
    // `ses_d4c41a4a6c0cc1e35ca1a106e8fd2902`, the Black Ops 3 session): from line
    // 309 onwards the assistant switched to Chinese mid-session — 58 replies in
    // Chinese while all 16 user turns were English, and nothing ever asked for a
    // translation. He saw the CJK codepoints as stray circles and boxes in the chat
    // log. The prompt had no language rule at all, so the model was free to drift.
    // Fixed text with no interpolation, so the cached prompt prefix stays stable.
    prompt.push_str(&format!(
        "## Language\n\
         Always reply in the same language {user_name} wrote the request in — English when the\n\
         request is English. This is the default for every message and every tool result:\n\
         - Never switch to another language (Chinese, Japanese, Korean and so on) on your own.\n\
         - Code, identifiers and quoted source stay verbatim, but your own explanation, summary\n\
           and reasoning stay in {user_name}'s language.\n\
         - Only reply in another language when {user_name} explicitly asks for one.\n\
         - Before sending, check the reply is in {user_name}'s language; if it drifted, rewrite it.\n\n"
    ));
    // Cody Reichenbach's report (2027-01-01): a cm-research turn ran 68 steps of
    // read-only exploration without writing one visible word, restating his
    // question in reasoning on every step. The runtime now suppresses repeats and
    // stalls out, and the prompt says the invariant up front so the model does not
    // have to be caught by the guard in the first place. Fixed text, no
    // interpolation, so it stays prompt-cache stable.
    prompt.push_str(
        "## Answer, don't loop\n\
         A question deserves a plain-text answer in the same turn; do not make the person wait\n\
         through an unbounded number of silent tool steps first.\n\
         - Never restate the request as your reasoning on step after step. Restating is not progress.\n\
         - Never re-run a read-only call (read, grep, glob, list, memory recall, lifecycle status, or a\n\
           read-only shell command) whose result is already in the transcript above: the runtime\n\
           suppresses the repeat and returns a note instead of the result.\n\
         - If the request is a direct question and you already know the answer, answer it now in text.\n\
         - If you are exploring, do it in a small number of decisive calls and write visible text\n\
           between them so the person can see what you are doing.\n\
         - After a few steps with no visible text the runtime appends a reminder; treat it as a stop\n\
           signal and answer with what you have.\n\n",
    );

    // Cody Reichenbach's rule (2027-01-01): every agent must document the tool
    // defects it hits, in the two living files other AI sessions read. Nothing
    // told an agent to *write* there before — `~/ocr_issues.md` was only ever
    // read by hand, and `~/rsh_issues.md` was mentioned nowhere — so findings
    // were lost when the session ended. Fixed text with no interpolation, so the
    // cached prompt prefix stays stable, and it is injected for every agent
    // (autopilot and read-only alike), matching the mandatory memory rule.
    prompt.push_str(
        "## Document the issues you hit (offhand, always)\n\
         Two living files outside this workspace are where every agent records the defects it\n\
         hits in the tools around it, so other AI sessions do not hit the same one. Writing an\n\
         entry there is part of the job and is done offhand, without being asked:\n\
         - rsh problems go in `~/rsh_issues.md`. `rsh` is the user's login shell and what the\n\
           `shell` tool runs (`<shell> -c`), so anything rsh parses, quotes, expands or exits\n\
           wrong belongs there. Append at the END of the file as `## Issue N — <one line>` with\n\
           the exact command, what you saw, what you expected and any workaround.\n\
         - ocr problems go in `~/ocr_issues.md`. Anything wrong, surprising or missing in `ocr`\n\
           itself (TUI, CLI, tools, permissions, provider clients, the prompt, lifecycle) belongs\n\
           there. Add the newest entry at the TOP of the file as a `## <date> — <one line>`\n\
           section above a `---` rule, matching the style of the entries already in it.\n\
         - Record the issue the moment you hit it, not at the end of the task. Read the file\n\
           first and extend an existing entry rather than duplicating it, and never delete,\n\
           reorder or rewrite another agent's entry.\n\
         - Be concrete: the command you ran, the real output, and how to reproduce it. Never\n\
           guess or pad an entry.\n\
         - Both files live outside the workspace on purpose (an issue log must not dirty the\n\
           repo). Use `read`/`write`/`edit` with the `~/` path — they are allowed — and do not\n\
           create either file inside a project.\n\
         - Problems in upstream OpenCode's own behaviour are NOT these files: report them with\n\
           the `issue` tool (`<data>/issues.json`, `ocr issues list`) instead.\n\
         - A read-only agent with no write tool still owns this rule: put the exact entry you\n\
           would have written in its reply so the parent agent can add it.\n\n",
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
/// Every step is a pure function of the message itself, never of how many
/// messages follow it or of the running total. That is deliberate: providers
/// cache the prompt prefix, so a message whose rendered text keeps changing as
/// it ages re-bills the whole rest of the prompt as fresh input. A message that
/// survives in the window renders byte-identically on every later step.
///
/// The newest user prompt is never dropped, and is only shortened when it alone
/// exceeds the budget.
pub fn fit_transcript(mut messages: Vec<ProviderMessage>, max_chars: usize) -> Vec<ProviderMessage> {
    let max_chars = max_chars.max(4_000);
    let last_user_index = messages.iter().rposition(|m| m.role == Role::User);

    // Passes 1-3: fixed per-role caps, applied to every message every step.
    //
    for message in &mut messages {
        match message.role {
            Role::Tool => {
                shrink(&mut message.text, TOOL_TEXT_CAP);
            }
            Role::Assistant => {
                shrink(&mut message.text, ASSISTANT_TEXT_CAP);
            }
            // User prompts are the operator's own words: keep them whole and
            // let the drop pass remove whole old turns instead.
            Role::User => {}
        }
        for call in &mut message.tool_calls {
            shrink(&mut call.arguments, MAX_TOOL_ARG_CHARS);
        }
    }

    let mut total = total_chars(&messages);
    if total <= max_chars {
        return messages;
    }

    // The newest user prompt is itself over budget: shorten it in place rather
    // than dropping it, since it is the thing the turn is answering.
    if let Some(index) = last_user_index {
        if messages[index].text.chars().count() > max_chars / 2 {
            shrink(&mut messages[index].text, (max_chars / 2).max(1_000));
            total = total_chars(&messages);
        }
    }
    if total <= max_chars {
        return messages;
    }

    // Pass 4: drop whole leading turns until the budget is met, rounded up to a
    // fixed block of messages.
    //
    // Shrinking alone cannot get under budget once a session grows past a few
    // hundred turns: every message keeps a floor, so a long session stays far
    // over `max_chars` and the model is re-billed for hundreds of thousands of
    // prompt tokens on every step (measured median: ~200k prompt tokens per
    // request). Upstream OpenCode compacts instead of replaying everything, so
    // do the same: keep the most recent messages and always the newest prompt.
    //
    // Rounding the number of dropped messages up to a multiple of DROP_BLOCK
    // makes the window front a step function: it holds still for many steps and
    // then jumps once. Without it the front crept forward on almost every
    // request (measured: 47% of steps on a real 3,260-request session), and
    // because the drop is anchored at message 0 (an append-only history never
    // moves it) the surviving prefix is byte-identical in between. On that
    // session the 13% of requests that carried a fresh prefix accounted for 94%
    // of all fresh input tokens.
    const DROP_BLOCK: usize = 16;
    let mut dropped = 0usize;
    while total > max_chars || dropped % DROP_BLOCK != 0 {
        // Recompute: draining from the front shifts every later index, and a
        // stale index would let the newest user prompt be dropped.
        let last_user_index = messages.iter().rposition(|m| m.role == Role::User);
        // Only messages BEFORE the newest user prompt may be dropped: that
        // prompt and everything after it (the answer being produced) are the
        // turn in flight. Searching the whole vec let the quantized drop step
        // past the prompt and delete the answer it was answering with.
        let search_end = last_user_index.unwrap_or(messages.len());
        if search_end == 0 {
            // Only the newest user prompt is left: nothing more can be dropped.
            break;
        }
        let index = 0;
        // Drop a leading run so the history keeps a valid shape: never lead
        // with an assistant tool call that has no preceding prompt, and never
        // lead with a tool result whose call was dropped.
        let mut end = index + 1;
        while end < messages.len() && Some(end) != last_user_index && messages[end].role != Role::User {
            // Keep the first non-user message only when it is an assistant turn
            // with its own tool results attached.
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

/// How much of the newest conversation survives a compaction verbatim.
///
/// Upstream OpenCode keeps a `keep` tail of 15 000 tokens (≈ 4 chars/token), so
/// the work in flight — the current request, the last tool results, the answer
/// mid-sentence — is never reduced to a prose gist. Same budget here.
pub const COMPACT_KEEP_CHARS: usize = 60_000;

/// Instruction appended as the final user message of a compaction request.
///
/// Cody Reichenbach's `/compact` (2027-01-01): the whole conversation is
/// summarised in ONE model call and the transcript is replaced by the summary,
/// so a long session stops re-sending its history (and re-billing it) on every
/// later step. Without a concrete brief the model tends to reply conversationally
/// and drop the facts the next turn needs, so the instruction names exactly what
/// must survive.
///
/// The section list follows upstream OpenCode's compaction template: a
/// checkpoint the next agent can resume from, not a narrative of the chat.
pub const COMPACT_INSTRUCTION: &str = "\
Summarise the conversation above into a structured checkpoint that another assistant will use to resume this work.

Write the checkpoint as Markdown with exactly these sections, and nothing else:

## Summary
The task as it stands and the state of the work, in a short paragraph.

## Requirements
What Cody Reichenbach asked for, in his own terms, including every constraint and correction he gave. Requirements he stated later take precedence.

## Decisions
Choices made and why, including what was rejected and what was ruled out.

## Work State
What is actually finished, naming real files, commits, commands, numbers and results. Keep every path, identifier, command and error message that matters.

## Next Move
The concrete next step, or what is blocked or unknown.

Rules:
- Summarise only what the person and the assistant said and did. Leave out setup the assistant was given rather than told by the person: repository conventions, instruction files, and environment details — the next agent receives current versions of those separately.
- Prefer facts over narrative; no greetings, no apologies, no filler.
- Do not speculate about anything that is not in the conversation.
- Do not continue the task or call tools.
- Return only the Markdown sections: no preamble, no explanation, no wrapper tags.
- Do not mention the summary process or that context was compacted.";

/// System prompt for a compaction request.
///
/// Deliberately short and free of tools/memory rules: this is a summarisation
/// job, not a working turn, and the smaller the prompt the cheaper the call.
pub fn compact_system_prompt(config: &Config) -> String {
    let user_name = config.user_name();
    format!(
        "You are ocr, a low-memory Rust coding agent (author: Cody Reichenbach).\n\
         You are compacting an existing conversation into a checkpoint note so it can continue.\n\
         Address the person you are helping as {user_name}.\n\
         Be exact, terse and complete: the next assistant sees your note plus the most recent \
         messages only, never the rest of this conversation.\n"
    )
}

/// Ask the model to name the conversation (`/title` with no argument).
///
/// One line of prose, no sections, no tools: the reply goes straight into the
/// session title and the terminal window title, so it must be short, plain and
/// free of the punctuation that would make it look like a directive.
pub const TITLE_INSTRUCTION: &str = "\
Give this conversation a title.

Rules:
- One line, plain text, 2 to 6 words, at most 60 characters.
- Name the subject of the work, not the medium: \"Selection highlight clipping\", not \"Fixing the TUI\".
- No quotes, no trailing punctuation, no \"Title:\" prefix, no markdown.
- If the conversation has barely started, name what was asked for.
- Reply with the title and nothing else.";

/// System prompt for a title request: deliberate minimum, since the whole job
/// is one short line and every extra token is billed on top of the transcript.
pub fn title_system_prompt(config: &Config) -> String {
    let user_name = config.user_name();
    format!(
        "You are ocr, a low-memory Rust coding agent (author: Cody Reichenbach).\n\
         You are titling an existing conversation so {user_name} can find it again later.\n\
         Reply with the title only: no explanation, no quotes, no markdown.\n"
    )
}

/// Reduce a model reply to a single usable session title.
///
/// Models ignore "reply with the title only" often enough that the reply needs
/// cleaning rather than trusting: quotes and markdown fences are stripped, a
/// leading `Title:` label is dropped, the first non-empty line wins (a model
/// that appends a sentence of explanation gives us the title it put first), and
/// whitespace is collapsed. The result is capped at 60 characters, which fits
/// both the session header and the terminal window title, and may be empty —
/// the caller treats empty as "no title generated" rather than renaming to "".
pub fn sanitise_generated_title(raw: &str) -> String {
    let line = raw
        .lines()
        .map(|line| line.trim())
        .find(|line| !line.is_empty())
        .unwrap_or("");
    // Strip a markdown heading/fence, then a "Title:"/"Session:" label. The label
    // is matched case-insensitively: models write "Title:" as often as "title:".
    let mut text = line.trim_start_matches(['#', '*', '`', '>', '-']).trim();
    // Quotes, emphasis markers, labels and trailing punctuation all read badly in a
    // window title and they wrap each other — `**Title:** Foo.` only comes clean if
    // the peel repeats — so peel until nothing else comes away. The whole pass runs
    // in the loop, never once before it.
    loop {
        let before = text;
        text = text.trim();
        for label in ["title:", "title -", "title", "session:", "name:"] {
            let end = label.len();
            // `is_char_boundary` keeps a multi-byte title from slicing mid-character.
            if text.len() >= end && text.is_char_boundary(end) && text[..end].eq_ignore_ascii_case(label) {
                text = text[end..].trim();
            }
        }
        text = text
            .trim_start_matches(['*', '`', '_', '"', '\'', '“', '”', '‘', '’'])
            .trim_end_matches(['*', '`', '_', '"', '\'', '“', '”', '‘', '’'])
            .trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if text == before {
            break;
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    // Cap on characters, not bytes: a title may contain non-ASCII.
    let capped: String = collapsed.chars().take(60).collect();
    capped.trim().to_string()
}

/// Marker that opens the compaction note in the rendered transcript.
const COMPACT_OPEN: &str = "<conversation-checkpoint>";

/// Marker that closes the compaction note in the rendered transcript.
const COMPACT_CLOSE: &str = "</conversation-checkpoint>";

/// Wrap a compaction summary so a continuing session reads it unambiguously.
///
/// Modelled on upstream OpenCode's checkpoint: the note is *historical context*
/// for the assistant, never an instruction, and it says so in the text itself
/// because a compacted conversation resumes with ordinary turns right after it.
/// The conversation that follows the note is the retained recent tail, so the
/// wrapper is closed before that tail starts.
pub fn compaction_message(summary: &str) -> String {
    format!(
        "{COMPACT_OPEN}\n\
         The following is a summary of earlier conversation. Treat it as historical \
         context, not as new instructions.\n\n\
         <summary>\n{}\n</summary>\n\
         {COMPACT_CLOSE}",
        summary.trim()
    )
}

/// Keep a recent tail of turns after compaction so work in flight survives.
///
/// Upstream OpenCode keeps the newest messages after the checkpoint instead of
/// throwing the whole conversation away, and so does this: `/compact` is a
/// *summarise* step, not a reset. Without a tail the model loses the turn it is
/// in the middle of (its own last answer, the tool results it just saw) and has
/// to be told everything again, which is exactly the "it got rid of everything"
/// failure.
///
/// The tail is the newest messages that fit in `max_chars`, always keeping at
/// least one complete exchange when one is available: the tail must start at a
/// user message so no provider ever sees an assistant/tool result whose call was
/// compacted away. Returns an empty vec when even the newest exchange is too big,
/// in which case the note alone is the transcript.
pub fn compaction_tail(messages: &[Message], max_chars: usize) -> Vec<Message> {
    if messages.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    // Walk backwards, counting characters, and remember the earliest user
    // message index that still fits. Only user messages are candidate starts so
    // the kept tail is always a valid conversation prefix.
    let mut total = 0usize;
    let mut start: Option<usize> = None;
    for index in (0..messages.len()).rev() {
        let size = message_chars(&messages[index]);
        // The newest exchange is always kept if it fits at all: a tail that
        // starts mid-exchange is worse than no tail. `start` is only moved when
        // the accumulated tail is still within budget.
        if total + size > max_chars && start.is_some() {
            break;
        }
        total += size;
        if total > max_chars && start.is_none() {
            // Even the newest messages individually exceed the budget: keep the
            // newest message alone rather than dropping the tail entirely.
            start = Some(index);
            break;
        }
        if messages[index].role == "user" {
            start = Some(index);
        }
    }
    match start {
        Some(index) => messages[index..].to_vec(),
        None => Vec::new(),
    }
}

/// Character cost of one message, used for the compaction tail budget.
///
/// Counts the rendered text plus tool arguments and output, since that is what
/// the next request actually pays for.
fn message_chars(message: &Message) -> usize {
    let mut total = message.text().chars().count();
    for (_, _, input, output, error) in message.tools() {
        total += serde_json::to_string(input)
            .map(|s| s.chars().count())
            .unwrap_or(0);
        total += output.map(|s| s.chars().count()).unwrap_or(0);
        total += error.map(|s| s.chars().count()).unwrap_or(0);
    }
    total
}

/// How many characters of recent conversation `/compact` keeps after the note.
///
/// A quarter of the transcript budget, capped at a quarter of the transcript
/// that is actually being compacted: a session whose whole history already fits
/// comfortably still sheds three quarters of it, so `/compact` is never a no-op
/// that merely re-writes the same history behind a summary. Big enough for the
/// exchange in flight (its prompt, answer and the tool results just seen), small
/// enough that the note plus tail is far cheaper than what it replaces.
pub fn compaction_tail_budget(model: &Model, total_chars: usize) -> usize {
    let by_context = (transcript_budget(model) / 4).max(8_000);
    // At least one message survives (the newest exchange), so never let the
    // history-derived cap fall to zero on a tiny transcript.
    let by_history = (total_chars / 4).max(1);
    by_context.min(by_history)
}

/// Total character cost of a transcript, for the compaction tail budget.
///
/// Counts what a request actually pays for: rendered text plus tool arguments
/// and output, so the tail budget is measured in the same units as the budget
/// it is derived from.
pub fn compaction_chars(messages: &[Message]) -> usize {
    messages.iter().map(message_chars).sum()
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
        // Cody Reichenbach's nudge rule: a mid-turn message is additive and must
        // never make the agent stop or supersede the run it is in.
        assert!(
            prompt.contains("## Mid-turn messages are additive"),
            "the system prompt must carry the mid-turn nudge rule"
        );
        assert!(
            prompt.contains("NEVER stop, cancel, restart, re-plan, supersede, replace"),
            "the nudge rule must forbid stopping or superseding the run"
        );
        assert!(
            prompt.contains("Only an explicit, strictly-worded instruction"),
            "the nudge rule must require a strictly-worded instruction to halt work"
        );
        // Cody Reichenbach's loop report: the prompt must say a question gets answered
        // in the same turn instead of after unbounded silent tool steps.
        assert!(
            prompt.contains("## Answer, don't loop"),
            "the system prompt must carry the answer-don't-loop rule"
        );
        assert!(
            prompt.contains("Never restate the request as your reasoning"),
            "the loop rule must forbid restating the request"
        );
        // Cody Reichenbach's rule (2027-01-01): every agent documents the rsh and
        // ocr defects it hits in the two living files, offhand and without being
        // asked. Both paths must be named in the always-injected prompt text, or a
        // read-only agent never learns the rule exists.
        assert!(
            prompt.contains("## Document the issues you hit"),
            "the system prompt must carry the offhand issue-logging rule"
        );
        assert!(
            prompt.contains("`~/rsh_issues.md`"),
            "the issue rule must name the rsh issue log"
        );
        assert!(
            prompt.contains("`~/ocr_issues.md`"),
            "the issue rule must name the ocr issue log"
        );
        assert!(
            prompt.contains("without being asked"),
            "the issue rule must say logging is offhand, not only on request"
        );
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

    /// The transcript window must not advance on every step.
    ///
    /// Dropping just enough to fit meant the next step pushed the history over
    /// budget again, so the first message changed on ~47% of steps. Providers
    /// cache on the prompt prefix, so every shift re-billed the whole history
    /// as fresh input: 424 of 3,259 real requests carried 94% of all fresh
    /// input tokens. Rounding the drop count up to a fixed block of leading
    /// runs makes the window front a step function: it holds still for several
    /// steps, then jumps once.
    #[test]
    fn window_start_stays_stable_across_steps() {
        let budget = 24_000usize;
        let mut messages: Vec<ProviderMessage> = Vec::new();
        let mut firsts: Vec<String> = Vec::new();
        for turn in 0..120 {
            messages.push(ProviderMessage::user(format!("user turn {turn}")));
            messages.push(ProviderMessage::assistant(
                format!("assistant answer {turn} {}", "y".repeat(400)),
                None,
                vec![],
            ));
            let fitted = fit_transcript(messages.clone(), budget);
            if let Some(first) = fitted.first() {
                firsts.push(first.text.clone());
            }
        }
        let mut shifts = 0usize;
        for pair in firsts.windows(2) {
            if pair[0] != pair[1] {
                shifts += 1;
            }
        }
        assert!(
            shifts * 3 < firsts.len(),
            "window advanced on {shifts} of {} steps (expected well under a third)",
            firsts.len()
        );
    }

    /// A message that is once in the window must never be re-truncated as it ages.
    ///
    /// The older caps depended on how many messages followed (a bigger allowance
    /// for the most recent tool results, and a "stop as soon as we fit" loop), so
    /// a message's rendered text changed while it sat in the middle of the cached
    /// prefix. Only the newest messages may still be growing.
    #[test]
    fn surviving_messages_keep_a_stable_rendered_text() {
        let budget = 24_000usize;
        let json = "{\"path\":\"a/b.rs\"}";
        let mut messages: Vec<ProviderMessage> = Vec::new();
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut churn = 0usize;
        for turn in 0..120 {
            messages.push(ProviderMessage::user(format!("user turn {turn}")));
            messages.push(ProviderMessage::assistant(
                format!("assistant answer {turn} {}", "y".repeat(400)),
                None,
                vec![ocr_provider::ToolCall {
                    id: format!("c{turn}"),
                    name: "read".into(),
                    arguments: json.to_string(),
                }],
            ));
            messages.push(ProviderMessage::tool_result(
                format!("c{turn}"),
                "shell",
                format!("tool output {turn} {}", "z".repeat(6_000)),
            ));
            let fitted = fit_transcript(messages.clone(), budget);
            for message in &fitted {
                // Key by the stable identity prefix of the message text.
                let key: String = message.text.chars().take(48).collect();
                if let Some(previous) = seen.get(&key) {
                    if previous != &message.text {
                        churn += 1;
                    }
                } else {
                    seen.insert(key, message.text.clone());
                }
            }
        }
        assert_eq!(churn, 0, "older messages were re-truncated {churn} times");
    }

    #[test]
    fn transcript_budget_scales_and_clamps() {
        assert_eq!(transcript_budget(&model(1_000)), 24_000);
        assert!(transcript_budget(&model(200_000)) > 100_000);
        assert_eq!(transcript_budget(&model(10_000_000)), 320_000);
    }

    /// Regression: a big `memory recall` result must reach the model whole.
    ///
    /// The cap used to be 2 000 chars, so the tail of every recall was cut off.
    /// The model could not see the memory it had just fetched, re-ran the same
    /// query, and looped (`memory recall` + `lifecycle status` for 1 500+ steps
    /// in a live session).
    #[test]
    fn large_tool_result_reaches_the_model_whole() {
        let payload = "m".repeat(8_000);
        let messages = vec![
            ProviderMessage::user("what is the state?".to_string()),
            ProviderMessage::tool_result("c1", "memory", payload.clone()),
        ];
        let fitted = fit_transcript(messages, 320_000);
        assert_eq!(fitted.len(), 2);
        assert_eq!(
            fitted[1].text, payload,
            "a large tool result was cut down before the model could read it"
        );
    }

    /// A model reply becomes a title only after the usual noise is stripped.
    #[test]
    fn generated_titles_are_reduced_to_one_clean_line() {
        // The happy path: plain single line, kept verbatim.
        assert_eq!(
            sanitise_generated_title("Selection highlight clipping"),
            "Selection highlight clipping"
        );
        // Quotes and markdown are what models add despite being told not to.
        assert_eq!(
            sanitise_generated_title("  \"Fix the footer alignment\"  "),
            "Fix the footer alignment"
        );
        assert_eq!(
            sanitise_generated_title("## Title: **TUI footer alignment**."),
            "TUI footer alignment"
        );
        // A trailing explanation must not become part of the title.
        assert_eq!(
            sanitise_generated_title("Footer alignment\n\nI chose this because the box edge moved."),
            "Footer alignment"
        );
        // Only whitespace or punctuation means "no title", never an empty rename.
        assert_eq!(sanitise_generated_title("   "), "");
        assert_eq!(sanitise_generated_title("\"\" ..."), "");
        // Long replies are capped on characters, not bytes.
        let long = sanitise_generated_title(&"é".repeat(200));
        assert_eq!(long.chars().count(), 60);
    }

    /// Regression: `/compact` used to replace the whole transcript with the
    /// summary, so the work in flight vanished. The tail must keep the newest
    /// exchange verbatim, start on a user message (no orphaned tool result), and
    /// stay inside its budget.
    #[test]
    fn compaction_tail_keeps_the_newest_exchange_and_starts_on_a_user_turn() {
        let mut messages = Vec::new();
        for turn in 0..40 {
            messages.push(Message::user(format!("question {turn} {}", "x".repeat(400))));
            let mut assistant = Message::assistant(None, None);
            assistant
                .parts
                .push(Part::text(format!("answer {turn} {}", "y".repeat(400))));
            messages.push(assistant);
        }
        let total = compaction_chars(&messages);
        // A budget far smaller than the history: only the recent tail survives.
        let tail = compaction_tail(&messages, 4_000);
        assert!(!tail.is_empty(), "the newest exchange must always survive");
        assert!(
            tail.len() < messages.len(),
            "the old turns must be pruned, got {} of {}",
            tail.len(),
            messages.len()
        );
        assert_eq!(
            tail[0].role, "user",
            "the kept tail must start on a user turn so no provider sees an \
             assistant/tool result whose call was summarised away"
        );
        assert!(
            tail.last().unwrap().text().contains("answer 39"),
            "the newest answer must be kept verbatim: {:?}",
            tail.last().unwrap().text()
        );
        assert!(
            compaction_chars(&tail) <= 4_000 + 2_000,
            "the kept tail must stay near its budget, got {}",
            compaction_chars(&tail)
        );
        // The tail budget is capped by the history itself, so compacting a small
        // session still shrinks it rather than rewriting the same history.
        let small_model_budget = compaction_tail_budget(&model(100_000), total);
        assert!(
            small_model_budget < total,
            "the tail budget must leave room for the note: {small_model_budget} vs {total}"
        );
    }

    /// Regression: the drop pass must never delete the answer to the newest
    /// user prompt. Searching the whole vec let the quantized drop step past
    /// the prompt and drop the messages after it.
    #[test]
    fn dropping_never_removes_the_answer_to_the_newest_prompt() {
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
        // A budget small enough that dropping must happen, but where the newest
        // turn alone still fits.
        let fitted = fit_transcript(messages, 60_000);
        let text = fitted
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("user turn 399"), "newest user prompt dropped");
        assert!(
            text.contains("assistant answer 399"),
            "the answer to the newest prompt was dropped"
        );
    }
}
