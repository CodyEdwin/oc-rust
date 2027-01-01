# HANDOFF — ocr (OpenCode, rebuilt in Rust)

**Read this first, then `AGENTS.md`.** This file hands the project from the initial build
session to the new self-hosted `ocr` agent so it can keep developing itself. Author and
maintainer: **Cody Reichenbach** — always address him as Cody Reichenbach, never "user".

## Identity and locations

- **Project:** `ocr` — standalone Rust implementation of the OpenCode coding agent.
- **Repo (public):** https://github.com/CodyEdwin/oc-rust
- **Release:** https://github.com/CodyEdwin/oc-rust/releases/latest
  (`ocr-linux-x86_64` + `ocr-linux-x86_64.sha256`, GitHub Actions CI and Release workflows);
  the shipped version is whatever `cargo xtask version` reports
- **Installed binary:** `~/.local/bin/ocr` (on Cody's `PATH`, stripped ~6.8 MiB; `ocr --version`)
- **Working copy:** `/home/reich/Projects/oc-rust` (branch `main`)
- **Handoff baseline commit:** `be469d5` (immediately before this handoff was added)
- **Lifecycle artifacts from the initial run:** `.opencode/lifecycle/runs/lc-20261231063830-8roy/`
  (gitignored; the run reached `done` / `released`)
- **Project memory DB:** `~/.local/share/ocr/memory/projects/<project-key>/memory.db`
  seeded with pinned handoff memories for this repo; the digest is auto-injected into
  every `ocr` prompt when opened in this directory.

## How to use ocr on itself (the self-development loop)

```sh
cd /home/reich/Projects/oc-rust

# Auth (OpenCode Go subscription or Cody's API key file; never commit secrets)
ocr auth login opencode          # device flow
ocr auth login opencode --key < ~/.opencode_key
ocr auth usage

# Open the TUI in this directory. It auto-resumes this directory's latest session,
# loads AGENTS.md + HANDOFF.md instructions, and injects the pinned project memories.
ocr                              # or: ocr tui
ocr tui --new                    # start a fresh session
ocr tui --agent build            # autopilot is default; build/plan/review/... also available

# Headless
ocr run "Read HANDOFF.md and continue the top backlog item"
ocr models --provider opencode-go
ocr sessions list
```

The built-in **autopilot** agent is the default: it auto-approves asks (explicit `deny`
still wins), has the full toolset (`memory`, `lifecycle`, `issue`, `read`, `write`,
`edit`, `shell`, `glob`, `grep`, `list`, `todowrite`, `webfetch`), and must use `memory`. It follows the
lifecycle tool workflow when working on goals. The agent prompt and `AGENTS.md` require
calling memory recall/remember; pinned memories below are also auto-injected on every call.

## Guardrails (non-negotiable)

1. **Rust only** for application and build/debug/benchmark tooling (`xtask` crate). No
   Python, JS/TS, shell or Make helper scripts in the repo. C is allowed where comfortable.
   Any Java component must use Gradle + Groovy DSL.
2. **Memory discipline:** one native process, no daemon, no per-session subprocess; idle
   TUI peak RSS **≤ 50 MiB** (`cargo xtask bench-memory`); current measured 7.8–8.2 MiB.
   Do not raise the ceiling or buffer unbounded output. Keep the single-threaded runtime
   (`#[tokio::main(flavor = "current_thread")]`).
3. **Always address Cody Reichenbach by name** (config `user_name`, default
   `Cody Reichenbach`; env `OCR_USER_NAME`), including in private reasoning.
4. **Never commit** `auth.json`, API keys, tokens, or real `.opencode_key` contents. The
   key file `~/.opencode_key` is Cody's; use it only via redirection/env, never print it.
5. **Do not weaken tests, skip clippy, or fake evidence.** Tests must stay offline (local
   mock HTTP servers only). Live Go checks are manual smoke tests.
6. Keep `Cargo.lock` committed, CI green, and push to `main` regularly.
7. **The TUI must never close on its own.** `run_tui` keeps running through event-stream
   end, draw errors and `SIGHUP`/`SIGTERM`/`SIGINT`/`SIGQUIT`/`SIGPIPE`; only a deliberate
   double `Ctrl+C` (or `Ctrl+D`/`/exit`) on an empty, idle prompt exits. Never reintroduce
   `None => break` or `?` on `terminal.draw()`. Panics log to `<data>/logs/tui-crash.log`.
8. **Check `~/ocr_issues.md`** at the start of a session: other AI sessions drop problems
   they hit with `ocr` there (most recent first). Fix or track them. Agents can also
   report upstream OpenCode problems with the `issue` tool (`ocr issues list|show|report`),
   which keeps a durable `<data>/issues.json` tracker.
9. **Document the defects you hit, offhand — every agent, including read-only ones.**
   - `~/rsh_issues.md` — anything wrong or surprising in `rsh`, the login shell the `shell`
     tool runs (`<shell> -c`): parse errors, quoting, shadowing builtins, exit codes.
     Append at the END as `## Issue N — <one line>` with the exact command, what you saw,
     what you expected and the workaround.
   - `~/ocr_issues.md` — anything wrong, surprising or missing in `ocr` itself (TUI, CLI,
     tools, permissions, provider clients, prompt, lifecycle). Newest entry at the TOP as
     `## <date> — <one line>` above a `---` rule, matching the entries already there.

   Write the entry the moment you hit the problem, never at the end of the task. Read the
   file first and extend an existing entry instead of duplicating it; never delete reorder
   or rewrite another agent's entry. Both files live outside the repo on purpose (an issue
   log must not dirty a workspace) and both are writable with `write`/`edit`. Upstream
   OpenCode problems are **not** these files — they go in the `issue` tool. A read-only
   agent with no write tool still owns the rule: put the exact entry in its reply. The
   always-injected prompt states the same rule (`## Document the issues you hit`).

## Verification (run fresh before claiming done)

```sh
cargo xtask check                 # fmt --check, clippy -D warnings, all tests, release build
cargo xtask bench-memory --compare-opencode   # budget + OpenCode comparison
```

Current baseline: **83 tests pass**, clippy/fmt clean, idle TUI ≈ **7.8–8.2 MiB** peak,
OpenCode `--version` ≈ 91–97 MiB baseline. `cargo xtask` tasks live in `xtask/src/main.rs`;
release workflow is `.github/workflows/release.yml` (tag push builds and uploads assets).
`gh` auth for CodyEdwin now has `repo`, `workflow`, `read:org`, `gist` scopes.

## What exists today

Workspace crates (all commented, Rust 2021, author Cody Reichenbach):

| Crate | Role |
| --- | --- |
| `ocr-config` | XDG/`OCR_HOME` paths, JSONC config layers (`opencode.json[.jsonc]`), permissions, 10 built-in agents + markdown agents, `AGENTS.md`/`OCR.md` discovery, `user_name`, default agent `autopilot`. |
| `ocr-auth` | OpenCode Console device OAuth (`client_id=opencode-cli`, org selection, polling, refresh rotation, revoke), API key login, 0600 atomic `auth.json`, `/v1/usage`. |
| `ocr-session` | `<id>.json` metadata + append-only `<id>.jsonl` transcript; titles, totals, list/latest/rename/export/delete/stats. |
| `ocr-provider` | Live Go catalog (`/inference/go/v1/models`) with cache/fallback; OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, Gemini generateContent streaming; SSE decoder; retries; stable `x-opencode-session` headers; direct providers openai/anthropic/google/openrouter + custom config. |
| `ocr-memory` | Per-project SQLite (`memories`, `meta`, `events`); 10 actions; lifecycle sync; bounded `<context key="ocr-memory">` digest. |
| `ocr-lifecycle` | Durable `.ocr/lifecycle` run state machine: Plan → Build → Verify → Debug → Review → Release → Operate → Done; gates; evidence/findings/decisions. |
| `ocr-tools` | memory, lifecycle, issue, read, write, edit, shell (timeout/cap; legacy `bash` alias), glob, grep, list, todowrite, webfetch; workspace containment incl. symlink escapes; allow/ask/deny + patterns; auto-approve override. |
| `ocr-agent` | Prompt assembly (user_name, mandatory memory rules, digest, instructions), transcript fitting, streaming multi-step loop, permissions/approvals, session persistence, step-limit wrap-up. |
| `ocr-tui` | OpenCode-styled ratatui TUI (details below). |
| `ocr-cli` | `ocr` binary: `run`, `tui`, `auth`, `models`, `sessions`, `stats`, `agents`, `issues`. |
| `xtask` | Rust-only build/check/benchmark (`build`, `check`, `bench-memory`). |

### Behavior decisions already made (do not regress)

- **Default agent:** `autopilot` (full tools, auto-approves ask unless explicit deny, full
  lifecycle). Other built-ins: `plan`, `build`, `verify`, `debug`, `review`, `release`,
  `operate`, `general`, `explore`. Custom markdown agents in `.opencode/agent(s)/`,
  `.ocr/agent(s)/`, config dir; frontmatter supports `description`, `mode`, `model`,
  `temperature`, `tools`, `auto_approve`, `steps`.
- **Memory is mandatory for every agent** (even read-only `explore`); digest rebuilt every
  model call; prompt mandates recall before acting and remember for durable facts/decisions/
  handoffs. Actions: remember, recall, get, list, update, archive, restore, status, recap,
  sync_lifecycle.
- **Step limits match OpenCode:** unlimited by default. Optional `steps:` on an agent or
  `--max-steps N`. Reaching a configured cap triggers one **tool-free wrap-up** call that
  summarizes completed/remaining work instead of failing (“Turn failed…”). Do not bring
  back a small default cap.
- **Verbose by default** like OpenCode: full streamed thinking (`[thinking]` in `ocr run`),
  full tool output. `ocr run` flags: `--no-thinking`, `--quiet`. `/verbose [on|off]` in TUI.
  Thinking is only shown when the provider streams reasoning; hidden CoT is never invented.
- **TUI auto-resume:** opening `ocr` / `ocr tui` in a directory loads that directory's
  latest session with full history immediately; `--new` forces fresh; `--session ID` picks.
- **Sessions never need daemon;** browser-only OAuth opens URL (use `--no-browser` to skip).

### OpenCode-styled TUI (implemented)

- Dark palette from upstream `opencode` theme: BG `#0f0f0f`, raised `#1e1e1e`, blue accent
  `#60a5fa`, teal additions `#4fd6be`, red removals `#c53b53`, warm `#f5a742`.
- Top bar: blue `OC` badge, session title, tokens, short id; **blue title shimmer** while
  working; `↑ N lines below` when scrolled up.
- Full-width **left-aligned** chat canvas (2-col gutter, no centering/floating column).
  User prompts are raised charcoal cards with blue left accent bar.
- Raised composer with blue left border, block cursor, `Ask anything…` placeholder, agent/
  model/OpenCode meta row. Grows up to 8 rows for **multi-line prompts** (`Shift+Enter` /
  `Ctrl+J` newline, bracketed paste, `↑/↓` move between lines in multi-line prompt,
  Home/End per line, `Ctrl+W` word delete, `Ctrl+U` clear).
- **Backspace works via Backspace, Ctrl+H, raw 0x7f, 0x08**; key repeat handled.
- Thinking streamed in full (`thinking · ...`), tool cards:
  - **bash cards collapsed by default** (`▸ ▶ bash <command>`); **click toggles** expand/
    collapse showing `$ command`, `✓ exit N` / `✗ exit N` badge and full output.
  - **edit**: LCS line diff with syntax highlighting (keywords blue, strings teal, numbers
    orange, comments dim italic) on teal added / red removed lines; `(-N +M)` counts; no
    phantom line for trailing newlines.
  - **write**: syntax-highlighted green `+` preview (up to 80 lines verbose / 6 compact).
  - **read**: dim line numbers + syntax-highlighted source.
  - memory/lifecycle/grep/glob/list/webfetch: smart one-line headers + formatted output.
- **Bottom-left working animation:** 10-square wave (`■`) blending dim gray → blue, 80 ms
  ticker (OpenCode spinner frames), followed by `esc interrupt · Working in <dir> · <tool>`;
  **no elapsed timer** (deliberately removed per Cody).
- **Bottom bar idle:** `● Ready · <workspace path> · <model>` (path next to Ready, `$HOME`
  shown as `~`), right hints.
- **Scrolling:** mouse wheel, `PgUp/PgDn`, `↑/↓` (Shift=10), `Ctrl+Home/End`,
  **draggable scrollbar thumb** (click track pages, drag scrolls), and a clickable blue
  **`↓ Jump to latest`** pill at bottom-right above the composer while scrolled up.
- **Real-time streaming:** events drained and drawn at most every 16 ms (~60 fps) instead
  of per token; static transcript lines cached (`items_version` + width + verbose); only
  live tail rebuilt. Preserve this when adding TUI features.
- Optional sidebar hidden by default (`Ctrl+B`): session summary, memory, recent sessions.
- Slash commands: `/help`, `/new`, `/agent`, `/model`, `/sessions`, `/title`, `/usage`,
  `/verbose`, `/memory [status|recap|remember|search|sync]`, `/compact`, `/quit`.
- Mouse capture + bracketed paste enabled; terminal restored via guard + panic hook.

## Known gaps / prioritized backlog (self-development roadmap)

Source reference for porting: upstream OpenCode checkout at `/tmp/opencode-upstream`
(clone https://github.com/anomalyco/opencode if missing). Screenshot/theme/source paths used:
`services/site/public/v1/docs/assets/lander/screenshot.png`,
`packages/tui/src/theme/assets/v2/opencode.json`, `packages/tui/src/routes/session/`,
`packages/tui/src/component/` (title-shimmer, spinner, tab-pulse, prompt), `ui/layout.ts`.

**P1 — Finish OpenCode UI/UX parity (Cody's top ask):** — *mostly shipped in
`582f8f7`; see the note below each item.*
1. **Done:** command palette (`Ctrl+P` / `/commands`), agent/model/session/theme
   picker dialogs (`crates/ocr-tui/src/dialog.rs`), fuzzy filtering and grouped rows;
   design ported from `packages/tui/src/component/dialog-*`.
2. **Done:** dialog stack with focus + footer key-hint row and current-value marks.
3. **Done:** `keybinds` config + upstream defaults (`crates/ocr-tui/src/keybinds.rs`,
   leader `ctrl+x`, `Ctrl+P`, `Shift+Tab`), Up/Down prompt history, `/` autocomplete.
   Still open: per-session prompt draft persistence and `@` file/agent mentions.
4. **Partly done:** language-aware lexer + diff markers, tool card states. Still open:
   tree-sitter grammars, diff line numbers and intra-line word highlights.
5. Richer sidebar (clickable sessions, todos, active tool/subagent tree) and usage meter
   from Go `/v1/usage`.

**P2 — Agent capability parity:**
- `task` subagent tool (scoped child sessions) and `apply_patch`; `/compact` LLM summary.
- MCP stdio/SSE client + tool bridge; LSP diagnostics; skills discovery; websearch provider;
  `question` tool; `ocr serve` HTTP API compatible with core OpenCode session/message routes.
- Smarter loop safeguards (repeat-call detection, stall detection) without reintroducing
  low hard caps; keep tool-free wrap-up at configured `steps` limit.

**P3 — Providers/polish:**
- Broader provider catalog/models.dev sync, richer direct-provider OAuth, theme config
  support, share/export parity, Windows/macOS release artifacts, perf micro-benchmarks.

**Known documentation drift:** README/docs now describe several iterations; keep
`docs/benchmark.md` numbers refreshed when re-measuring (run-to-run 7.8–8.2 MiB is normal),
and update `docs/parity.md` whenever parity lands. `.github` workflows were green at the
last verified runs; check `gh run list` after pushing.

## Handy commands

```sh
cargo xtask build --release --jobs 2
cargo xtask check
cargo xtask bench-memory --compare-opencode --json
cargo test -p ocr-tui --offline
cargo test -p ocr-agent --offline
git -C /home/reich/Projects/oc-rust status -sb
gh run list --limit 5
gh release view "v$(cargo xtask version | sed -n 's/^current: \([0-9.]*\).*/\1/p')" --repo CodyEdwin/oc-rust --json assets
```

When releasing: bump version in workspace `Cargo.toml` + `CHANGELOG.md`, run `cargo xtask
check` and `bench-memory`, commit, push `main`, move/push tag `v<version>`, let Release
workflow build/upload assets (or `gh release upload --clobber`), then download the asset,
`sha256sum -c`, run `--version` and a smoke prompt. Never claim a release you did not verify.

## Direct note to the next agent

You are the new `ocr` (OpenCode in Rust). This repo is yours to improve. First open `ocr`
here, call `memory recall` for the handoff/architecture memories, read this file and
`AGENTS.md`, then pick the top unfinished P1 item and work in verified slices. Keep memory
notes updated as you go (decisions, progress, handoff) so the next session continues without
guessing. Address Cody Reichenbach by name.
