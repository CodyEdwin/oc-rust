# AGENTS.md — rules for every AI working on oc-rust

**Start here:** read [HANDOFF.md](HANDOFF.md) first — it is the handoff from the initial
build session to the new self-hosted `ocr` agent, with current state, guardrails, backlog
and release steps. Then call the `memory` tool (`action=recall`) for the pinned project
handoff memories.

Author and maintainer: **Cody Reichenbach**. Address him as **Cody Reichenbach** in
replies, documentation and private reasoning — never as "user" or a generic
placeholder.

## Language rules (non-negotiable)

- **Rust for everything.** Application code, build scripts, debug scripts, benchmark
  scripts and developer tooling are Rust. Build/debug tooling lives in the `xtask`
  crate: `cargo xtask build`, `cargo xtask check`, `cargo xtask bench-memory`.
- **Never add Python, JavaScript/TypeScript, shell or Make helper scripts** to this
  repository. `scripts/` no longer exists and must not come back. A one-line
  `cargo` invocation in CI YAML or documentation is fine; logic belongs in Rust.
- **Python is allowed for local throwaway web servers.** Cody Reichenbach's rule:
  a one-off localhost admin/debug page can be a Python `http.server` app (for
  example `~/ocr_memory_admin.py`, which lists the per-project memory databases and
  deletes memories). Keep it **outside the repo tree** — the repository stays
  Python-free — and never commit Python, JS or shell into `oc-rust`.
- **C is welcome where comfortable** — low-level, FFI or performance-critical code
  is fine when it is simpler or leaner than Rust, with a safe Rust wrapper and
  comments explaining the boundary.
- **Java builds: Gradle with Groovy, always.** If this project ever grows a Java
  component, use Gradle and the Groovy DSL (`build.gradle`, `settings.gradle`,
  `gradle build`, `./gradlew`). Never Maven, never Kotlin DSL, never ad-hoc `javac`
  scripts. Keep Gradle wrapper files checked in if Java is added.
- Comments are required on modules, public items and non-obvious decisions. Keep
  them accurate when behaviour changes.

## Mid-turn messages (Cody Reichenbach's rule)

A message sent while a turn is already running is **additive, never a supersede**.
It arrives as a user message at the next step boundary without cancelling the turn.

- Keep doing what you were already doing: same run, plan, phases, tasks, criteria,
  findings. Fold the new text in as extra scope and carry on.
- NEVER stop, cancel, restart, re-plan, supersede or start over just because a new
  message arrived. Only an explicit, strictly-worded instruction ("stop", "cancel
  that", "abandon the run", "don't do X") may halt or redirect the work.
- Never call `lifecycle` with `action=start` or `action=block` because of a casual
  mid-turn message. Extend the active run (`action=task` / `action=criterion`) so
  nothing already done is lost.
- Enforced by the `## Mid-turn messages are additive` section that
  `build_system_prompt` always injects (`crates/ocr-agent/src/prompt.rs`).

## Memory and CPU discipline

This project exists to use far less memory and CPU than TypeScript/Bun OpenCode.
Treat every allocation and dependency as a budget decision:

- One native `ocr` process per invocation. No background daemon, no Node/Bun
  runtime, no per-session child process.
- Idle interactive TUI peak RSS must stay **≤ 50 MiB** as measured by
  `cargo xtask bench-memory` (Linux `/proc` + `wait4` RSS).
- Stream model output and tool output; never buffer unbounded responses. Tool
  output is capped, transcripts are compacted before each model call, and only the
  active session is held in memory.
- Prefer the standard library and small crates. Ask whether a new dependency earns
  its compile time, binary size and resident memory. Avoid extra async runtimes or
  worker threads: `#[tokio::main(flavor = "current_thread")]` is deliberate.
- Redraw the TUI only on input/events; the 200 ms tick exists only for the spinner.
- Do not weaken tests, skip clippy, or raise the 50 MiB ceiling to make a change pass.

## Always-on memory (every agent)

Every agent — including read-only `plan`, `review`, `verify`, `operate` and
`explore` — must use the `memory` tool and receives the memory digest in every
system prompt:

1. Before acting, guessing or asking Cody Reichenbach to repeat context, call
   `memory` with `action=recall` and read the injected
   `<context key="ocr-memory">` digest.
2. Call `memory` with `action=remember` for durable facts, decisions, preferences,
   conventions, progress updates and handoffs. Pin only what must always be in
   context.
3. Never claim something is remembered unless the tool call succeeded.

## Document issues, offhand (every agent)

Every agent — autopilot and read-only alike — records the defects it hits in the
tooling around it, without being asked:

- **`~/rsh_issues.md`** — anything wrong or surprising in `rsh`, the login shell
  `$SHELL` and the shell the `shell` tool runs (`<shell> -c`). Append at the END as
  `## Issue N — <one line>` with the exact command, what you saw, what you expected
  and the workaround.
- **`~/ocr_issues.md`** — anything wrong, surprising or missing in `ocr` itself
  (TUI, CLI, tools, permissions, provider clients, prompt, lifecycle). Newest entry
  at the TOP as `## <date> — <one line>` above a `---` rule.

Write the entry when you hit the problem, never at the end of the task. Read the file
first and extend an existing entry instead of duplicating it; never delete, reorder or
rewrite another agent's entry. Both files live outside the repo on purpose, and both
are writable with `write`/`edit`. Problems in upstream OpenCode go in the `issue` tool
(`<data>/issues.json`, `ocr issues`), not these files. A read-only agent with no write
tool still owns the rule: put the exact entry it would have written in its reply.

The system prompt states the same rule (`## Document the issues you hit`) so it is in
context for every agent on every call.

When working on this repo with OpenCode or `ocr`, persist project rules (including
these language rules) in memory so future sessions never guess them.

## Verification before claiming done

Run these on the current workspace and report real results:

```sh
cargo xtask check            # fmt --check, clippy -D warnings, tests, release build
cargo xtask bench-memory --compare-opencode
```

- All tests must run offline (local mock servers only); no test may require a live
  key or the network.
- Live unauthenticated `ocr models` may be used for manual verification but is not
  a test dependency.
- Evidence from before an edit is stale; re-run checks after every change.
- Never commit API keys, tokens or `auth.json`. Credentials live under the user's
  data directory with mode 0600.

## Project map

- `crates/ocr-config` — paths, layered `opencode.json[.jsonc]` config, permissions,
  agents (autopilot default plus the full lifecycle set), `AGENTS.md` discovery,
  configurable `user_name`.
- `crates/ocr-auth` — OpenCode Console device OAuth, refresh/revoke, API keys,
  0600 atomic credential store, Go usage endpoint.
- `crates/ocr-session` — JSON + JSONL sessions, local titles, token totals, export.
- `crates/ocr-provider` — live Go model catalog, cache/fallback, OpenAI Chat
  Completions, OpenAI Responses, Anthropic Messages and Gemini streaming clients.
- `crates/ocr-memory` — per-project SQLite memory and bounded digest.
- `crates/ocr-lifecycle` — durable lifecycle state machine (Plan → Build → Verify →
  Debug → Review → Release → Operate → Done).
- `crates/ocr-tools` — 11 tools (memory, lifecycle, read, write, edit, bash, glob,
  grep, list, todowrite, webfetch) with allow/ask/deny permissions.
- `crates/ocr-agent` — streaming multi-step tool-calling runtime.
- `crates/ocr-tui` — ratatui chat UI with permission modal and slash commands.
- `crates/ocr-cli` — the `ocr` binary (`run`, `tui`, `auth`, `models`, `sessions`,
  `stats`, `agents`).
- `xtask` — Rust-only build/check/benchmark automation.

## Release conventions

- Version lives in workspace `Cargo.toml`; keep `CHANGELOG.md` current.
- Update `Cargo.lock` in commits and keep CI green (`.github/workflows/ci.yml`).
- Releases are GitHub releases tagged `v<version>` with the Linux x86_64 binary
  attached; docs/parity.md and docs/benchmark.md must reflect shipped behaviour.
- Commit messages should be clear, present tense; push to `main` regularly.
