# Parity and roadmap

`ocr` v0.1.0 is a working core replica of the OpenCode coding agent, built in
Rust with a hard memory budget. This page states exactly what matches OpenCode
today and what does not.

## Feature matrix

| Area | OpenCode | ocr v0.1.0 | Notes |
| --- | --- | --- | --- |
| OpenCode Go subscription login | Console device OAuth + API key | **Yes** | Same `client_id=opencode-cli`, `supports_org_scope`, endpoints, org selection, refresh rotation, revoke, 0600 store. |
| Go inference | 4 wire protocols | **Yes** | Chat Completions, Responses, Messages, generateContent. Stable `x-opencode-session` headers. |
| Go model catalog | `/inference/go/v1/models` | **Yes** | Live fetch, 1-hour cache, fallback catalog; `ocr models`. |
| Go usage limits | `/v1/usage` | **Yes** | `ocr auth usage` and `provider.go_usage`; no separate TUI meter yet. |
| Direct providers | Many via models.dev/plugins | **Partial** | Built-in defaults for openai, anthropic, google, openrouter plus custom providers/models in config. No models.dev sync. |
| Streaming agent loop | Multi-step tools, reasoning, usage | **Yes** | Normalized events across all four protocols. |
| Built-in tools | read, write, edit, bash, glob, grep, list, todowrite, webfetch, task, patch, skill, lsp, websearch, question, ... | **Core 12** | `memory`, `lifecycle`, `issue`, read, write, edit, `shell`, glob, grep, list, todowrite, webfetch. The shell tool is named `shell` (upstream OpenCode's name; `bash` is accepted as an alias in configs and old transcripts) and runs `<shell> -c` where `<shell>` is `OCR_SHELL`, then config `shell`, then `$SHELL` (the user's login shell, e.g. `rsh`), then `sh`. `issue` reports problems found in upstream OpenCode into `<data>/issues.json` (available to every agent). No task/subagents, apply_patch, LSP, websearch, skill or question tools yet. |
| Permissions | allow/ask/deny with patterns | **Yes** | Plus autopilot auto-approve (explicit deny still wins) and TUI modal. |
| Sessions | SQLite database, parts, share | **Core** | Own compact JSON + JSONL store: list/show/rename/delete/export/resume. No sharing or branch/fork. |
| Memory | plugin (`opencode-memory`) | **Built in** | Per-project SQLite, 10 actions, lifecycle sync, digest injected into every prompt, mandatory for every agent. |
| Lifecycle / autopilot | plugin | **Built in** | `.ocr/lifecycle` state machine + `lifecycle` tool + 10 built-in agents. |
| Agents | build/plan/general/... | **10 built-in** | autopilot (default), plan, build, verify, debug, review, release, operate, general, explore; custom markdown agents supported. |
| TUI | OpenTUI, rich panes, dialogs | **OpenCode-styled TUI** | OpenCode dark theme/layout: OC badge bar + title shimmer, clean canvas, blue-accent raised user prompt cards, raised composer with agent/model meta, Ctrl+B sidebar, spinner/thinking animations, slim scrollbar, syntax-highlighted edit/write/read code, LCS diffs, formatted tool cards, mouse-wheel/↑↓/PgUp/PgDn/Ctrl+Home/End scrolling with `↑ N lines below`, path next to `Ready`, verbose default + `/verbose`, dialog stack with a fuzzy command palette (`Ctrl+P` / `/commands`), agent/model/session/theme pickers (`Ctrl+X` leader chords, `Shift+Tab` agent cycle), Up/Down prompt history, `/` completion, queued **and** steered prompts while a turn runs (`Enter` steers into the running turn without cancelling), 11 bundled OpenCode themes with live preview, configurable `keybinds` config, a hardened event loop that ignores `SIGHUP`/`SIGTERM`/`SIGINT`/`SIGQUIT`/`SIGPIPE` and only exits after a deliberate double `Ctrl+C` (panic/crash log at `<data>/logs/tui-crash.log`). Opening `ocr` in a directory auto-loads its latest session. Not yet ported: tree-sitter grammars, motion system, inline LaTeX/Mermaid, provider/favorite model dialog sections. |
| Headless CLI | `run`, `auth`, `models`, `session`, etc. | **Yes** | `run`, `tui`, `auth login/list/logout/status/usage`, `models`, `sessions ...`, `stats`, `agents`, `issues ...`. |
| Server / web / desktop | HTTP API, web, desktop | **No** | Out of scope for v0.1; single-process CLI/TUI only. |
| Plugins / MCP / LSP | TS plugins, MCP, LSP | **No** | Roadmap. Config `plugins`/`mcp` keys are ignored safely. |
| Java tooling | — | Rule only | Any future Java component must use Gradle + Groovy DSL (see `AGENTS.md`). |

## Intentional differences

- **No Bun/Node runtime and no server daemon.** Everything is one Rust binary, so
  memory is independent of how many sessions exist; sessions are files until
  loaded. This is the point of the project.
- **One SQLite database per project for memory**, not for transcripts. Sessions
  are compact JSON/JSONL files for zero extra runtime dependencies and fast
  metadata-only listing.
- **Config namespace.** `ocr` reads project `opencode.json[.jsonc]` / `ocr.json[.jsonc]`
  and its own config dir (`~/.config/ocr`), and also reads global `~/.config/opencode`
  as the lowest-priority layer. It never writes to OpenCode's own config or database.
- **Titles** are generated locally from the first prompt (no extra model call).
- **Context compaction.** `/compact` is one tool-free model call that writes a
  checkpoint summary of the older conversation and rewrites the transcript as
  that checkpoint plus the most recent turns kept verbatim — the same shape as
  upstream OpenCode (checkpoint `<conversation-checkpoint>`, "treat as
  historical context", retained `keep` tail). The previous transcript stays on
  disk as `<session>.jsonl.bak`. Steps also trim older tool output and text
  deterministically when the fitted window overflows.

## Roadmap

- v0.2: subagent `task` tool with scoped sessions, `apply_patch`, `/compact`
  summaries, OpenCode `share` export, richer TUI scrollback, more themes and
  provider/favorite sections in the model dialog.
- v0.2: MCP stdio server client and tool bridge.
- v0.3: LSP diagnostics, websearch provider, skills discovery, plugin ABI.
- v0.3: optional local HTTP API (`ocr serve`) compatible with core OpenCode
  session/message routes.
- Later: models.dev catalog sync and broader provider OAuth flows.

## Compatibility references

- Upstream OpenCode: <https://github.com/anomalyco/opencode> (MIT).
- OpenCode Go docs: <https://opencode.ai/docs/console/go>.
- This project is an independent Rust implementation; it is not affiliated with
  or endorsed by OpenCode/Anomaly. Author: **Cody Reichenbach**.
