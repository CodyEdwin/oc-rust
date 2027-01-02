# Changelog

All notable changes to `ocr` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- **The side panel shows the live lifecycle run.** The panel now renders a
  `LIFECYCLE` section — phase, `open/total` counts and compact `t1 ▸ title`
  rows with status glyphs, capped at twelve with a `+N more` marker. `ocr-tui`
  reads `<workspace>/.ocr/lifecycle` at most once a second from the 80 ms
  ticker and bumps `panel_version` only when the snapshot actually changed, so
  the redraw path never touches the disk (`panel_input` no longer re-reads it
  per frame).
- **Hover marquee for rows that cannot fit.** A clipped panel row used to be
  truncated, so a long task title was unreadable. `PanelCache` now keeps the
  untruncated text of every clipped row, and while the mouse hovers one of
  them the row scrolls sideways one column per 200 ms tick (with a short pause
  at the start of each pass) and resets when the pointer leaves or moves to
  another row. Only the hovered row is re-windowed from the cached text — no
  rebuild, no input re-gather.
- **`cargo xtask release` cuts a release in one Rust command.** `release
  [--bump minor|patch] [--dry-run] [--skip-artifact]` refuses a dirty tree, a
  missing or empty `[Unreleased]`, bumps `Cargo.toml` and rolls `CHANGELOG.md`
  through the same code as `version --bump`, refreshes `Cargo.lock`, runs
  `version --verify`, commits `Release vX.Y.Z`, tags it, pushes `main` and the
  tag, then downloads the published `ocr-linux-x86_64` and its `.sha256`,
  checks the digest and confirms `ocr --version` — the artifact, not the
  intention. `docs/versioning.md` now describes exactly what exists.
- **The version is derived in the docs too.** README, `HANDOFF.md` and
  `docs/parity.md` no longer name a literal version; the install line resolves
  the latest release tag at run time and the changelog is the single place a
  number appears.

### Changed

- **Idle TUI memory fell from 8.4 MiB to 7.6 MiB, and the release profile is now
  tuned for it.** Profiling `/proc/<pid>/smaps` on a live TUI showed the idle
  footprint was never heap: only ~520 kB of `[heap]` against ~4.1 MiB of the
  binary's own resident text and rodata. The release profile therefore moves from
  `opt-level = "s"` + thin LTO to `opt-level = "z"` + **fat** LTO, shrinking the
  stripped binary from 7.51 MB to 6.28 MB (measured ladder: `z`+thin 7.35 MB /
  8.1–8.3 MiB idle). The SQLite page cache is also capped at 256 KiB per
  connection instead of the 2 MiB default, for both the project memory database
  and the project registry.
- **`cargo xtask bench-memory` now measures a real session.** It seeds a
  240-message transcript (reasoning, multi-line grep output, fenced code) into an
  isolated `OCR_HOME` and reports it as `ocr_tui_long` alongside the empty TUI, so
  a long-session regression can no longer slip past the 50 MiB gate. The current
  numbers are 7.6 MiB idle and 8.7 MiB on the long session.

### Fixed

- **`bench-memory` no longer reports a bogus exit 137.** The harness wrote `/quit`
  exactly once at 1.2 s; a keystroke that arrived before the TUI armed raw mode
  was swallowed by the tty line discipline, leaving the child to run to the 10 s
  kill and be reported as a failed run. It now re-sends `/quit` every 600 ms until
  the child exits.

- **`lifecycle plan` can no longer delete recorded work.** `plan(replace=true, …)`
  cleared both the task and criterion lists even when the call supplied no
  replacement for them, so a run that re-recorded its brief lost eight tasks (six
  already `done`) with only "Plan updated." as feedback. `replace=true` is now
  refused, with the count of items it would drop, unless the same call passes the
  replacement list; a genuine replacement replies `Replaced N existing item(s).`
  The `lifecycle` tool help also spells out that criteria — not tasks — gate
  `advance` out of Plan.
- **The shell tool keeps output produced before a timeout.** Killing a command at
  its timeout used to discard everything it had printed and report `(no output)`.
  Both pipes are now drained while the child runs, so whatever it wrote before the
  kill is returned under `command timed out after Ns`.
- **TUI no longer closes on its own.** `run_tui` used to exit silently when
  crossterm's event stream ended (`None`) and propagate any terminal write error;
  draw errors are now logged and retried, a finished input stream keeps the
  session alive with a notice, and `SIGHUP`/`SIGTERM`/`SIGINT`/`SIGQUIT`/`SIGPIPE`
  are ignored while the TUI runs. Exiting requires a deliberate double `Ctrl+C`
  (or `Ctrl+D`/`/exit`) on an empty, idle prompt; a panic writes
  `<data>/logs/tui-crash.log`.
- **TUI hit-testing no longer rescans the transcript every frame.** A click on a
  tool card used to re-flatten the whole transcript to find its header, burning a
  full core on long sessions. Header rows are now recorded once when the cached
  transcript is built and looked up by row index; the live tail is the only thing
  scanned, and only for the current turn.
- **Every tool card now collapses to one summary line by default**, including
  `read` and `edit`, so a long session stays scannable instead of dumping whole
  files and diffs into the transcript. Click the header to expand; `edit`'s
  collapsed header shows `(-removed +added)`, and a long `shell` command still
  stays readable.
- **Long tool-header summaries wrap instead of being cut off.** Paths and commands
  that did not fit were ellipsized with `…` on the right like a dead end; they now
  continue on the next line, and the card's click hitbox covers the wrapped rows.
- **`write`/`edit` may now target paths outside the workspace**, absolute or
  relative, as long as the permission layer allows the call. `read`/`glob`/`grep`
  honour a path Cody names outright (absolute or `~/…`) — see the path-policy fix
  below — while a relative climb out of the workspace is still refused.
- **TUI memory and CPU hog.** The chat view cloned the whole rendered transcript
  twice per frame (`line_cache.clone()` + `lines.clone()` into `Text`); it now
  clones only the visible window. Idle peak RSS stays ~8 MiB and a 645-message
  4 MB session peaks at ~17 MiB instead of growing to 45–90 MiB with a spinning
  core.
- **Mid-turn steering**: pressing Enter while a turn streams now sends the text
  into the running turn (`AgentRuntime::steer`), drained at the next step
  boundary as a user message, instead of requiring `Esc` first. The nudge panel
  renders **inside the live turn at the end of the log** (its arrival position,
  using the same panel as a normal prompt) rather than above the in-progress turn
  where follow mode scrolled it out of view; `AgentEvent::UserSteered` carries the
  text so the confirmation cannot draw a duplicate. A nudge that arrived after the
  last step boundary is handed back in `TurnOutcome::pending_steers` and re-queued
  by the TUI as the next prompt, so it neither leaks into an unrelated turn nor
  disappears.
- **A mid-turn message is always additive.** The system prompt now carries a fixed
  `## Mid-turn messages are additive` section: a message sent while a turn runs is
  folded in as extra scope and the agent keeps its run, plan, phases, tasks,
  criteria and findings. It only stops, cancels, re-plans or supersedes on an
  explicit, strictly-worded instruction, and never calls `lifecycle` with
  `action=start` or `action=block` because of a casual nudge. The wording is static
  so the prompt-cache prefix stays byte-identical.
- **Token usage no longer balloons.** Four causes were fixed after a day of
  usage burned far faster than upstream OpenCode:
  1. `fit_transcript` never enforced its budget — every message kept an
     800-char floor, so long sessions sent a median of ~200k prompt tokens on
     every step. It now drops the oldest whole messages until the budget is
     met (measured ~68% fewer billed prompt tokens on real 400-turn sessions).
  2. A stored credential (`ocr auth login`) now wins over an ambient
     `OPENCODE_API_KEY`, so a shell env var can no longer silently bill a
     different account — and tests no longer consume real usage.
  3. A tool result no longer looks up a stale live tool card by name only.
  4. The live transcript rendered in arrival order, so thinking, text and tool
     calls interleave like OpenCode instead of stacking all tool calls at the
     bottom with the reasoning far above.
- **One path policy for all five file tools.** `read`, `grep`, `glob` and `list`
  now accept a path named outright (absolute or `~/…`) just as `write`/`edit`
  already did, so a session can read back `~/ocr_issues.md` with the normal tools
  instead of a shell heredoc. A relative climb out of the workspace is still
  refused everywhere.
- **Silent tool loops stop.** A turn could run 68 model steps and 112 read-only
  tool calls without writing a word. An identical read-only call already run in
  the turn is now suppressed with a note instead of re-executed (any mutating call
  resets the memo), the model gets a stall reminder after 3 textless steps, and at
  24 it is forced into a tool-free wrap-up answer. The system prompt gains a fixed
  `## Answer, don't loop` section.
- **`lifecycle advance to=operate` works from Release.** A `target=released` run
  errored with "the allowed next phase is done … got operate" even though the
  documented chain is Release → Operate → Done. It now promotes the target to
  `operated` and advances.
- **A stale failing check no longer wedges Verify.** The gate judged every check
  that had ever failed; a later passing record now supersedes an older failure
  (evidence is append-only, so a newer pass is the newer truth), while a check
  whose *latest* record still fails keeps the run in Verify.
- **`memory` and the injected `<ocr-memory>` digest agree at startup.** Lifecycle
  artifacts were only read into the memory database by a manual
  `memory(action=sync_lifecycle)`, so `memory status`/`list` reported 0 while the
  digest already showed lifecycle state. The runtime now syncs on open.
- **`lifecycle status` sees legacy `.opencode/lifecycle` runs.** Runs written by an
  earlier build (and runs whose `current` pointer is gone) were reported as "No
  lifecycle run in this workspace". Both roots are read now and with no current
  run the finished runs are listed.
- **`.ocr/` workspace state is git-ignored automatically.** Starting a lifecycle
  run in a git repo adds a `.ocr/` rule to `.gitignore` once (existing rules are
  kept, non-repo workspaces untouched), so `git add -A` can no longer sweep agent
  state into a project commit.
- **The `issue` list action summarises instead of flooding.** It dumped every
  detail body and was cut mid-entry by the 30k tool-output cap. It now prints one
  line per issue (id, status, kind, title, note count) with an
  `action=show id=<id>` pointer, an optional `limit` (default 40) and the existing
  `status` filter.
- **The shell tool finds `cargo` and gives a POSIX `env`.** `<shell> -c` never
  sourced `~/.cargo/env`, so `cargo` was "No such file or directory" in a
  Rust-only workspace; the tool now prepends existing toolchain bin dirs
  (`~/.cargo/bin`, `~/.local/bin`) to `PATH`. The user's login shell ships an
  `env` builtin that shadows `/usr/bin/env` and prints the whole environment as
  one JSON line, so a POSIX `env` function is prepended to the command for
  POSIX-like shells (`rsh` included).

### Added

- **Build version in the TUI header.** The top-left `OC` badge now shows the
  running build right after it (`OC v0.1.0`) so the current version is visible
  without `ocr --version`; the figure is compiled in from the crate, never
  hard-coded, and the title truncation accounts for its width.
- Prompt history on `Up`/`Down`, a `/` command completion popup, bundled OpenCode
  themes (`theme.rs`), configurable `keybinds` (palette `ctrl+p`, agent cycle
  `shift+tab`, leader chords), the command palette and agent/model/session/theme
  picker dialogs, and humanized read-tool pagination notes.
- The shell tool is now named `shell` like upstream OpenCode (`bash` stays
  accepted as a config/permission/transcript alias) and runs `$SHELL` by default
  (Cody's login shell `rsh`), with `OCR_SHELL` and config `shell` overrides.
- **Numbered reply markers on the chat scrollbar.** Every assistant text reply
  gets a clickable dot on the scrollbar track, numbered bottom-up (1 = the most
  recent answer) and positioned proportionally to its content row, so a marker
  moves with the text it points at. Clicking a dot jumps the view to that reply;
  the newest 35 replies are labelled and older ones stay reachable by scrolling.
- `issue` tool (available to every agent) plus `ocr issues
  list|show|report|update|resolve|reopen`: agents report problems they hit with
  upstream OpenCode itself into a durable `<data>/issues.json` tracker (deduped
  reports, statuses, notes, `--all`/`--json`).

## [0.1.0] — 2026-12-31

First public release. Author: **Cody Reichenbach**.

### Added

- **OpenCode Go subscription support** via the real Console device OAuth flow
  (`opencode-cli`, org selection, polling, token refresh rotation, revocation),
  API-key login, 0600 credential storage and the `/v1/usage` limits endpoint.
- **Streaming inference** for all four Go protocols: OpenAI Chat Completions,
  OpenAI Responses, Anthropic Messages and Gemini `streamGenerateContent`, with a
  shared SSE decoder, retry handling, stable `x-opencode-session` headers and a
  live `/v1/models` catalog with cache and offline fallback.
- **Autopilot-first agents**: `autopilot` is the default and auto-approves asks
  unless a rule denies them. Also built in: `plan`, `build`, `verify`, `debug`,
  `review`, `release`, `operate`, `general`, `explore`; custom markdown agents.
- **Configurable name**: `user_name` (default `Cody Reichenbach`) and
  `OCR_USER_NAME` tell every agent how to address the user, in replies and reasoning.
- **Always-on memory**: built-in `ocr-memory` SQLite store per project, ten
  `memory` actions, lifecycle sync, bounded digest injected into every system
  prompt, and mandatory memory instructions/tool access for every agent.
- **Lifecycle workflow**: durable `.ocr/lifecycle` state machine, lifecycle gates,
  and a model-callable `lifecycle` tool with start/status/plan/task/criterion/
  evidence/decision/root_cause/finding/advance/block.
- **Tools with permissions**: read, write, edit, bash, glob, grep, list, todowrite,
  webfetch, memory and lifecycle; allow/ask/deny rules with patterns.
- **Sessions**: compact JSON metadata + JSONL transcripts, local titles, token
  accounting, resume, list/show/rename/delete/export, per-session `stats`.
- **Interfaces**: `ocr run` headless streaming and `ocr tui` interactive ratatui UI
  redesigned after OpenCode's dark theme and layout: `OC` badge top bar with title
  shimmer while working, near-black canvas with centered column, raised user prompt
  cards with blue accent bars, raised composer with cursor/placeholder/agent-model
  meta row, optional Ctrl+B sidebar, animated spinner/thinking dots, slim scrollbar,
  verbose-by-default full thinking + full tool output. Formatted tool cards include
  syntax-highlighted LCS edit diffs (teal added, red removed, blue keywords, orange
  numbers, teal strings, dim comments), syntax-highlighted write previews and read
  results with dim line numbers, `$`/exit badges for bash, and clean mouse-wheel /
  ↑↓ / PgUp/PgDn / Ctrl+Home+End scrolling with a `↑ N lines below` indicator.
  Opening `ocr` / `ocr tui` in a directory automatically loads that directory's
  latest session with the entire chat history immediately (`--new` starts fresh,
  `--session ID` picks one). Full-width left-aligned canvas and composer; clickable/
  draggable scrollbar thumb; blue `↓ Jump to latest` pill at the bottom-right above
  the composer while scrolled up; real-time streaming via 60 fps frame coalescing
  and cached transcript rendering; multi-line prompt editor (Shift+Enter/Ctrl+J
  newlines, wrapping, cursor movement across lines, Home/End per line, bracketed
  paste, Ctrl+W word delete, Backspace compatible with Backspace/Ctrl+H/0x7f/0x08).
  Bash cards start collapsed and expand/collapse on click; step limits now match OpenCode: unlimited by default, optional `steps:` per markdown agent / `--max-steps N`, with an automatic tool-free wrap-up summary if a configured cap is reached (no more Turn failed after 24 steps); bottom-left working animation is a wave of blue/dim squares with esc interrupt and no elapsed timer. Also `auth`, `models`, `sessions`, `stats`, `agents`.
- **Rust-only tooling**: `cargo xtask build|check|bench-memory`; no Python or
  shell helper scripts. `AGENTS.md` records the rule for every AI contributor:
  Rust for build/debug tooling, C where comfortable, Gradle/Groovy for Java.
- **Documentation**: README, architecture, parity/roadmap, memory benchmark report,
  MIT license naming Cody Reichenbach.
- **CI**: GitHub Actions for checks, memory budget and artifact upload; release
  workflow for tagged binaries.

[0.1.0]: https://github.com/CodyEdwin/oc-rust/releases/tag/v0.1.0
