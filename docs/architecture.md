# Architecture

`ocr` is a single native Rust process. There is no Bun/Node runtime, no embedded
JavaScript engine, no background server and no per-session child process. A turn
is executed by a `current_thread` Tokio runtime with one async task for the agent
while the TUI event loop keeps drawing.

## Data flow

```text
terminal / CLI
   │  run "..." | tui | auth | models | sessions | stats | agents
   ▼
ocr-cli  ──►  ocr-tui (ratatui + crossterm)
   │                 │ events / approval oneshots
   ▼                 ▼
ocr-agent  AgentRuntime::run_turn
   ├── ocr-config      layered config, permissions, agents, AGENTS.md, user_name
   ├── ocr-auth        Console device OAuth, refresh, API keys, 0600 auth.json
   ├── ocr-provider    Go catalog + 4 streaming protocols (SSE)
   ├── ocr-memory      per-project SQLite + bounded digest (injected every call)
   ├── ocr-lifecycle   .ocr/lifecycle state machine + lifecycle tool
   ├── ocr-session     <id>.json metadata + append-only <id>.jsonl transcript
   └── ocr-tools       memory, lifecycle, read, write, edit, bash, glob, grep,
                       list, todowrite, webfetch with allow/ask/deny
```

## Turn lifecycle

1. Resolve the agent (default `autopilot`), model (explicit → session → agent →
   config default `opencode-go/deepseek-v4.1-flash`) and append the user message.
2. Before every model step, rebuild the memory digest (pinned + recent memories +
   live lifecycle state) and the system prompt (user name rule, mandatory memory
   rules, agent prompt, project instructions, digest).
3. Convert the persisted transcript to the provider-neutral message format and
   bound its size (`fit_transcript`): old tool outputs shrink first, then older
   assistant/user text; the newest user prompt is preserved unless it alone
   exceeds the budget.
4. Call `ProviderClient::stream`. All protocols normalize to `StreamEvent`:
   `TextDelta`, `ReasoningDelta`, `ToolCallDelta`, `Finish`, `Usage`.
5. Accumulate text, reasoning and tool-call fragments. If no tools were requested,
   persist the final assistant message and finish. Otherwise resolve permissions
   and execute tools (including `memory` and `lifecycle`), persist the assistant
   tool-call message, and loop so the model sees the results.
6. Persistence happens after each step, so a cancelled or failed turn keeps every
   completed step.

## Provider protocol mapping

OpenCode Go models are discovered from `GET {go_base}/v1/models` and routed by
`recommended_api`:

| Go `recommended_api` | `ocr` protocol | Base URL under the Go root | Streaming input |
| --- | --- | --- | --- |
| `chat-completions` | OpenAI Chat Completions | `/openai/v1` | `choices[].delta` |
| `responses` | OpenAI Responses | `/openai/v1` | `response.*` events |
| `messages` | Anthropic Messages | `/anthropic/v1` | `content_block_delta` |
| `generate-content` (or `interactions` with generate-content) | Gemini generateContent | `/google/v1beta` | `:streamGenerateContent?alt=sse` |

Every inference request carries stable per-conversation headers
`x-opencode-session`, `x-opencode-session-id`, `x-session-affinity` and
`X-Session-Id`, plus `Authorization: Bearer` for Go. The Go root is configurable
with `OCR_GO_BASE_URL` or `provider.opencode-go.options.baseURL`. Catalog results
are cached in `<cache>/go-models.json` for one hour; if offline the stale cache or
an embedded fallback keeps the CLI usable.

Direct providers (`openai`, `anthropic`, `google`, `openrouter` and custom
OpenAI-compatible entries) reuse the same protocol clients and send keys from
the environment, config, or `auth.json`.

## Streaming parser

`ocr-provider::sse::SseDecoder` works on raw byte chunks, splits on newlines
before decoding UTF-8, joins multi-line `data:` fields and handles comments and
`\r\n`. Each protocol has a small state machine producing `StreamEvent`s; the
agent is protocol-agnostic. Retries (3 attempts) apply only before a stream starts
and only for transport errors, 408, 425, 429 and 5xx responses, honouring
`Retry-After` with a capped backoff.

## Memory and CPU budget choices

- Release profile: `opt-level = "s"`, thin LTO, one codegen unit, panic abort,
  stripped symbols.
- Single-threaded Tokio runtime; no blocking pool or background daemon.
- Per-project SQLite (`ocr-memory`) instead of a shared giant session database.
  WAL mode and a single connection; short synchronous queries.
- Session metadata is separate from transcripts so listing never parses message
  logs. Transcripts are JSONL, appended once per message.
- TUI builds wrapped `Line`s only for the visible conversation and caches memory
  and session summaries in the sidebar rather than blocking rendering.
- Tool output is capped (30k chars, 100 glob matches, 500 list entries, 2 MiB
  webfetch body) and older tool results shrink before each model call.

## Authentication

`ocr auth login opencode` runs the exact OpenCode Console device flow:

1. `POST {server}/auth/device/code` with `{client_id: "opencode-cli",
   supports_org_scope: true}`.
2. Print `verification_uri_complete` and `user_code`, open the browser unless
   `--no-browser`.
3. Poll `POST {server}/auth/device/token` with the device-code grant until an
   access token arrives, honouring `authorization_pending`, `slow_down`, 408/429/5xx
   retry and expiry.
4. `GET /api/user` and `GET /api/orgs` select the org (token `org_id`, otherwise
   first sorted by name) and store an OAuth credential atomically with mode 0600.

Access tokens refresh 90 seconds before expiry through the refresh-token grant;
rotated refresh tokens are saved immediately. `ocr auth logout` revokes the
refresh token at `/auth/oauth/revoke` and always removes the local credential.
API-key logins use the same store and `Authorization: Bearer` path. Secrets are
never printed by listing/status commands.

## Lifecycle

`ocr-lifecycle` stores runs under `<workspace>/.ocr/lifecycle/` (`current` plus
`runs/<id>/state.json`, written atomically). Phases:

`Plan → Build → Verify → Review → Release → Operate → Done`, with `Debug` entered
from Verify/Review/Release by a reasoned backward move and returning to Build once
a root cause is recorded.

Gates are computed from state: Plan needs brief, summary, criteria and tasks;
Build needs every task done/skipped; Verify needs the latest evidence per check
name to pass; Debug needs a root cause; Review needs a passing `review` evidence
and zero open blocker/major findings; Release needs all criteria met, all tasks
closed and passing `release` evidence; Operate needs no open blocker/major finding.
Backward moves always require a reason. The `lifecycle` tool exposes every action
to the model and the TUI `/memory` sidebar digest shows live lifecycle state.

## TUI

`ocr-tui` uses ratatui 0.29 with crossterm and follows OpenCode's dark palette
(near-black canvas `#0f0f0f`, raised `#1e1e1e` surfaces, blue accent `#60a5fa`,
teal additions `#4fd6be`, red removals `#c53b53`). Layout: one-line `OC` badge and
session title bar, centered conversation column (max ~116 cols, hidden optional
sidebar via Ctrl+B), raised composer with blue left accent bar and agent/model meta
row, and one-line status/footer bar with the workspace path next to `Ready`.
Animations: 200 ms spinner tick drives the working spinner, thinking ellipses and
a blue title shimmer; a slim scrollbar thumb tracks the viewport. Edit diffs use an
LCS line diff rendered with a lightweight per-line syntax highlighter (comments,
strings, numbers, keywords), and read results highlight source after dim line
numbers. Opening `ocr` / `ocr tui` in a directory loads the latest session for that
working directory automatically (CLI `execute_tui`), so the full prior chat is
rendered immediately; `--new` creates a fresh session and `--session ID` picks one.

The UI loop selects over terminal key events, mouse-wheel events, a 200 ms spinner
tick and one UI channel. Each submitted turn spawns:

- the agent task (runs `AgentRuntime::run_turn`),
- a forwarding task that maps `AgentEvent`s onto the UI channel,
- `TuiApprover`, which sends an approval request to the UI and awaits a oneshot.

The modal blocks further input until `y/Enter` or `n/Esc`; `Ctrl+C` denies and
cancels. `Esc` cancels a running turn, aborts the worker, reloads persisted steps
from disk and reports cancellation. Only one turn runs at a time per process.

The chat log scrolls with `PgUp`/`PgDn`, `↑`/`↓` (Shift = 10 lines), the mouse
wheel (mouse capture is enabled in raw mode), and `Ctrl+Home`/`Ctrl+End` for
top/follow-bottom. The conversation block title shows `↑ N lines below` while
detached from the live end. Tool calls render as compact cards rather than raw
JSON: `edit` computes an LCS line diff with red removed and green added lines,
`write` shows a green `+` preview, `bash` shows the prompt, colored exit badge
and output, and other tools format their headers and outputs by tool type.
Verbose mode (default) shows full thinking, tool inputs and outputs; `/verbose
off` keeps short previews for a smaller visual footprint.

## Extension points

- Custom agents: markdown files in `.opencode/agent/`, `.opencode/agents/`,
  `.ocr/agent/`, `.ocr/agents/`, or the config directory. Frontmatter supports
  `description`, `mode`, `model`, `temperature`, `tools`, `auto_approve`.
- New providers/models: `provider.<id>` config with `baseURL`, `apiKey`, `models`.
- New tools: implement `ocr_tools::Tool` and register it in
  `ToolRegistry::builtin`; permissions and TUI approval work automatically.
