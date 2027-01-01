# ocr — OpenCode, rebuilt in Rust for a fraction of the memory

**Author: Cody Reichenbach** · MIT License · pre-1.0 (see [CHANGELOG.md](CHANGELOG.md))

`ocr` is a standalone, modular Rust implementation of the OpenCode coding agent.
It talks to your **OpenCode Go subscription** through the real Console device-login
flow and Go inference endpoints, supports other provider APIs, and runs as one
small native process — no Bun, no Node, no browser runtime and no background
daemon. It is designed to stay usable on machines where TypeScript OpenCode's
hundreds of megabytes per session hurt.

```text
OpenCode (Bun/TS)  91.8 MiB just to print --version; an isolated interactive TUI sample reached 104.3 MiB before timing out
ocr (Rust)          8.2 MiB peak for the full interactive TUI (8.0 MiB idle, 0.006 s CPU while idling)
```

Measured on this machine on 2026-12-31; see [docs/benchmark.md](docs/benchmark.md)
for exact numbers, methodology and how to reproduce them with
`cargo xtask bench-memory --compare-opencode`.

> **Status:** a working core replica (Go subscription, streaming agent
> loop, tools, sessions, TUI, memory, lifecycle). It is not a line-for-line port
> of every OpenCode feature. The exact feature matrix and roadmap are in
> [docs/parity.md](docs/parity.md).

## Highlights

- **Your OpenCode Go subscription, not just an API key.** `ocr auth login opencode`
  performs the same device OAuth flow as OpenCode (`client_id=opencode-cli`,
  `supports_org_scope`, org selection, token refresh rotation, revocation) and
  stores credentials atomically with mode `0600`.
- **All four Go protocols stream natively:** OpenAI Chat Completions, OpenAI
  Responses, Anthropic Messages and Gemini `generateContent`, routed automatically
  from the live Go model catalog (`/inference/go/v1/models`). Every request sends
  the stable per-session `x-opencode-session` header.
- **Autopilot by default.** The built-in `autopilot` agent owns a goal end to end,
  auto-approves ask-level tools unless a rule denies them, and uses the built-in
  `lifecycle` tool. All lifecycle agents are included: `plan`, `build`, `verify`,
  `debug`, `review`, `release`, `operate`, plus `general` and `explore`.
- **Always-on, always-used memory.** Every agent — even read-only ones — always has
  the SQLite-backed `memory` tool and receives a bounded memory + lifecycle digest
  in every system prompt. The prompt requires recalling before acting and
  remembering durable facts, decisions and handoffs.
- **Verbose like OpenCode, on by default.** See every reasoning/thinking token the
  model streams, formatted tool cards with full tool output, and colored edit/write
  diffs in the TUI; headless runs print full `[thinking]`, tool JSON and complete
  results too. Scroll naturally with the mouse wheel, `↑`/`↓`, `PgUp`/`PgDn` or
  `Ctrl+Home`/`Ctrl+End` (the title shows how many lines below the live end you are).
  Use `/verbose off` in the TUI or `--no-thinking` / `--quiet` on `ocr run` when you
  want compact output. (Providers only expose thinking for models that stream
  reasoning; hidden chain-of-thought is never invented.)
- **Calls you by name.** `user_name` (default `Cody Reichenbach`, env
  `OCR_USER_NAME`) is injected into every agent prompt and must be used in replies
  and internal reasoning.
- **Low-memory engineering.** One `current_thread` Tokio runtime, no daemon, JSONL
  sessions loaded only when active, per-project SQLite memory, tool-output caps,
  transcript compaction, release LTO + `opt-level = "s"` + stripped symbols.
- **Rust-only tooling.** Build, check and benchmark automation is a Rust `xtask`
  crate. There are no Python, Node or shell helper scripts. `AGENTS.md` makes the
  rule explicit for every AI contributor: Rust (C where comfortable) for
  build/debug tooling, and Gradle + Groovy whenever Java is built.

## Install

### Prebuilt binary (Linux x86_64)

Download `ocr-linux-x86_64` from the
[latest release](https://github.com/CodyEdwin/oc-rust/releases/latest),
verify the checksum, and put it on your `PATH`:

```sh
version=$(curl -fsSL https://api.github.com/repos/CodyEdwin/oc-rust/releases/latest | grep -m1 '"tag_name"' | cut -d'"' -f4)
curl -L -o ocr "https://github.com/CodyEdwin/oc-rust/releases/download/$version/ocr-linux-x86_64"
curl -L -o ocr.sha256 "https://github.com/CodyEdwin/oc-rust/releases/download/$version/ocr-linux-x86_64.sha256"
sha256sum -c ocr.sha256
chmod +x ocr
sudo install -m 0755 ocr /usr/local/bin/ocr
ocr --version
```

### Build from source

Requires a stable Rust toolchain (tested with Rust 1.101). No Python or Node needed.

```sh
git clone https://github.com/CodyEdwin/oc-rust.git
cd oc-rust
cargo xtask build --release --jobs 2
./target/release/ocr --version
```

The binary is `target/release/ocr`; copy it anywhere on your `PATH`.

## Connect your OpenCode Go subscription

```sh
ocr auth login opencode
```

`ocr` prints a verification URL and code, opens your browser, and waits while you
approve the device in OpenCode Console. It then selects your organization, stores
the OAuth credential in `<data_dir>/auth.json` (mode `0600`), and refreshes rotated
tokens automatically before they expire.

Prefer an API key (personal or service account key from OpenCode Console)?

```sh
ocr auth login opencode --key          # prompts without echo on a terminal, or reads stdin
# or run with an environment key instead of storing one:
export OPENCODE_API_KEY=...
```

Other auth commands:

```sh
ocr auth list                          # integrations, type, account, org, expiry — never secrets
ocr auth status                        # details of the stored credential
ocr auth usage                         # OpenCode Go rolling/weekly/monthly limits
ocr auth logout                        # revoke refresh token + delete local credential
```

Other flags: `--server URL` (default `https://opencode.ai/console`) and
`--no-browser`. If you use a different Go-compatible gateway, point `ocr` at it
with `OCR_GO_BASE_URL` or `provider.opencode-go.options.baseURL`.

## Quick start

```sh
# Interactive TUI in the current project — just `ocr` or `ocr tui`.
# Opening it in a directory automatically loads that directory's latest session
# with the whole chat visible right away (like reopening OpenCode).
ocr

# Start fresh instead of resuming this directory's latest chat
ocr tui --new
ocr --new --agent plan

# Headless run: streams the answer to stdout, tool activity to stderr
ocr run "Explain this repository and list the crates"

# Resume the latest session for this directory (also the TUI default)
ocr run --continue "Now add a test for the parser"
ocr tui --continue
ocr tui --session ses_...          # pick a specific session

# Pick an agent or model explicitly
ocr tui --agent plan --model opencode-go/deepseek-v4.1-pro
ocr run --agent verify "Run the checks" --auto

# Inspect the Go catalog
ocr models --provider opencode-go
ocr models --json --refresh
```

### TUI keys and commands

| Key | Action |
| --- | --- |
| `Enter` | Send the prompt (or run a slash command) |
| `Esc` | Cancel a running turn; clear input when idle |
| `Enter` / `Shift+Enter` | Send / insert a newline (`Ctrl+J` also inserts a newline); multi-line prompts grow up to 8 rows |
| `←` / `→` / `Home` / `End` | Move the cursor inside the prompt; `Up`/`Down` move between lines of a multi-line prompt (otherwise scroll chat) |
| `PgUp` / `PgDn` | Scroll the conversation by one viewport |
| `↑` / `↓` | Scroll the conversation by 3 lines (`Shift` = 10) |
| Mouse wheel / scrollbar | Scroll anywhere with the wheel, or click the track / drag the scrollbar thumb on the right |
| Bash tool cards | Collapsed by default to a one-line bash row; click to expand/collapse the command, exit badge and full output |
| `↓ Jump to latest` | Click the blue pill above the composer while scrolled up to jump back to live output (`Ctrl+End` also works) |
| `Ctrl+Home` / `Ctrl+End` | Jump to the top / return to live follow at the bottom |
| `Ctrl+B` | Toggle the optional session/memory sidebar (hidden by default) |
| `Ctrl+W` | Delete the word before the cursor |
| `Ctrl+U` | Clear input |
| `Backspace` | Delete before cursor (also accepts `Ctrl+H`, `0x7f`, `0x08`; key repeat works) |
| `Ctrl+C` | Cancel a running turn, or quit when idle |
| `Ctrl+D` | Quit when input is empty |
| `y` / `Enter` / `n` / `Esc` | Allow / deny the permission modal |

The bottom status bar always shows the current workspace directory: next to `Ready`
when idle (`● Ready · /path/to/project · model`) and as
`Working in /path/to/project` while a turn runs. `$HOME` is abbreviated to `~`.

### OpenCode-inspired design

The TUI follows OpenCode's dark theme and layout from its source (`opencode` theme):

- **Top bar**: blue `OC` badge, session title, live token count and short session
  id. While a turn is running a blue **title shimmer sweeps across the title**;
  when scrolled back it also shows `↑ N lines below`.
- **Clean left-aligned canvas**: near-black background, chat fills the full client
  width from a 2-column left gutter (never centered/floating), no heavy chat box.
  User prompts sit in **raised charcoal cards with a blue left accent bar**, exactly
  like OpenCode's prompt blocks.
- **Composer**: raised charcoal prompt box with a blue left border, bright block
  cursor, `Ask anything…` placeholder, and an OpenCode-style meta row:
  `Autopilot  Deepseek V4.1 Flash  OpenCode`.
- **Syntax-highlighted code cards**: `✎ edit` diffs and `✎ write` previews use the
  OpenCode palette (teal additions `#4fd6be`, red removals `#c53b53`, blue
  keywords, orange numbers, teal strings, muted italic comments), and `▸ read`
  results keep dim line numbers with highlighted Rust/JS/Python/etc. source.
- **OpenCode animations + real-time streaming**: braille spinner, an animated wave of 10 blue/dim squares with esc interrupt at the bottom-left while working (no elapsed timer), animated thinking
  ellipsis, title shimmer while working, live token counter, and a slim scrollbar
  thumb that you can click/drag (plus wheel, ↑↓, PgUp/PgDn). Token bursts are
  coalesced into ≤60 fps frames while the static transcript is cached, so long
  auto-resumed chats stream smoothly in real time. While scrolled up, a blue
  **`↓ Jump to latest`** pill sits at the bottom-right of the chat area above the
  composer; click it (or `Ctrl+End`) to return to live output.
- **Sidebar** (hidden by default to match the clean canvas; `Ctrl+B` toggles):
  session summary, project memory and recent sessions on a raised charcoal panel.

Slash commands: `/help`, `/new`, `/agent [name]`, `/model [provider/model]`,
`/sessions`, `/title [text]`, `/usage`, `/verbose [on|off]`,
`/memory [status|recap|remember <text>|search <text>|sync]`, `/compact`, `/quit`.

The TUI conversation is verbose by default just like an OpenCode session: thinking
blocks stream live in full, tool calls render as formatted cards instead of raw
JSON, and tool results show every output line (bounded only by the tool's own
30k-character cap). Cards adapt to the tool: `✎ edit` shows a colored unified-style
diff (`-` red removed, `+` green added, dim context), `✎ write` previews new
content with green `+` lines, `▶ bash` shows `$ command`, a `✓ exit 0` / `✗ exit N`
badge and the complete output, while read/grep/glob/list/memory/lifecycle calls
get concise headers and formatted bodies. When you scroll up, the conversation
title shows `↑ N lines below` until you return to the bottom; `Ctrl+End` (or
scrolling down) re-enters live follow mode. `/verbose off` switches to a compact
view (600-char thinking preview, 3-line tool output previews, 6/14-line edit/write
previews) without changing what is sent to the model.

### Headless `run` flags

`--agent`, `--model`, `--session ID`, `--continue`, `--auto`, `--max-steps N` (unlimited by default like OpenCode; optional per-agent `steps:` in markdown frontmatter),
`--max-tokens N`, `--temperature T`, `--reasoning-effort low|medium|high|max`,
`--no-thinking`, `--quiet`. Thinking is printed to stderr as `[thinking] ...`,
tool calls as `[tool] name {...full JSON...}`, and full tool results as
`[ok|error] name:` followed by every output line; stdout carries only the final
answer so piping stays clean. `--quiet` suppresses progress and the session
summary (stdout-only answer); `--no-thinking` hides just the reasoning.
Without `--auto`, ask-level tools prompt on a terminal and are denied in
non-interactive runs; explicit `deny` rules always win. The default `autopilot`
agent already auto-approves ask-level tools.

## Agents

`autopilot` is the default. It owns a goal across the full lifecycle and uses the
`lifecycle` tool to keep state and evidence current.

| Agent | Best for | Tools | Auto-approve |
| --- | --- | --- | --- |
| `autopilot` (default) | End-to-end goals, plan through release | all | yes (explicit deny still wins) |
| `plan` | Read-only investigation and a testable plan | read-only + `lifecycle`, `memory` | no |
| `build` | Implementing planned tasks in verified slices | all | no |
| `verify` | Running checks fresh and recording evidence | read-only + `bash`, `lifecycle`, `memory` | no |
| `debug` | Reproducing failures and isolating root causes | all | no |
| `review` | Read-only diff review against criteria | read-only + `bash`, `lifecycle`, `memory` | no |
| `release` | Docs/version finalization and publishing | all | no |
| `operate` | Post-release health/smoke checks | read-only + `bash`, `lifecycle`, `memory` | no |
| `general` | General coding help | all | no |
| `explore` | Fast read-only codebase search | read-only + `memory` | no |

`memory` is available to **every** agent regardless of the table above.

Custom agents are markdown files in `.opencode/agent/`, `.opencode/agents/`,
`.ocr/agent/`, `.ocr/agents/`, or `~/.config/ocr/agent/`:

```markdown
---
description: Focused migration helper
mode: primary
tools: [read, edit, bash, memory, lifecycle]
auto_approve: false
steps: 200        # optional cap like OpenCode agent `steps`; omit for unlimited
---
You are a migration specialist working for {user_name}.
```

## Always-on memory

`ocr` includes the Rust equivalent of Cody Reichenbach's `opencode-memory` plugin.
Every project gets its own SQLite database outside the repository:

```text
<data_dir>/memory/registry.db
<data_dir>/memory/projects/<project-key>/memory.db
```

`project-key` is the first 16 hex chars of SHA-256 of the canonical project path.
With `OCR_HOME=/some/dir`, memory lives in `/some/dir/data/memory`; otherwise it
is under `<XDG_DATA_HOME>/ocr/memory` (default `~/.local/share/ocr/memory`).
`OCR_MEMORY_DATA_DIR` overrides the root.

Every agent prompt includes:

- mandatory rules to recall before acting and remember durable facts/decisions/handoffs;
- a bounded `<context key="ocr-memory">` digest rebuilt before **every** model call
  with the active lifecycle run (phase, doing/open tasks, open criteria, blocking
  findings, latest decision, next step), pinned memories and recent memories.

The `memory` tool actions:

| Action | Purpose |
| --- | --- |
| `remember` | Store content with kind, title, tags, importance 1–5, pinned, run_id; deduplicates active manual memories by kind + normalized content. |
| `recall` | Search query + filters (kind, tag, pinned, run_id, include_archived, limit); updates access stats. |
| `get` / `list` / `update` | Inspect, filter, or edit memories. |
| `archive` / `restore` | Soft delete and recover. |
| `status` | Project identity, DB path, counts, last lifecycle sync. |
| `recap` | Render the digest injected into context. |
| `sync_lifecycle` | Mirror `.ocr/lifecycle` and `.opencode/lifecycle` runs, decisions and handoffs into memory. |

## Lifecycle workflow

`autopilot` and the lifecycle agents drive a durable state machine stored under
`<workspace>/.ocr/lifecycle/` (`current` + `runs/<id>/state.json`):

```text
Plan → Build → Verify → Review → Release → Operate → Done
                  ↘ Debug ↗ (fix + regression test → Build)
```

The `lifecycle` tool exposes `start`, `status`, `plan`, `task`, `criterion`,
`evidence`, `decision`, `root_cause`, `finding`, `advance` and `block`.
Forward moves enforce gates: plan fields and lists; tasks done/skipped; latest
evidence per check passing; root cause before leaving debug; passing review with no
blocking findings; all criteria met plus release evidence; clean operate checks.
Backward moves require a reason; blocker/major findings cannot be accepted.

## Tools and permissions

| Tool | What it does |
| --- | --- |
| `memory` | Project SQLite memory (always available). |
| `lifecycle` | Durable lifecycle run management. |
| `read` | Line-numbered file reads with offset/limit. |
| `write` / `edit` | Create/overwrite files; exact string replacement with ambiguity protection. |
| `bash` | `sh -c` in the workspace with timeout (default 120 s, max 600 s), exit code, combined output. |
| `glob` / `grep` / `list` | Glob files (newest first), regex content search with include glob, directory listing. |
| `todowrite` | Structured todo list for the current work. |
| `webfetch` | Fetch http(s) URLs, strip HTML/scripts into readable text (permission-gated). |

File tools enforce workspace containment (lexical `..` checks plus canonicalizing
existing paths and nearest existing ancestors, blocking symlink escapes). Outputs
are capped (30k characters; 100 glob matches; 500 list entries; 2 MiB webfetch
body; 30k-character tool output).

Permissions default to `allow` for read/glob/grep/list/todowrite/memory/lifecycle
and `ask` for write/edit/bash/webfetch. Configure them in `opencode.json`:

```jsonc
{
  "permission": {
    "edit": "allow",
    "bash": { "git *": "allow", "rm *": "deny", "*": "ask" },
    "webfetch": "ask"
  }
}
```

## Configuration

Layers, lowest to highest precedence:

1. `~/.config/opencode/opencode.json[.jsonc]` (legacy compatibility, read only)
2. `~/.config/ocr/opencode.json[.jsonc]`
3. project `opencode.json`, `opencode.jsonc`, `ocr.json`, `ocr.jsonc` (in that order)
4. `OPENCODE_CONFIG_CONTENT`, then `OCR_CONFIG_CONTENT` (inline JSON)

Objects deep-merge; unknown keys are preserved so newer OpenCode documents load.
JSONC comments and trailing commas are accepted.

```jsonc
{
  "model": "opencode-go/deepseek-v4.1-flash",
  "default_agent": "autopilot",
  "user_name": "Cody Reichenbach",
  "instructions": ["CONTRIBUTING.md", "docs/*.md"],
  "permission": {
    "bash": { "git *": "allow", "*": "ask" }
  },
  "provider": {
    "opencode-go": { "options": { "baseURL": "https://opencode.ai/inference/go" } },
    "openai":     { "options": { "apiKey": "sk-..." } },
    "my-gateway": {
      "options": { "baseURL": "https://gateway.example/v1", "apiKey": "..." },
      "models": {
        "my-model": { "name": "My Model", "protocol": "chat-completions", "context": 128000, "output": 8192 }
      }
    }
  }
}
```

Environment variables: `OCR_HOME` (fully isolated config/data/cache root; used by
benchmarks and tests), `XDG_CONFIG_HOME`/`XDG_DATA_HOME`/`XDG_CACHE_HOME`,
`OCR_MODEL`, `OCR_AGENT`, `OCR_USER_NAME`, `OCR_GO_BASE_URL`, `OPENCODE_API_KEY`
(or `OCR_API_KEY`), `OCR_MEMORY_DATA_DIR`, `OPENCODE_CONFIG_CONTENT`,
`OCR_CONFIG_CONTENT`, and provider keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`,
`GEMINI_API_KEY`/`GOOGLE_API_KEY`, `OPENROUTER_API_KEY`, `OCR_<PROVIDER>_API_KEY`).

### Project instructions

`AGENTS.md` files are discovered from the global config dir, every ancestor of the
workspace (root to closest), plus `OCR.md` next to them and `instructions` entries
(files, directories or globs). Each file is capped at 64 KiB. This repository's
[AGENTS.md](AGENTS.md) is loaded automatically when you run `ocr` here.

### Direct providers

Besides `opencode-go`, `ocr` ships defaults for:

| Provider | Default protocol | Base URL | Key source |
| --- | --- | --- | --- |
| `openai` | Responses | `https://api.openai.com/v1` | `OPENAI_API_KEY` / config / `auth login openai --key` |
| `anthropic` | Messages | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` / config / auth store |
| `google` | generateContent | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY` / `GOOGLE_API_KEY` / auth store |
| `openrouter` | Chat Completions | `https://openrouter.ai/api/v1` | `OPENROUTER_API_KEY` / auth store |

Use `ocr models` to see all resolved models, or define your own with
`provider.<id>.models` as shown above. OpenCode Go catalog data comes from the live
endpoint and is refreshed hourly.

## Sessions

Sessions live in `<data_dir>/sessions/`:

- `<id>.json` — small metadata file (title, directory, model, agent, token totals, message count)
- `<id>.jsonl` — append-only transcript with text, reasoning and tool parts

```sh
ocr sessions                          # list (alias: ocr sessions list)
ocr sessions show <id>                # Markdown transcript
ocr sessions rename <id> New title
ocr sessions export <id> --format md --output session.md
ocr sessions export <id> --format json
ocr sessions delete <id>
ocr stats                             # local session + memory statistics (--json available)
```

Titles are derived locally from the first prompt (no extra model call) and can be
renamed. Every model/tool step is persisted, so a cancelled or failed turn keeps
completed steps and `--continue` / `--session` resume cleanly.

## Architecture

Cargo workspace with small focused crates; see
[docs/architecture.md](docs/architecture.md) for the full data flow.

| Crate | Responsibility |
| --- | --- |
| `ocr-config` | Paths, layered JSONC config, permissions, agents, instructions. |
| `ocr-auth` | Console device OAuth, refresh/revoke, API keys, usage, 0600 store. |
| `ocr-session` | JSON + JSONL sessions, titles, token totals, export, stats. |
| `ocr-provider` | Go catalog + cache/fallback, 4 streaming protocols, SSE, retries. |
| `ocr-memory` | Per-project SQLite memory, digest, lifecycle sync. |
| `ocr-lifecycle` | Durable lifecycle state machine and gates. |
| `ocr-tools` | 11 tools, workspace containment, permission enforcement. |
| `ocr-agent` | Streaming multi-step agent runtime, prompt assembly, compaction. |
| `ocr-tui` | ratatui chat UI, permission modal, slash commands. |
| `ocr-cli` | `ocr` binary and subcommands. |
| `xtask` | Rust-only build, check and memory benchmark automation. |

## Development

```sh
cargo xtask build --release --jobs 2
cargo xtask check                       # fmt --check, clippy -D warnings, tests, release build
cargo xtask bench-memory --compare-opencode
```

Tests never need the network or a live key: OAuth, all four streaming protocols,
the agent tool loop, every tool, permissions, lifecycle, memory, sessions, TUI event
pumping and CLI flows run against local mock servers (see `crates/*/tests` and
unit test modules). CI runs the same checks plus the memory budget and uploads the
Linux binary artifact.

## Security notes

- Credentials are stored only under the data dir (`auth.json`, mode `0600`,
  atomic rename) and are never printed by `auth list`/`status`; use
  `OPENCODE_API_KEY` if you prefer not to store a key.
- Tools are permission-gated; `autopilot` auto-approves `ask` by design, while
  explicit `deny` rules and workspace path containment still apply.
- `webfetch` is `ask` by default, rejects non-http(s) schemes and blocks the cloud
  metadata address; it does not implement a general SSRF allowlist yet.
- Memory databases live outside the project so writes never dirty git or invalidate
  lifecycle evidence.

## Documentation

- [docs/architecture.md](docs/architecture.md) — components, turn lifecycle, protocols, auth, memory/CPU budget choices.
- [docs/parity.md](docs/parity.md) — feature matrix, intentional differences, roadmap.
- [docs/benchmark.md](docs/benchmark.md) — memory/CPU measurements and reproduction steps.
- [HANDOFF.md](HANDOFF.md) — self-development handoff for the new `ocr` agent (read first): current state, guardrails, backlog, release steps.
- [CHANGELOG.md](CHANGELOG.md) — release notes.
- [AGENTS.md](AGENTS.md) — rules for every AI contributor (Rust-only tooling, memory use, language policy).

## Author and license

Created and maintained by **Cody Reichenbach**. Licensed under the [MIT License](LICENSE),
Copyright © 2026 Cody Reichenbach.

`ocr` is an independent implementation inspired by the MIT-licensed
[OpenCode](https://github.com/anomalyco/opencode) project and is not affiliated
with or endorsed by OpenCode/Anomaly.
