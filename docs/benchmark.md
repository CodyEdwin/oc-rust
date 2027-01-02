# Memory and CPU benchmark

Measured on 2027-01-02 on the development machine (Arch Linux, x86_64, 7.7 GiB RAM)
with the stripped release binary (`target/release/ocr`, 6.28 MiB) built by
`cargo xtask build --release`. Author: **Cody Reichenbach**.

## Results

| Target | Peak RSS | Idle RSS | CPU time | Wall time | Exit |
| --- | ---: | ---: | ---: | ---: | ---: |
| `ocr tui` (idle interactive TUI, then `/quit`) | **7.6 MiB** | 7.5 MiB | 0.016 s | 1.24 s | 0 |
| `ocr tui` resuming a 240-message session (`ocr_tui_long`) | **8.7 MiB** | 8.6 MiB | 0.019 s | 1.24 s | 0 |
| `ocr --version` | 5.1 MiB | 5.1 MiB | 0.002 s | 0.02 s | 0 |
| `opencode --version` (upstream v2.7.0, Bun/TS) | 91.8 MiB | 91.8 MiB | 0.203 s | 0.71 s | 0 |
| `opencode` TUI sample (isolated empty `HOME`, did not exit on `/quit`) | 104.3 MiB* | — | — | 10.0 s (timeout) | 137* |

\* The interactive OpenCode sample ran in a fresh isolated `HOME` so it would not
touch Cody's real sessions. It reached **104.3 MiB** RSS before the benchmark's
10-second window expired without a clean `/quit` (likely sitting in its first-run
onboarding), so 104.3 MiB is a **lower bound** for that isolated interactive state,
not a completed session measurement. OpenCode's own `--version` command alone
peaks at 91.8 MiB, which is the clean apples-to-apples number for startup.

### What this means

- The complete idle interactive `ocr` TUI uses **7.6 MiB peak / 7.5 MiB idle** — the
  same binary resuming a 240-message session sits at **8.7 MiB peak / 8.6 MiB idle**.
  That is **12× less** than OpenCode's `--version` baseline (91.8 MiB) and about
  **13.7× less** than the observed OpenCode TUI floor (104.3 MiB).
- The budget gate is **≤ 50 MiB** peak RSS for the idle interactive TUI. `ocr` is
  at 15% of that ceiling, leaving headroom for the conversation, tool output and
  memory digest during active sessions.
- Idle CPU cost is tiny: 0.016 CPU-seconds over a 1.24-second run (most of which is
  the deliberate 1.2-second idle window before sending `/quit`). The TUI is
  event-driven with a 200 ms tick used only for the spinner and no background
  daemon or polling goroutines.
- For context, OpenCode users commonly report **300–500 MiB** for active sessions.
  We did **not** reproduce a full live OpenCode session in this benchmark run, so
  treat 300–500 MiB as the reported range, not a measured result here. Against that
  reported range, 7.6 MiB would be roughly **39–66× smaller**. The measured claims
  are 7.6 MiB versus 91.8 MiB startup and 104.3 MiB interactive floor.

## Why `ocr` stays small

- Single native binary; no Bun/Node runtime, browser runtime, embedded JS engine or
  daemon. One `current_thread` Tokio runtime per invocation.
- Release profile uses `opt-level = "z"`, **fat** LTO, one codegen unit, `panic =
  "abort"` and symbol stripping. The profile is tuned for size on purpose: profiling
  `/proc/<pid>/smaps` on an idle session showed the resident set is mostly this
  binary's own text/rodata pages (~4.8 MiB) against only ~520 kB of `[heap]`, so a
  smaller executable lowers idle memory directly (7.51 MB → 6.28 MB brought idle
  RSS from 8.4 to 7.6 MiB).
- Sessions are files on disk (small JSON metadata + append-only JSONL transcript);
  only the active session is loaded.
- Per-project SQLite memory lives outside the workspace and uses one short-lived
  connection per process.
- Tool outputs are capped at 30k characters, glob results at 100 files, directory
  listings at 500 entries and webfetch bodies at 2 MiB.
- Before each model call, the transcript is fitted to a character budget by
  trimming older tool outputs and text first.
- TUI rendering builds wrapped lines only for the active conversation; sidebar
  session/memory summaries are cached, not recomputed while drawing.

## Verbose output does not change the memory budget

`ocr` is verbose by default: full streamed reasoning, full tool inputs and complete
tool outputs (up to the tool's own cap) appear in the TUI and in headless runs, like
an OpenCode session. Those strings are already part of the streamed/persisted
transcript, so showing them does not add background work or a second copy in a
separate UI store. `/verbose off` or `--quiet` only reduces what is displayed.

A live authenticated smoke test with the release binary on `opencode-go/deepseek-v4.1-flash`
showed the full reasoning output (`[thinking] ...`), the mandatory `memory` tool
call with full JSON input, and its complete result while the idle TUI measurement
above remained 8.2 MiB in the separate benchmark run.

## Reproduce

```sh
cargo xtask build --release --jobs 2
cargo xtask bench-memory --compare-opencode
# machine-readable:
cargo xtask bench-memory --compare-opencode --json
```

`xtask bench-memory` (Rust, no Python):

1. Creates a temporary `OCR_HOME` and spawns `ocr tui` on a real pseudo-terminal
   (`openpty`, new session, controlling tty).
2. Waits 1.2 s for initialization, sends `/quit` to the PTY — re-sending it every
   600 ms until the child exits, because a single `/quit` that lands before the TUI
   arms raw mode is swallowed by the tty line discipline — and waits for a clean
   exit (fails the benchmark on non-zero exit or if RSS exceeds the limit).
3. Samples `VmRSS`/`VmHWM` from `/proc/<pid>/status` and reads `ru_maxrss` plus user
   and system CPU time from `wait4(2)`.
4. Measures `ocr --version` the same way and, with `--compare-opencode`, runs
   `opencode --version` and a best-effort isolated OpenCode TUI sample.

The test suite and build checks never require network access; this benchmark also
runs fully offline.
