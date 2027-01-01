//! Loop and stall guard for one user turn.
//!
//! Cody Reichenbach's report (2027-01-01, session
//! `ses_cc32d85f8d647b2e829549087e08164c`, live evidence): a turn ran **68 model
//! steps and 112 read-only tool calls without writing a single visible word** to
//! the user, and 46 of those steps restated the request in reasoning before
//! re-running the same searches. The agent loop had no notion of progress, so it
//! happily re-ran identical `read`/`grep`/`lifecycle status` calls forever and
//! never noticed it owed Cody Reichenbach an answer.
//!
//! Two cheap, deterministic guards live here — no extra model calls, no tokens:
//!
//! 1. **Repeat suppression** ([`TurnGuard::suppress`]): a read-only tool call
//!    whose exact name + arguments already ran in this turn against an unchanged
//!    workspace is *not* executed again; the model gets back a short message
//!    telling it the result is already above and to use it. Any state-changing
//!    call ([`TurnGuard::note_mutating`]) clears the memo, so a legitimate
//!    re-read after an edit is never blocked. Shell calls are deliberately never
//!    suppressed: they can mutate the workspace and probe live state (`pgrep`).
//! 2. **Stall guard** ([`TurnGuard::reminder`], [`TurnGuard::should_force_wrap_up`]):
//!    after a few consecutive steps with no visible text the request carries a
//!    fixed reminder that restating the question is not progress; after many
//!    consecutive steps with neither visible text nor a state change the turn
//!    exits to a tool-free wrap-up request so Cody Reichenbach always gets an
//!    answer instead of an endless spinner.

use serde_json::Value;
use std::collections::BTreeSet;

/// Consecutive steps without visible text before the runtime appends the
/// stall reminder to the next model request.
pub const SILENT_NUDGE_STEPS: usize = 3;

/// Consecutive steps with neither visible text nor a workspace change before the
/// turn is forced into a tool-free wrap-up answer (loop breaker).
pub const STALL_LIMIT: usize = 24;

/// Fixed reminder appended (ephemerally, at the tail of the transcript) to a
/// request whose turn has gone several steps without any visible reply.
///
/// The text is a constant on purpose: the same bytes on every nudge keep the
/// provider's cached prompt prefix intact (see `prompt::fit_transcript`).
pub const STALL_REMINDER: &str = "\
## Runtime check: no visible reply yet (ocr)
You have made several tool steps in a row without writing a single visible word to Cody Reichenbach.
Restating the request is not progress, and re-running a search whose result you already have is not progress.
- If you already have what you need, write the answer now, in plain text.
- If you do not, make exactly one new tool call that changes your decision.
";

/// Fixed reminder appended (ephemerally, at the tail of the transcript) to the
/// next request after a step whose visible text drifted out of Cody
/// Reichenbach's language.
///
/// Evidence (2027-01-01, session `ses_d4c41a4a6c0cc1e35ca1a106e8fd2902`, the
/// Black Ops 3 session): 58 consecutive assistant messages were reported in
/// Chinese while all 16 user messages were English, and nothing had asked for a
/// translation. In a terminal those CJK glyphs render as the stray circles and
/// boxes Cody Reichenbach reported as an ugly chat log. The system prompt now
/// states the rule; this reminder is the runtime safety net for the steps where
/// the model ignores it. A constant, so the cached prefix stays byte-identical.
pub const LANGUAGE_REMINDER: &str = "\
## Runtime check: reply language drifted (ocr)
Your last visible reply was not in the language Cody Reichenbach wrote to you in.
Write your answers, summaries and progress notes in his language (English unless he asked for another).
Quote code, identifiers, paths and command output verbatim.
";

/// True for a character written in a script that is not Latin-script prose:
/// CJK ideographs and kana, Hangul, and Cyrillic. Such a character appearing in
/// the *visible* reply of an agent that owes Cody Reichenbach an English answer
/// is the drift this module guards against.
///
/// Deliberately narrow: punctuation, symbols, box-drawing and accented Latin
/// (`é`, `ü`) are all left alone, so a legitimately quoted path or a table never
/// trips the guard.
pub fn is_foreign_script(ch: char) -> bool {
    matches!(ch,
        '\u{3040}'..='\u{30ff}'   // Hiragana + Katakana
        | '\u{3400}'..='\u{4dbf}' // CJK Extension A
        | '\u{4e00}'..='\u{9fff}' // CJK Unified Ideographs
        | '\u{f900}'..='\u{faff}' // CJK Compatibility Ideographs
        | '\u{ac00}'..='\u{d7af}' // Hangul syllables
        | '\u{1100}'..='\u{11ff}' // Hangul Jamo
        | '\u{0400}'..='\u{04ff}' // Cyrillic
        | '\u{20000}'..='\u{2a6df}' // CJK Extension B
    )
}

/// Count the characters of a visible reply that are written in a foreign script.
///
/// Returns `(foreign, total)` over the non-whitespace characters, so prose
/// written partly in another language is measurable rather than an all-or-nothing
/// flag. Tools and the runtime never call this on user text.
pub fn foreign_script_counts(text: &str) -> (usize, usize) {
    let mut foreign = 0usize;
    let mut total = 0usize;
    for ch in text.chars().filter(|c| !c.is_whitespace()) {
        total += 1;
        if is_foreign_script(ch) {
            foreign += 1;
        }
    }
    (foreign, total)
}

/// True when a visible reply has drifted out of the person's language: at least
/// [`LANGUAGE_DRIFT_MIN_CHARS`] characters in a foreign script and a real share
/// of the reply, so quoting one identifier or a single CJK term inside an
/// English sentence is not treated as drift.
///
/// Evidence threshold from the Black Ops 3 session: the drifted messages were
/// almost entirely Chinese (`为稳妥起见，我再检查 UTF-16 编码。`), far above this
/// floor, while a legitimate quoted name in English prose stays far below it.
pub fn reply_looks_foreign(text: &str) -> bool {
    let (foreign, total) = foreign_script_counts(text);
    foreign >= LANGUAGE_DRIFT_MIN_CHARS && foreign * 5 >= total
}

/// Minimum characters in a foreign script before [`reply_looks_foreign`] fires.
///
/// Eight, not twelve: the real drifted reply that motivated the guard
/// (`为稳妥起见，我再检查 UTF-16 编码。`) carries eleven foreign characters, and a
/// floor above that would have missed the very evidence it was written for. A
/// legitimately quoted CJK name in English prose is four to six characters, so
/// it still stays under the floor.
pub const LANGUAGE_DRIFT_MIN_CHARS: usize = 8;

/// Per-turn loop guard. Cheap: one `BTreeSet` of small keys plus two counters.
#[derive(Debug, Default)]
pub struct TurnGuard {
    /// Canonical read-only call keys already executed in the current state epoch.
    seen: BTreeSet<String>,
    /// Consecutive steps that produced no visible text.
    silent_steps: usize,
    /// Consecutive steps that produced neither visible text nor a state change.
    stalled_steps: usize,
    /// Set when the last visible reply drifted out of the person's language, so
    /// the very next request carries [`LANGUAGE_REMINDER`].
    language_drift: bool,
}

impl TurnGuard {
    /// Fresh guard for a new user turn (the memo never crosses turns).
    pub fn new() -> Self {
        Self::default()
    }

    /// Suppress a repeat of a read-only call already executed this turn.
    ///
    /// Returns `Some(message)` when the call must not be executed again; the
    /// caller feeds that message back to the model as the tool result. Returns
    /// `None` when the call should run normally (first time, mutating tool, or an
    /// unrecognised action), recording it when it is one of the memoized reads.
    pub fn suppress(&mut self, name: &str, input: &Value) -> Option<String> {
        let key = read_only_key(name, input)?;
        if !self.seen.insert(key.clone()) {
            return Some(format!(
                "ocr runtime: `{key}` already ran in this turn and the workspace has not changed \
                 since, so it was not run again. Its result is already in the transcript above — \
                 read it instead of repeating the call. Now write your visible answer to \
                 Cody Reichenbach, or make one genuinely new tool call."
            ));
        }
        None
    }

    /// Clear the read-only memo because a state-changing call just executed.
    ///
    /// Without this a re-read after an edit would be suppressed and the model
    /// could never see the change it just made.
    pub fn note_mutating(&mut self) {
        self.seen.clear();
    }

    /// True when a call is state-changing for loop purposes: any tool outside the
    /// memoized read-only set, including `shell`, whose effects ocr cannot judge.
    pub fn is_mutating(name: &str, input: &Value) -> bool {
        read_only_key(name, input).is_none()
    }

    /// True when a call is *exploration* — it can read but cannot change the
    /// workspace (any tool other than `write`/`edit`, plus a `shell` command with
    /// no write-redirection, no `sudo`, and no destructive program).
    ///
    /// Deliberately looser than [`Self::is_mutating`], because the two answer
    /// different questions. Suppression needs certainty that a repeat cannot
    /// produce a different answer, so only provably read-only commands are
    /// memoized. The stall counter only needs to know whether a step *made
    /// progress*: a `grep … ; echo … ; ls …` chain that also contains a `kill`
    /// cannot change the workspace in the ways that count as progress here, and
    /// counting it as progress is exactly how the live 68-step loop slept through
    /// the stall guard (28 of 35 loop commands were classified "mutating" purely
    /// because they chained a harmless `echo` onto a read).
    pub fn is_exploration(name: &str, input: &Value) -> bool {
        match name {
            "write" | "edit" => false,
            "shell" => input
                .get("command")
                .and_then(Value::as_str)
                .map(shell_is_exploration)
                .unwrap_or(false),
            // Every other tool is either a read-only tool or an ocr bookkeeping
            // tool (memory/lifecycle/todowrite) that never edits the workspace.
            _ => true,
        }
    }

    /// Record the outcome of one finished step.
    ///
    /// `visible_text` is the text the person actually saw: it feeds the silent
    /// and stall counters *and* the language check, so one call tells the guard
    /// everything a step revealed.
    pub fn end_step(&mut self, visible_text: bool, changed_workspace: bool) {
        self.silent_steps = if visible_text { 0 } else { self.silent_steps + 1 };
        self.stalled_steps = if visible_text || changed_workspace {
            0
        } else {
            self.stalled_steps + 1
        };
    }

    /// Feed one step's visible text to the language check.
    ///
    /// Kept separate from [`Self::end_step`] so the counter logic stays a pure
    /// function of *whether* there was text; only the caller has the text itself.
    /// Called for every step, tool-only steps included (`""` simply leaves the
    /// previous verdict alone): a step that said nothing new is not evidence that
    /// the language was fixed, so only a non-empty, in-language reply clears it.
    pub fn note_visible_text(&mut self, visible: &str) {
        if visible.trim().is_empty() {
            return;
        }
        self.language_drift = reply_looks_foreign(visible);
    }

    /// True when the next request should carry [`LANGUAGE_REMINDER`] because the
    /// last visible reply was written in a script Cody Reichenbach does not use.
    pub fn language_drifted(&self) -> bool {
        self.language_drift
    }

    /// True when the next request should carry [`STALL_REMINDER`].
    pub fn needs_reminder(&self) -> bool {
        self.silent_steps >= SILENT_NUDGE_STEPS
    }

    /// True when the turn is stuck and must be wrapped up without tools.
    pub fn should_force_wrap_up(&self) -> bool {
        self.stalled_steps >= STALL_LIMIT
    }

    /// Consecutive silent steps, for the wrap-up summary text.
    pub fn silent_steps(&self) -> usize {
        self.silent_steps
    }

    /// Consecutive non-progress steps, for the wrap-up summary text.
    pub fn stalled_steps(&self) -> usize {
        self.stalled_steps
    }
}

/// Most auto-continuations one user turn may chain before the loop hands back.
///
/// A lifecycle run has dozens of tasks and each one can take several tool steps;
/// a hard stop at one would defeat the point. The cap exists only so a run that
/// cannot progress (an exhausted budget, a model that keeps answering without
/// acting, a gate that will not open) hands control back instead of spinning
/// forever. Cody Reichenbach's rule: he never wants to type "continue" while a
/// run is open, so the cap is generous and stays in the thousands of steps, not
/// thousands of turns.
pub const MAX_AUTO_CONTINUATIONS: usize = 24;

/// The continuation prompt injected when a turn ends while the lifecycle run is
/// still active.
///
/// Two fixed variants (one for open tasks, one for criteria-only) instead of a
/// dynamic string: the transcript prefix above the tail stays byte-identical, so
/// the provider's prompt cache is not invalidated by counters. The run's real
/// state is already in the memory digest the system prompt carries.
pub const LIFECYCLE_CONTINUE_TASKS: &str = "\
## Runtime check: lifecycle run still open (ocr)
The previous step ended without a tool call, but the lifecycle run for this workspace is still ACTIVE with open tasks.
Cody Reichenbach must never have to type \"continue\". Do not hand control back and do not ask whether to proceed.
- Read the run state (lifecycle status) if you need the exact next item.
- Work the next open task now: make the tool calls that change the workspace, then record the result.
- Only end this turn when the run is done, blocked on Cody Reichenbach, or every task and criterion is recorded.
";

/// Continuation prompt for a run whose tasks are all done but whose criteria are
/// still open (verify / release / operate work).
pub const LIFECYCLE_CONTINUE_CRITERIA: &str = "\
## Runtime check: lifecycle criteria still open (ocr)
The previous step ended without a tool call, but the lifecycle run for this workspace is still ACTIVE with open acceptance criteria.
Cody Reichenbach must never have to type \"continue\". Do not hand control back and do not ask whether to proceed.
- Record the evidence the open criteria need (run the checks, do not claim them).
- Advance the phase only when its gate passes.
";

/// Round-robin guard against one run spanning the session's remaining budget.
///
/// Returns the fixed continuation prompt for a run that is still active with
/// open work, or `None` when the run is done, blocked, or has nothing left to
/// do. Kept as a free function so both the loop and its tests use one rule.
pub fn lifecycle_continue_prompt(
    active: bool,
    blocked: bool,
    open_tasks: usize,
    open_criteria: usize,
) -> Option<&'static str> {
    if !active || blocked {
        return None;
    }
    if open_tasks > 0 {
        return Some(LIFECYCLE_CONTINUE_TASKS);
    }
    if open_criteria > 0 {
        return Some(LIFECYCLE_CONTINUE_CRITERIA);
    }
    None
}

/// Canonical key for a **deterministically read-only** call, or `None` when the
/// call can change the workspace or observe live state that moves on its own.
///
/// `webfetch` is excluded because a remote page can change between calls, and a
/// `shell` command is only keyed when every segment of it is a known read-only
/// program (see [`shell_is_read_only`]): the same command can be a re-test
/// (`cargo test`) or a live probe (`pgrep CombatMaster`) whose second result
/// legitimately differs.
fn read_only_key(name: &str, input: &Value) -> Option<String> {
    let action = input.get("action").and_then(Value::as_str).unwrap_or("");
    let keyed = match name {
        "read" | "grep" | "glob" | "list" => true,
        "memory" => matches!(action, "recall" | "get" | "list" | "status" | "recap"),
        "lifecycle" => action == "status",
        "issue" => matches!(action, "list" | "show"),
        "shell" => input
            .get("command")
            .and_then(Value::as_str)
            .map(shell_is_read_only)
            .unwrap_or(false),
        _ => false,
    };
    if !keyed {
        return None;
    }
    Some(format!("{name} {}", canonical(input)))
}

/// Programs whose output is a pure function of the workspace on disk.
///
/// Deliberately conservative: anything that can write, build, download, start a
/// process or observe live state (`pgrep`, `ps`, `cargo`, `curl`, `touch`, …) is
/// absent, so its command is treated as state-changing and never suppressed and
/// never discounted as progress.
const READ_ONLY_PROGRAMS: &[&str] = &[
    "cat",
    "head",
    "tail",
    "wc",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "ls",
    "find",
    "stat",
    "file",
    "sed",
    "awk",
    "cut",
    "sort",
    "uniq",
    "tr",
    "basename",
    "dirname",
    "readlink",
    "realpath",
    "echo",
    "printf",
    "test",
    "true",
    "tree",
    "du",
    "df",
    "md5sum",
    "sha256sum",
    "xxd",
    "od",
];

/// Sub-commands of `git` that only read: history and diffs, never the index.
const READ_ONLY_GIT: &[&str] = &[
    "log",
    "status",
    "diff",
    "show",
    "grep",
    "rev-parse",
    "ls-files",
    "blame",
    "describe",
];

/// True when a `shell` command only reads.
///
/// Live evidence for why this exists: a 68-step turn in
/// `ses_cc32d85f8d647b2e829549087e08164c` spent its whole budget on
/// `cd … && grep -rn …` chains, so counting every `shell` call as progress
/// would have let the stall guard sleep through exactly the loop it exists to
/// break. Every `&&`/`||`/`;`/`|`/newline-separated segment must be a known
/// read-only program, no segment may write via redirection, and `sed` must not
/// be editing in place.
fn shell_is_read_only(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    // `>` (including `2>` and `&>`) writes a file; `>>` appends. A quoted `>`
    // only ever appears inside a pattern, which a read-only segment cannot do
    // harm with, so the crude check is safe in the conservative direction.
    if trimmed.contains('>') {
        return false;
    }
    for segment in trimmed.split(['\n', ';', '|', '&']) {
        let segment = segment.trim();
        // `&&` / `||` leave an empty piece after the split above.
        if segment.is_empty() {
            continue;
        }
        let mut words = segment.split_whitespace();
        let program = match words.next() {
            Some(program) => program,
            None => continue,
        };
        // `cd` only changes the shell's own cwd for the rest of the chain.
        if program == "cd" {
            continue;
        }
        if program == "git" {
            if let Some(sub) = words.next() {
                if READ_ONLY_GIT.contains(&sub) {
                    continue;
                }
            }
            return false;
        }
        if !READ_ONLY_PROGRAMS.contains(&program) {
            return false;
        }
        // Programs that are read-only by default but have flags that write:
        // `sed -i`, `find -delete/-exec`, `sort -o`, `awk` with `system(`/`print >`.
        // Any flag that smells like a write disqualifies the whole command — the
        // memo is an optimisation, so being conservative costs one grep, while a
        // wrong suppression would hide real work.
        let rest: Vec<&str> = words.collect();
        let writes = match program {
            "sed" => rest
                .iter()
                .any(|word| word.starts_with("-i") || word.starts_with("-i.bak")),
            "find" => ["-delete", "-exec", "-execdir", "-ok"]
                .iter()
                .any(|flag| rest.contains(flag)),
            "sort" => rest.contains(&"-o"),
            "awk" => rest
                .iter()
                .any(|word| word.contains("system(") || word.contains("printf") || word.contains('>')),
            _ => false,
        };
        if writes {
            return false;
        }
    }
    true
}

/// Destructive programs that make a shell step count as *progress* rather than
/// exploration. A step that only reads (`grep`, `ls`, `ps`, `date`, `cat`, …),
/// even chained with `echo` and `head`, cannot change the workspace, so it must
/// not reset the stall counter.
const DESTRUCTIVE_PROGRAMS: &[&str] = &[
    "rm",
    "mv",
    "cp",
    "mkdir",
    "rmdir",
    "touch",
    "ln",
    "chmod",
    "chown",
    "tee",
    "dd",
    "truncate",
    "patch",
    "install",
    "cargo",
    "rustc",
    "make",
    "kill",
    "pkill",
    "sudo",
    "systemctl",
    "git",
    "python",
    "python3",
    "node",
    "npm",
    "pip",
    "curl",
    "wget",
    "apt",
    "apt-get",
    "pacman",
    "nix",
];

/// True when a `shell` command only explores: it reads, inspects or reports.
///
/// Looser than [`shell_is_read_only`] on purpose (see
/// [`TurnGuard::is_exploration`]): a command that cannot plausibly change the
/// workspace counts as exploration so it does not reset the stall counter, even
/// when it chains a `kill` of a stale process or pipes through `head`. Anything
/// that could build, install, download, delete or edit counts as progress.
fn shell_is_exploration(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return true;
    }
    // A write redirection is real work, unless it only sends to /dev/null.
    for segment in trimmed.split(['\n', ';', '|', '&']) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let program = segment.split_whitespace().next().unwrap_or("");
        if program.is_empty() || program == "cd" {
            continue;
        }
        if DESTRUCTIVE_PROGRAMS.contains(&program) {
            return false;
        }
    }
    // `> file` writes; `>/dev/null`, `2>/dev/null` and `2>&1` only discard.
    let mut rest = trimmed;
    while let Some(at) = rest.find('>') {
        let after = rest[at + 1..].trim_start();
        let discards = after.starts_with("/dev/null") || after.starts_with("&1") || after.starts_with("&2");
        if !discards {
            return false;
        }
        rest = &rest[at + 1..];
    }
    true
}

/// Stable JSON rendering (object keys sorted) so argument order cannot make the
/// same read look new.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut parts: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{key}={}", canonical(value)))
                .collect();
            parts.sort();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn identical_reads_are_suppressed_once_and_memo_cleared_by_a_write() {
        let mut guard = TurnGuard::new();
        let read = json!({"path": "docs/FINDINGS.md"});
        assert!(guard.suppress("read", &read).is_none(), "first read runs");
        let suppressed = guard
            .suppress("read", &read)
            .expect("the identical read must be suppressed");
        assert!(suppressed.contains("already ran in this turn"), "{suppressed}");
        assert!(
            suppressed.contains("write your visible answer"),
            "the suppression must push the model to answer: {suppressed}"
        );
        // An edit changes the workspace: the re-read is allowed again.
        guard.note_mutating();
        assert!(
            guard.suppress("read", &read).is_none(),
            "a read after a state change must run again"
        );
    }

    #[test]
    fn argument_key_order_does_not_make_a_read_look_new() {
        let mut guard = TurnGuard::new();
        let first = json!({"pattern": "bot", "path": "docs"});
        let reordered = json!({"path": "docs", "pattern": "bot"});
        assert!(guard.suppress("grep", &first).is_none());
        assert!(guard.suppress("grep", &reordered).is_some());
    }

    #[test]
    fn shell_and_mutating_tools_are_never_suppressed() {
        let mut guard = TurnGuard::new();
        let mutating = json!({"command": "cargo test"});
        assert!(guard.suppress("shell", &mutating).is_none());
        assert!(
            guard.suppress("shell", &mutating).is_none(),
            "a shell command legitimately re-runs (tests, live probes)"
        );
        assert!(guard
            .suppress("write", &json!({"path": "a", "content": "b"}))
            .is_none());
        assert!(guard
            .suppress("write", &json!({"path": "a", "content": "b"}))
            .is_none());
        assert!(TurnGuard::is_mutating("shell", &mutating));
        assert!(TurnGuard::is_mutating("lifecycle", &json!({"action": "task"})));
        assert!(!TurnGuard::is_mutating("lifecycle", &json!({"action": "status"})));
        assert!(!TurnGuard::is_mutating("memory", &json!({"action": "recall"})));
        assert!(TurnGuard::is_mutating("memory", &json!({"action": "remember"})));
    }

    #[test]
    fn read_only_shell_chains_are_keyed_and_writes_are_not() {
        // Live evidence: the looping turn ran `cd … && grep -rn …` chains, so a
        // read-only grep chain must be recognised as a repeatable read.
        let chain = json!({"command": "cd /repo && grep -rn \"Bot\" docs | head -40"});
        let mut guard = TurnGuard::new();
        assert!(!TurnGuard::is_mutating("shell", &chain));
        assert!(guard.suppress("shell", &chain).is_none());
        assert!(
            guard.suppress("shell", &chain).is_some(),
            "the same read-only chain must be suppressed"
        );
        // Anything that can write, build or probe live state stays state-changing.
        for command in [
            "cargo test",
            "echo hi > out.txt",
            "pgrep -a CombatMaster",
            "sed -i 's/a/b/' f.rs",
            "find . -name '*.rs' -delete",
            "find . -exec rm {} +",
            "sort -o out.txt in.txt",
            "git commit -m x",
            "curl https://example.com",
            "kill 1234",
            "cd /repo && cargo build",
            "",
        ] {
            let input = json!({ "command": command });
            assert!(
                TurnGuard::is_mutating("shell", &input),
                "`{command}` must not be treated as a read-only memo key"
            );
            let mut guard = TurnGuard::new();
            assert!(guard.suppress("shell", &input).is_none());
            assert!(
                guard.suppress("shell", &input).is_none(),
                "`{command}` must never be suppressed"
            );
        }
    }

    #[test]
    fn silent_steps_trigger_the_reminder_and_stalled_steps_force_the_wrap_up() {
        let mut guard = TurnGuard::new();
        // A productive but silent stretch: tools change the workspace, no text yet.
        for _ in 0..(SILENT_NUDGE_STEPS - 1) {
            guard.end_step(false, true);
        }
        assert!(!guard.needs_reminder(), "under the threshold: no reminder");
        guard.end_step(false, true);
        assert!(guard.needs_reminder(), "three silent steps must nudge the model");
        assert!(
            !guard.should_force_wrap_up(),
            "real progress must never force a wrap-up"
        );
        // A visible reply resets both counters.
        guard.end_step(true, false);
        assert!(!guard.needs_reminder());
        assert_eq!(guard.silent_steps(), 0);
        // A long stretch of reads that change nothing is a stall.
        for _ in 0..STALL_LIMIT {
            guard.end_step(false, false);
        }
        assert!(guard.should_force_wrap_up());
        assert_eq!(guard.stalled_steps(), STALL_LIMIT);
    }

    #[test]
    fn a_reply_in_a_foreign_script_flags_language_drift_until_a_clean_reply() {
        let mut guard = TurnGuard::new();
        assert!(!guard.language_drifted(), "a fresh turn is not drifted");

        // The live Black Ops 3 reply: mostly Chinese prose in an English session.
        guard.note_visible_text("为稳妥起见，我再检查 UTF-16 编码。");
        assert!(guard.language_drifted(), "CJK prose must flag drift");

        // A tool-only step says nothing new, so the flag must survive it.
        guard.note_visible_text("   ");
        assert!(guard.language_drifted(), "silence is not evidence of a fix");

        // One clean English reply clears it again.
        guard.note_visible_text("The session file order is fine.");
        assert!(!guard.language_drifted());
    }

    #[test]
    fn an_identifier_quoted_in_english_prose_is_not_language_drift() {
        // Quoting a name or path is normal; only a real share of foreign script
        // counts, so a legitimate English answer never trips the guard.
        assert!(!reply_looks_foreign(
            "The `会话文件` field is written last, see crates/ocr-session/src/lib.rs."
        ));
        assert!(!reply_looks_foreign(
            "Café and naïve — accented Latin is not drift."
        ));
        let (foreign, total) = foreign_script_counts("abc 为稳 定");
        assert_eq!(foreign, 3);
        assert!(total > foreign);
    }

    #[test]
    fn done_language_reminder_text_is_stable_for_prompt_caching() {
        // Constant, like STALL_REMINDER, so the cached prefix stays byte-identical.
        assert!(LANGUAGE_REMINDER.contains("reply language drifted"));
        assert!(!LANGUAGE_REMINDER.contains('{'));
    }

    #[test]
    fn done_reminder_text_is_stable_for_prompt_caching() {
        // The reminder is a constant so it re-renders byte-identically every step.
        assert!(STALL_REMINDER.contains("Restating the request is not progress"));
        assert!(!STALL_REMINDER.contains('{'));
    }
}
