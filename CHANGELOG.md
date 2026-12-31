# Changelog

All notable changes to `ocr` are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow
[Semantic Versioning](https://semver.org/).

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
