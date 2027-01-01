//! Durable lifecycle workflow for the built-in autopilot agent.
//!
//! A run moves through `Plan -> Build -> Verify -> Debug -> Review -> Release
//! -> Operate -> Done`, with gated forward moves and reasoned backward moves.
//! State lives under `<workspace>/.ocr/lifecycle/`: `current` names the active
//! run and `runs/<id>/state.json` stores its full state. Every transition is
//! written atomically so a crash cannot leave a half-written run.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Lifecycle phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Inspect and plan.
    Plan,
    /// Implement tasks.
    Build,
    /// Run checks and record evidence.
    Verify,
    /// Diagnose failures.
    Debug,
    /// Read-only review.
    Review,
    /// Finalize and publish.
    Release,
    /// Confirm the shipped result.
    Operate,
    /// Run finished.
    Done,
}

impl std::fmt::Display for Phase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Phase {
    /// Lowercase name used in actions and output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Build => "build",
            Self::Verify => "verify",
            Self::Debug => "debug",
            Self::Review => "review",
            Self::Release => "release",
            Self::Operate => "operate",
            Self::Done => "done",
        }
    }
}

/// Errors from invalid lifecycle actions.
#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    /// I/O failure reading/writing lifecycle state.
    #[error("lifecycle storage error at {path}: {source}")]
    Storage {
        /// Path involved.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Action or field was invalid for the current state.
    #[error("{0}")]
    Invalid(String),
}

/// A task in the run.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Task {
    /// Stable id (`t1`, `t2`, ...).
    pub id: String,
    /// Short title.
    pub title: String,
    /// Optional detail or skip reason.
    #[serde(default)]
    pub detail: String,
    /// `todo`, `doing`, `done` or `skipped`.
    pub status: String,
}

/// An objectively checkable acceptance criterion.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Criterion {
    /// Stable id (`c1`, `c2`, ...).
    pub id: String,
    /// Criterion text.
    pub text: String,
    /// `open` or `met`.
    pub status: String,
    /// Evidence reference when met.
    #[serde(default)]
    pub evidence: String,
}

/// Recorded check, review or release evidence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Evidence {
    /// Stable id (`e1`, ...).
    pub id: String,
    /// Check name, for example `test` or `lint`.
    pub name: String,
    /// `command`, `check`, `manual`, `review` or `release`.
    pub kind: String,
    /// `pass` or `fail`.
    pub status: String,
    /// Exact command run, when applicable.
    #[serde(default)]
    pub command: Option<String>,
    /// Exit code, when applicable.
    #[serde(default)]
    pub exit_code: Option<i64>,
    /// Observed outcome summary.
    #[serde(default)]
    pub summary: String,
    /// Unix timestamp in seconds.
    pub at: i64,
}

/// A recorded decision.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Decision {
    /// Stable id.
    pub id: String,
    /// Decision title.
    pub title: String,
    /// Chosen option.
    pub choice: String,
    /// Why it was chosen.
    #[serde(default)]
    pub rationale: String,
}

/// A review finding.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Finding {
    /// Stable id (`f1`, ...).
    pub id: String,
    /// Short title.
    pub title: String,
    /// `blocker`, `major`, `minor` or `nit`.
    pub severity: String,
    /// `open`, `resolved` or `accepted`.
    pub status: String,
    /// File:line and explanation.
    #[serde(default)]
    pub detail: String,
}

/// Root cause recorded during Debug.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RootCause {
    /// Root cause summary.
    pub summary: String,
    /// Exact reproduction command or failing test.
    pub reproduction: String,
    /// What Build should change, including a regression test.
    pub fix_plan: String,
}

/// Full state of one lifecycle run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunState {
    /// Run id (`lc-<timestamp>-<pid>`).
    pub id: String,
    /// User goal.
    pub goal: String,
    /// Short title.
    pub title: String,
    /// `implemented`, `released` or `operated`.
    pub target: String,
    /// Autonomy mode (`autopilot` in this implementation).
    pub autonomy: String,
    /// `active`, `blocked` or `done`.
    pub status: String,
    /// Current phase.
    pub phase: Phase,
    /// Creation timestamp (Unix seconds).
    pub created_at: i64,
    /// Last update timestamp (Unix seconds).
    pub updated_at: i64,
    /// Problem, users, constraints and non-goals.
    #[serde(default)]
    pub brief: Option<String>,
    /// Approach, risks and test strategy.
    #[serde(default)]
    pub summary: Option<String>,
    /// Acceptance criteria.
    #[serde(default)]
    pub criteria: Vec<Criterion>,
    /// Ordered tasks.
    #[serde(default)]
    pub tasks: Vec<Task>,
    /// Recorded evidence.
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    /// Decisions.
    #[serde(default)]
    pub decisions: Vec<Decision>,
    /// Findings.
    #[serde(default)]
    pub findings: Vec<Finding>,
    /// Latest root cause.
    #[serde(default)]
    pub root_cause: Option<RootCause>,
    /// Reason the run is blocked.
    #[serde(default)]
    pub blocked_reason: Option<String>,
}

impl RunState {
    /// Number of incomplete tasks.
    pub fn open_tasks(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.status != "done" && t.status != "skipped")
            .count()
    }

    /// Number of open criteria.
    pub fn open_criteria(&self) -> usize {
        self.criteria.iter().filter(|c| c.status != "met").count()
    }

    /// Open blocker or major findings.
    pub fn blocking_findings(&self) -> usize {
        self.findings
            .iter()
            .filter(|f| f.status == "open" && matches!(f.severity.as_str(), "blocker" | "major"))
            .count()
    }

    /// Index of the latest evidence record for a check name.
    ///
    /// The gate needs the *position* (not just the record) so it can tell whether a
    /// later passing record supersedes an earlier failure: evidence is append-only, so
    /// everything after this index is newer.
    fn latest_evidence_index(&self, name: &str) -> Option<usize> {
        self.evidence.iter().rposition(|e| e.name == name)
    }

    /// Every distinct check name that has evidence recorded, in first-seen order.
    ///
    /// Used by the Verify gate, which judges each check by its latest record
    /// instead of by every record that ever happened.
    fn check_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for item in &self.evidence {
            if !names.contains(&item.name.as_str()) {
                names.push(item.name.as_str());
            }
        }
        names
    }

    /// Human-readable status block returned to the model or CLI.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "Lifecycle run {} — {}\nGoal: {}\nPhase: {} · Status: {}\nTarget: {} · Autonomy: {}\n",
            self.id,
            self.title,
            self.goal,
            self.phase.as_str(),
            self.status,
            self.target,
            self.autonomy
        ));
        if self.tasks.is_empty() {
            out.push_str("Tasks: none\n");
        } else {
            out.push_str(&format!(
                "Tasks ({}/{} done):\n",
                self.tasks.len() - self.open_tasks(),
                self.tasks.len()
            ));
            for task in &self.tasks {
                out.push_str(&format!("- {} [{}] {}", task.id, task.status, task.title));
                if !task.detail.is_empty() {
                    out.push_str(&format!(" — {}", task.detail));
                }
                out.push('\n');
            }
        }
        if !self.criteria.is_empty() {
            out.push_str(&format!(
                "Criteria ({}/{} met):\n",
                self.criteria.len() - self.open_criteria(),
                self.criteria.len()
            ));
            for criterion in &self.criteria {
                out.push_str(&format!(
                    "- {} [{}] {}",
                    criterion.id, criterion.status, criterion.text
                ));
                if !criterion.evidence.is_empty() {
                    out.push_str(&format!(" (evidence: {})", criterion.evidence));
                }
                out.push('\n');
            }
        }
        if !self.evidence.is_empty() {
            out.push_str(&format!("Evidence: {}\n", self.evidence.len()));
            if let Some(last) = self.evidence.last() {
                out.push_str(&format!(
                    "- latest {} [{}] {}",
                    last.name, last.status, last.summary
                ));
                out.push('\n');
            }
        }
        if !self.findings.is_empty() {
            out.push_str(&format!(
                "Findings: {} open, {} blocking\n",
                self.findings.iter().filter(|f| f.status == "open").count(),
                self.blocking_findings()
            ));
        }
        if let Some(reason) = &self.blocked_reason {
            out.push_str(&format!("Blocked: {reason}\n"));
        }
        out
    }
}

/// Input for adding tasks in `action=plan`.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum TaskInput {
    /// Task with just a title.
    Title(String),
    /// Task with title and optional detail.
    Full {
        /// Title.
        title: String,
        /// Optional detail.
        #[serde(default)]
        detail: Option<String>,
    },
}

impl TaskInput {
    fn into_parts(self) -> (String, String) {
        match self {
            Self::Title(title) => (title, String::new()),
            Self::Full { title, detail } => (title, detail.unwrap_or_default()),
        }
    }
}

/// Action request, mirroring the lifecycle tool's JSON schema.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct LifecycleRequest {
    /// Action name.
    pub action: String,
    /// Start: goal.
    pub goal: Option<String>,
    /// Start/task/decision: title.
    pub title: Option<String>,
    /// Start: target (`implemented`, `released`, `operated`).
    pub target: Option<String>,
    /// Start: autonomy mode.
    pub autonomy: Option<String>,
    /// Plan: brief.
    pub brief: Option<String>,
    /// Plan/evidence/root_cause: summary.
    pub summary: Option<String>,
    /// Plan: acceptance criteria.
    pub criteria: Vec<String>,
    /// Plan: tasks.
    pub tasks: Vec<TaskInput>,
    /// Plan: replace lists.
    pub replace: bool,
    /// Item id for task/criterion/finding.
    pub id: Option<String>,
    /// Item status.
    pub status: Option<String>,
    /// Task/finding detail or skip reason.
    pub detail: Option<String>,
    /// Criterion text.
    pub text: Option<String>,
    /// Criterion evidence reference / evidence name.
    pub evidence: Option<String>,
    /// Evidence name.
    pub name: Option<String>,
    /// Evidence kind.
    pub kind: Option<String>,
    /// Evidence command.
    pub command: Option<String>,
    /// Evidence exit code.
    pub exit_code: Option<i64>,
    /// Finding severity.
    pub severity: Option<String>,
    /// Decision choice.
    pub choice: Option<String>,
    /// Decision rationale.
    pub rationale: Option<String>,
    /// Root cause reproduction.
    pub reproduction: Option<String>,
    /// Root cause fix plan.
    pub fix_plan: Option<String>,
    /// Advance/block reason.
    pub reason: Option<String>,
    /// Explicit advance target.
    pub to: Option<String>,
}

/// Lifecycle storage rooted at `<workspace>/.ocr/lifecycle`.
///
/// Earlier builds wrote the same layout under `.opencode/lifecycle`; that
/// directory is kept as a legacy read path so old runs stay visible to
/// `lifecycle status` at startup (Cody Reichenbach's report, 2027-01-01,
/// ~/ocr_issues.md).
#[derive(Clone, Debug)]
pub struct Lifecycle {
    root: PathBuf,
    /// Legacy root read in addition to `root` when the live one has no run.
    legacy_root: PathBuf,
    /// Workspace the state belongs to; used to keep `.ocr/` out of git.
    workspace: PathBuf,
}

impl Lifecycle {
    /// Open lifecycle storage for a workspace.
    pub fn new(workspace: &Path) -> Self {
        Self {
            root: workspace.join(".ocr/lifecycle"),
            legacy_root: workspace.join(".opencode/lifecycle"),
            workspace: workspace.to_path_buf(),
        }
    }

    /// Root directory containing `current` and `runs/`.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path of the current-run pointer.
    fn current_file(&self) -> PathBuf {
        self.root.join("current")
    }

    /// Directory for a run id.
    fn run_dir(&self, id: &str) -> PathBuf {
        self.root.join("runs").join(id)
    }

    /// Path of a run's state file.
    pub fn state_file(&self, id: &str) -> PathBuf {
        self.run_dir(id).join("state.json")
    }

    /// Load the current run, if one exists.
    ///
    /// The live root (`.ocr/lifecycle`) wins; when it has no `current` pointer
    /// the legacy `.opencode/lifecycle` root is consulted so runs written by an
    /// earlier build stay visible instead of "No lifecycle run in this workspace".
    pub fn current(&self) -> Result<Option<RunState>, LifecycleError> {
        for root in self.roots() {
            if let Some(state) = Self::current_in(root)? {
                return Ok(Some(state));
            }
        }
        Ok(None)
    }

    /// Roots searched for runs: the live one first, then the legacy one.
    fn roots(&self) -> Vec<&PathBuf> {
        vec![&self.root, &self.legacy_root]
    }

    /// Load `current` from one lifecycle root.
    fn current_in(root: &Path) -> Result<Option<RunState>, LifecycleError> {
        let pointer = root.join("current");
        let current = match fs::read_to_string(&pointer) {
            Ok(text) => text.trim().to_string(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(LifecycleError::Storage {
                    path: pointer,
                    source,
                })
            }
        };
        if current.is_empty() {
            return Ok(None);
        }
        let path = root.join("runs").join(&current).join("state.json");
        let text = fs::read_to_string(&path).map_err(|source| LifecycleError::Storage {
            path: path.clone(),
            source,
        })?;
        let state = serde_json::from_str(&text).map_err(|e| {
            LifecycleError::Invalid(format!("invalid lifecycle state {}: {e}", path.display()))
        })?;
        Ok(Some(state))
    }

    /// Every finished or in-flight run found in either root, newest first.
    ///
    /// Used by `status` when there is no `current` pointer (a run that finished
    /// in a legacy directory, or runs kept after the pointer was cleared) so old
    /// work is reported instead of an empty workspace.
    pub fn runs(&self) -> Vec<RunState> {
        let mut found: Vec<RunState> = Vec::new();
        for root in self.roots() {
            let runs_dir = root.join("runs");
            let Ok(entries) = fs::read_dir(&runs_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path().join("state.json");
                if let Ok(text) = fs::read_to_string(&path) {
                    if let Ok(state) = serde_json::from_str::<RunState>(&text) {
                        if !found.iter().any(|existing| existing.id == state.id) {
                            found.push(state);
                        }
                    }
                }
            }
        }
        found.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        found
    }

    /// Persist a run as current using atomic writes.
    fn save(&self, state: &mut RunState) -> Result<(), LifecycleError> {
        state.updated_at = Utc::now().timestamp();
        let dir = self.run_dir(&state.id);
        fs::create_dir_all(&dir).map_err(|source| LifecycleError::Storage {
            path: dir.clone(),
            source,
        })?;
        // `.ocr/` is per-workspace agent state, not source. Make sure a git repo
        // does not sweep it into a commit with `git add -A`
        // (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 6).
        self.ensure_gitignored();
        let state_path = self.state_file(&state.id);
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| LifecycleError::Invalid(format!("serialize lifecycle state: {e}")))?;
        write_atomic(&state_path, &json)?;
        write_atomic(&self.current_file(), format!("{}\n", state.id).as_bytes())?;
        Ok(())
    }

    /// Add `/.ocr/` to the workspace `.gitignore` when the workspace is a git repo.
    ///
    /// Best effort and idempotent: a non-repo workspace, an unwritable `.gitignore`
    /// or an existing rule never fails the lifecycle write. Skips when a rule for
    /// `.ocr` already exists in any common spelling, so repeated runs do not append
    /// duplicates.
    fn ensure_gitignored(&self) {
        let git_dir = self.workspace.join(".git");
        if !git_dir.exists() {
            return;
        }
        let ignore_path = self.workspace.join(".gitignore");
        let existing = fs::read_to_string(&ignore_path).unwrap_or_default();
        let already = existing.lines().any(|line| {
            let line = line.trim().trim_end_matches('/');
            line == ".ocr" || line == "/.ocr" || line == ".ocr/"
        });
        if already {
            return;
        }
        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        if !updated.is_empty() {
            updated.push('\n');
        }
        updated.push_str("# Local ocr agent state (not source)\n.ocr/\n");
        let _ = fs::write(&ignore_path, updated);
    }

    /// Status text when no run is current.
    ///
    /// Runs left in `.opencode/lifecycle/runs` (or a runs dir whose `current`
    /// pointer is gone) are listed instead of claiming the workspace has no
    /// lifecycle history, so finished work stays discoverable at startup.
    fn status_without_current(&self) -> String {
        let runs = self.runs();
        if runs.is_empty() {
            return "No lifecycle run in this workspace. Call lifecycle with action=start and a goal."
                .to_string();
        }
        let mut out = format!(
            "No current lifecycle run; {} finished run(s) found:\n",
            runs.len()
        );
        for state in runs.iter().take(8) {
            out.push_str(&format!(
                "- {} — {} | phase={} status={} target={}\n",
                state.id,
                state.title,
                state.phase.as_str(),
                state.status,
                state.target
            ));
        }
        out.push_str("Call lifecycle with action=start and a goal to begin a new run.");
        out
    }

    /// Apply one action, returning a human-readable result.
    pub fn apply(&self, req: LifecycleRequest) -> Result<String, LifecycleError> {
        let action = req.action.trim().to_lowercase();
        match action.as_str() {
            "status" => match self.current()? {
                Some(state) => Ok(state.render()),
                None => Ok(self.status_without_current()),
            },
            "start" => self.start(req),
            _ => {
                let mut state = self.current()?.ok_or_else(|| {
                    LifecycleError::Invalid("no lifecycle run; call action=start first".into())
                })?;
                if state.status == "done" && action != "status" {
                    return Err(LifecycleError::Invalid(
                        "the current lifecycle run is done; start a new run with action=start".into(),
                    ));
                }
                let message = match action.as_str() {
                    "plan" => self.plan(&mut state, req)?,
                    "task" => self.task(&mut state, req)?,
                    "criterion" => self.criterion(&mut state, req)?,
                    "evidence" => self.evidence(&mut state, req)?,
                    "decision" => self.decision(&mut state, req)?,
                    "root_cause" => self.root_cause(&mut state, req)?,
                    "finding" => self.finding(&mut state, req)?,
                    "advance" => self.advance(&mut state, req)?,
                    "block" => {
                        let reason = non_empty(req.reason.as_deref(), "block requires a reason")?;
                        state.status = "blocked".into();
                        state.blocked_reason = Some(reason.to_string());
                        format!("Run blocked: {reason}\n{}", state.render())
                    }
                    other => {
                        return Err(LifecycleError::Invalid(format!(
                            "unknown lifecycle action `{other}`; use start, status, plan, task, criterion, evidence, decision, root_cause, finding, advance or block"
                        )))
                    }
                };
                self.save(&mut state)?;
                Ok(message)
            }
        }
    }

    fn start(&self, req: LifecycleRequest) -> Result<String, LifecycleError> {
        let goal = non_empty(req.goal.as_deref(), "start requires a goal")?;
        let target = req.target.as_deref().unwrap_or("released").to_lowercase();
        if !matches!(target.as_str(), "implemented" | "released" | "operated") {
            return Err(LifecycleError::Invalid(
                "target must be implemented, released or operated".into(),
            ));
        }
        let now = Utc::now();
        let mut state = RunState {
            id: format!("lc-{}-{}", now.format("%Y%m%d%H%M%S"), std::process::id()),
            goal: goal.to_string(),
            title: req
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "Lifecycle run".into()),
            target,
            autonomy: req
                .autonomy
                .clone()
                .filter(|a| !a.trim().is_empty())
                .unwrap_or_else(|| "autopilot".into()),
            status: "active".into(),
            phase: Phase::Plan,
            created_at: now.timestamp(),
            updated_at: now.timestamp(),
            brief: None,
            summary: None,
            criteria: Vec::new(),
            tasks: Vec::new(),
            evidence: Vec::new(),
            decisions: Vec::new(),
            findings: Vec::new(),
            root_cause: None,
            blocked_reason: None,
        };
        self.save(&mut state)?;
        Ok(format!("Started lifecycle run {}\n{}", state.id, state.render()))
    }

    fn plan(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        if !matches!(state.phase, Phase::Plan) && !req.replace {
            return Err(LifecycleError::Invalid(format!(
                "plan can only be recorded in the Plan phase (current: {})",
                state.phase.as_str()
            )));
        }
        if let Some(brief) = req.brief.filter(|v| !v.trim().is_empty()) {
            state.brief = Some(brief);
        }
        if let Some(summary) = req.summary.filter(|v| !v.trim().is_empty()) {
            state.summary = Some(summary);
        }
        if req.replace {
            // `replace=true` must be a *replacement*, never a silent deletion. The
            // BO3 run (`lc-20270101182117-160668`) sent `plan(replace=true, brief=…,
            // summary=…)` with no `tasks[]` and lost 8 recorded tasks, six of them
            // already `done`, with only "Plan updated." as warning
            // (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
            //
            // So each list is only cleared when the same call supplies its
            // replacement; otherwise the call is refused and nothing is written.
            if req.tasks.is_empty() && !state.tasks.is_empty() {
                return Err(LifecycleError::Invalid(format!(
                    "replace=true would drop {} existing task(s) without replacing them; \
                     pass tasks[] with the full list, or omit replace to append to what is there",
                    state.tasks.len()
                )));
            }
            if req.criteria.is_empty() && !state.criteria.is_empty() {
                return Err(LifecycleError::Invalid(format!(
                    "replace=true would drop {} existing acceptance criteria without replacing \
                     them; pass criteria[] with the full list, or omit replace to append",
                    state.criteria.len()
                )));
            }
        }
        // Dropped counts are reported back so a replacement is visible in the reply
        // instead of being inferred from the rendered state.
        let mut dropped = 0usize;
        if req.replace {
            dropped = state.criteria.len() + state.tasks.len();
            state.criteria.clear();
            state.tasks.clear();
        }
        for text in req.criteria {
            let text = text.trim().to_string();
            if text.is_empty() {
                continue;
            }
            let id = format!("c{}", state.criteria.len() + 1);
            state.criteria.push(Criterion {
                id,
                text,
                status: "open".into(),
                evidence: String::new(),
            });
        }
        for input in req.tasks {
            let (title, detail) = input.into_parts();
            if title.trim().is_empty() {
                continue;
            }
            let id = format!("t{}", state.tasks.len() + 1);
            state.tasks.push(Task {
                id,
                title: title.trim().to_string(),
                detail,
                status: "todo".into(),
            });
        }
        let removed = if req.replace && dropped > 0 {
            format!("Replaced {dropped} existing item(s).\n")
        } else {
            String::new()
        };
        Ok(format!("Plan updated.\n{removed}{}", state.render()))
    }

    fn task(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        if let Some(id) = req.id.as_deref() {
            let task = state
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| LifecycleError::Invalid(format!("unknown task id `{id}`")))?;
            if let Some(title) = req.title.filter(|v| !v.trim().is_empty()) {
                task.title = title;
            }
            if let Some(detail) = req.detail {
                task.detail = detail;
            }
            if let Some(status) = req.status {
                let status = status.to_lowercase();
                if !matches!(status.as_str(), "todo" | "doing" | "done" | "skipped") {
                    return Err(LifecycleError::Invalid(
                        "task status must be todo, doing, done or skipped".into(),
                    ));
                }
                if status == "skipped" && task.detail.trim().is_empty() {
                    return Err(LifecycleError::Invalid(
                        "skipping a task requires a reason in detail".into(),
                    ));
                }
                if status == "done" && task.detail.trim().is_empty() {
                    task.detail = "Completed and verified".into();
                }
                task.status = status;
            }
            let rendered = format!("- {} [{}] {} — {}", task.id, task.status, task.title, task.detail);
            return Ok(format!("Task updated: {rendered}\n{}", state.render()));
        }
        let title = non_empty(
            req.title.as_deref(),
            "task requires id (to update) or title (to add)",
        )?;
        let id = format!("t{}", state.tasks.len() + 1);
        let task = Task {
            id,
            title: title.to_string(),
            detail: req.detail.unwrap_or_default(),
            status: "todo".into(),
        };
        state.tasks.push(task);
        Ok(format!("Task added.\n{}", state.render()))
    }

    fn criterion(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        if let Some(id) = req.id.as_deref() {
            let criterion = state
                .criteria
                .iter_mut()
                .find(|c| c.id == id)
                .ok_or_else(|| LifecycleError::Invalid(format!("unknown criterion id `{id}`")))?;
            if let Some(text) = req.text.filter(|v| !v.trim().is_empty()) {
                criterion.text = text;
            }
            if let Some(evidence) = req.evidence {
                criterion.evidence = evidence;
            }
            if let Some(status) = req.status {
                let status = status.to_lowercase();
                if !matches!(status.as_str(), "open" | "met") {
                    return Err(LifecycleError::Invalid(
                        "criterion status must be open or met".into(),
                    ));
                }
                if status == "met" && criterion.evidence.trim().is_empty() {
                    return Err(LifecycleError::Invalid(
                        "marking a criterion met requires evidence".into(),
                    ));
                }
                criterion.status = status;
            }
            let rendered = format!(
                "- {} [{}] {} (evidence: {})",
                criterion.id, criterion.status, criterion.text, criterion.evidence
            );
            return Ok(format!("Criterion updated: {rendered}\n{}", state.render()));
        }
        let text = non_empty(
            req.text.as_deref(),
            "criterion requires id (to update) or text (to add)",
        )?;
        let id = format!("c{}", state.criteria.len() + 1);
        state.criteria.push(Criterion {
            id,
            text: text.to_string(),
            status: "open".into(),
            evidence: String::new(),
        });
        Ok(format!("Criterion added.\n{}", state.render()))
    }

    fn evidence(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        let name = non_empty(
            req.name.as_deref().or(req.evidence.as_deref()),
            "evidence requires a name",
        )?;
        let status = req.status.unwrap_or_else(|| "pass".into()).to_lowercase();
        if !matches!(status.as_str(), "pass" | "fail") {
            return Err(LifecycleError::Invalid(
                "evidence status must be pass or fail".into(),
            ));
        }
        let kind = req
            .kind
            .unwrap_or_else(|| {
                if req.command.is_some() {
                    "command".into()
                } else {
                    "check".into()
                }
            })
            .to_lowercase();
        if !matches!(
            kind.as_str(),
            "command" | "check" | "manual" | "review" | "release"
        ) {
            return Err(LifecycleError::Invalid(
                "evidence kind must be command, check, manual, review or release".into(),
            ));
        }
        let id = format!("e{}", state.evidence.len() + 1);
        let item = Evidence {
            id,
            name: name.to_string(),
            kind,
            status: status.clone(),
            command: req.command,
            exit_code: req.exit_code,
            summary: req.summary.unwrap_or_default(),
            at: Utc::now().timestamp(),
        };
        state.evidence.push(item);
        let failed = status == "fail";
        let mut out = format!("Evidence recorded: {name} [{status}]\n");
        if failed && matches!(state.phase, Phase::Verify) {
            out.push_str("Verify has a failing check; advance to=debug with a reason or fix and re-run.\n");
        }
        out.push_str(&state.render());
        Ok(out)
    }

    fn decision(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        let title = non_empty(
            req.title.as_deref().or(req.choice.as_deref()),
            "decision requires title or choice",
        )?
        .to_string();
        let choice = req.choice.unwrap_or_else(|| title.clone());
        let id = format!("d{}", state.decisions.len() + 1);
        state.decisions.push(Decision {
            id: id.clone(),
            title: title.clone(),
            choice,
            rationale: req.rationale.unwrap_or_default(),
        });
        Ok(format!("Decision {id} recorded: {title}\n"))
    }

    fn root_cause(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        let summary = non_empty(req.summary.as_deref(), "root_cause requires summary")?;
        state.root_cause = Some(RootCause {
            summary: summary.to_string(),
            reproduction: req.reproduction.unwrap_or_default(),
            fix_plan: req.fix_plan.unwrap_or_default(),
        });
        Ok(format!("Root cause recorded.\n{}", state.render()))
    }

    fn finding(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        if let Some(id) = req.id.as_deref() {
            let finding = state
                .findings
                .iter_mut()
                .find(|f| f.id == id)
                .ok_or_else(|| LifecycleError::Invalid(format!("unknown finding id `{id}`")))?;
            if let Some(title) = req.title.filter(|v| !v.trim().is_empty()) {
                finding.title = title;
            }
            if let Some(detail) = req.detail {
                finding.detail = detail;
            }
            if let Some(severity) = req.severity {
                let severity = severity.to_lowercase();
                if !matches!(severity.as_str(), "blocker" | "major" | "minor" | "nit") {
                    return Err(LifecycleError::Invalid(
                        "severity must be blocker, major, minor or nit".into(),
                    ));
                }
                finding.severity = severity;
            }
            if let Some(status) = req.status {
                let status = status.to_lowercase();
                if !matches!(status.as_str(), "open" | "resolved" | "accepted") {
                    return Err(LifecycleError::Invalid(
                        "finding status must be open, resolved or accepted".into(),
                    ));
                }
                if status == "accepted" && matches!(finding.severity.as_str(), "blocker" | "major") {
                    return Err(LifecycleError::Invalid(
                        "blocker and major findings cannot be accepted; resolve them".into(),
                    ));
                }
                finding.status = status;
            }
            let rendered = format!("{} [{}] {}", finding.id, finding.status, finding.title);
            return Ok(format!("Finding updated: {rendered}\n{}", state.render()));
        }
        let title = non_empty(
            req.title.as_deref(),
            "finding requires id (to update) or title (to add)",
        )?;
        let severity = req.severity.unwrap_or_else(|| "minor".into()).to_lowercase();
        if !matches!(severity.as_str(), "blocker" | "major" | "minor" | "nit") {
            return Err(LifecycleError::Invalid(
                "severity must be blocker, major, minor or nit".into(),
            ));
        }
        let id = format!("f{}", state.findings.len() + 1);
        state.findings.push(Finding {
            id: id.clone(),
            title: title.to_string(),
            severity,
            status: "open".into(),
            detail: req.detail.unwrap_or_default(),
        });
        Ok(format!("Finding {id} recorded: {title}\n{}", state.render()))
    }

    /// Check whether the current phase's gate passes; returns missing requirements if not.
    pub fn gate(&self, state: &RunState) -> Vec<String> {
        let mut missing = Vec::new();
        match state.phase {
            Phase::Plan => {
                if state.brief.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    missing.push("brief is not recorded".into());
                }
                if state.summary.as_deref().map(str::trim).unwrap_or("").is_empty() {
                    missing.push("summary is not recorded".into());
                }
                if state.criteria.is_empty() {
                    missing.push("no acceptance criteria defined".into());
                }
                if state.tasks.is_empty() {
                    missing.push("no tasks planned".into());
                }
            }
            Phase::Build => {
                if state.tasks.is_empty() {
                    missing.push("no tasks planned".into());
                }
                for task in &state.tasks {
                    if task.status != "done" && task.status != "skipped" {
                        missing.push(format!("task {} is {}", task.id, task.status));
                    }
                    if task.status == "skipped" && task.detail.trim().is_empty() {
                        missing.push(format!("skipped task {} lacks a reason", task.id));
                    }
                }
            }
            Phase::Verify => {
                if state.evidence.is_empty() {
                    missing.push("no evidence recorded".into());
                }
                // A check that failed earlier is not a permanent block: once a later
                // passing record supersedes it, the failure is history. Only a check
                // whose *latest* record is still failing keeps the gate closed, so a
                // stale failure under an old check name cannot wedge the run forever
                // (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 2).
                for name in state.check_names() {
                    let Some(last) = state.latest_evidence_index(name) else {
                        continue;
                    };
                    if state.evidence[last].status != "pass" {
                        // Superseded by any later passing record, whatever its check name:
                        // evidence is append-only, so a later pass is the newer truth.
                        let superseded = state.evidence[last + 1..].iter().any(|e| e.status == "pass");
                        if !superseded {
                            missing.push(format!("latest evidence `{name}` is failing"));
                        }
                    }
                }
            }
            Phase::Debug => {
                if state.root_cause.is_none() {
                    missing.push("root_cause is not recorded".into());
                }
            }
            Phase::Review => {
                if state.blocking_findings() > 0 {
                    missing.push(format!(
                        "{} open blocker/major finding(s)",
                        state.blocking_findings()
                    ));
                }
                if !state
                    .evidence
                    .iter()
                    .any(|e| e.kind == "review" && e.status == "pass")
                {
                    missing.push("no passing review evidence recorded".into());
                }
            }
            Phase::Release => {
                for criterion in &state.criteria {
                    if criterion.status != "met" {
                        missing.push(format!("criterion {} is not met", criterion.id));
                    }
                }
                for task in &state.tasks {
                    if task.status != "done" && task.status != "skipped" {
                        missing.push(format!("task {} is {}", task.id, task.status));
                    }
                }
                if !state
                    .evidence
                    .iter()
                    .any(|e| e.kind == "release" && e.status == "pass")
                {
                    missing.push("no passing release evidence recorded".into());
                }
            }
            Phase::Operate => {
                if state.blocking_findings() > 0 {
                    missing.push(format!(
                        "{} open blocker/major finding(s)",
                        state.blocking_findings()
                    ));
                }
            }
            Phase::Done => {}
        }
        missing
    }

    fn next_phase(state: &RunState) -> Phase {
        match state.phase {
            Phase::Plan => Phase::Build,
            Phase::Build => Phase::Verify,
            Phase::Verify => Phase::Review,
            Phase::Debug => Phase::Build,
            Phase::Review => Phase::Release,
            Phase::Release => {
                if state.target == "operated" {
                    Phase::Operate
                } else {
                    Phase::Done
                }
            }
            Phase::Operate => Phase::Done,
            Phase::Done => Phase::Done,
        }
    }

    fn parse_phase(name: &str) -> Result<Phase, LifecycleError> {
        match name.to_lowercase().as_str() {
            "plan" => Ok(Phase::Plan),
            "build" => Ok(Phase::Build),
            "verify" => Ok(Phase::Verify),
            "debug" => Ok(Phase::Debug),
            "review" => Ok(Phase::Review),
            "release" => Ok(Phase::Release),
            "operate" => Ok(Phase::Operate),
            "done" => Ok(Phase::Done),
            other => Err(LifecycleError::Invalid(format!("unknown phase `{other}`"))),
        }
    }

    fn advance(&self, state: &mut RunState, req: LifecycleRequest) -> Result<String, LifecycleError> {
        if state.status == "blocked" && req.reason.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return Err(LifecycleError::Invalid(
                "run is blocked; action=start a new run or provide a reason to move".into(),
            ));
        }
        let requested = match req.to.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            Some(to) => Some(Self::parse_phase(to)?),
            None => None,
        };
        let reason = req.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());

        // Backward or diagnostic moves are explicit and require a reason.
        let back_targets: &[Phase] = match state.phase {
            Phase::Verify | Phase::Review => &[Phase::Debug, Phase::Build, Phase::Plan],
            Phase::Debug => &[Phase::Build, Phase::Plan, Phase::Verify],
            Phase::Release => &[
                Phase::Debug,
                Phase::Build,
                Phase::Review,
                Phase::Verify,
                Phase::Plan,
            ],
            Phase::Build => &[Phase::Plan, Phase::Debug],
            Phase::Plan => &[],
            Phase::Operate => &[Phase::Debug, Phase::Plan],
            Phase::Done => &[],
        };
        if let Some(target) = requested {
            if target != state.phase && back_targets.contains(&target) {
                let reason = reason.ok_or_else(|| {
                    LifecycleError::Invalid(format!(
                        "moving backward from {} to {} requires a reason",
                        state.phase.as_str(),
                        target.as_str()
                    ))
                })?;
                let from = state.phase;
                state.phase = target;
                state.status = "active".into();
                state.blocked_reason = None;
                return Ok(format!(
                    "Lifecycle moved {from} -> {target} (reason: {reason})\n{}",
                    state.render()
                ));
            }
        }

        if state.phase == Phase::Debug && requested.is_none() {
            // Natural Debug exit is Build once a root cause exists; handled by normal gate.
        }

        // Forward moves must pass the current gate and land on the natural next phase.
        let missing = self.gate(state);
        if !missing.is_empty() {
            return Err(LifecycleError::Invalid(format!(
                "cannot leave {}: gate failed: {}",
                state.phase.as_str(),
                missing.join("; ")
            )));
        }
        let natural = Self::next_phase(state);
        // An explicit `advance to=operate` from Release is the documented Release ->
        // Operate -> Done chain: a run that was started with target `released` may still
        // be taken into Operate. Accepting it promotes the target to `operated` so the
        // gate and the final Done step stay consistent instead of demanding `done`
        // (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
        let promote_to_operate =
            state.phase == Phase::Release && requested == Some(Phase::Operate) && natural == Phase::Done;
        let natural = if promote_to_operate {
            Phase::Operate
        } else {
            natural
        };
        if let Some(target) = requested {
            if target != natural {
                return Err(LifecycleError::Invalid(format!(
                    "from {} the allowed next phase is {} (or a backward move with a reason); got {}",
                    state.phase.as_str(),
                    natural.as_str(),
                    target.as_str()
                )));
            }
        }
        if promote_to_operate {
            state.target = "operated".into();
        }
        let from = state.phase;
        state.phase = natural;
        state.status = if natural == Phase::Done {
            "done".into()
        } else {
            "active".into()
        };
        state.blocked_reason = None;
        if natural == Phase::Done {
            Ok(format!(
                "Lifecycle moved {from} -> done. Run complete.\n{}",
                state.render()
            ))
        } else {
            Ok(format!(
                "Lifecycle advanced {from} -> {}.\n{}",
                natural.as_str(),
                state.render()
            ))
        }
    }
}

fn non_empty<'a>(value: Option<&'a str>, message: &str) -> Result<&'a str, LifecycleError> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| LifecycleError::Invalid(message.to_string()))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), LifecycleError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| LifecycleError::Storage {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|source| LifecycleError::Storage {
        path: tmp.clone(),
        source,
    })?;
    fs::rename(&tmp, path).map_err(|source| LifecycleError::Storage {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(action: &str) -> LifecycleRequest {
        LifecycleRequest {
            action: action.into(),
            ..Default::default()
        }
    }

    #[test]
    fn full_lifecycle_reaches_done_with_gates_and_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        // advance without start fails cleanly.
        assert!(lc.apply(req("advance")).is_err());
        let mut start = req("start");
        start.goal = Some("Ship a feature".into());
        start.target = Some("released".into());
        let msg = lc.apply(start).unwrap();
        assert!(msg.contains("Started lifecycle run"));

        // Gate blocks before plan fields exist.
        let err = lc.apply(req("advance")).unwrap_err().to_string();
        assert!(err.contains("brief"), "{err}");

        let mut plan = req("plan");
        plan.brief = Some("problem + constraints".into());
        plan.summary = Some("approach".into());
        plan.criteria = vec!["build passes".into()];
        plan.tasks = vec![
            TaskInput::Title("implement".into()),
            TaskInput::Full {
                title: "test".into(),
                detail: None,
            },
        ];
        lc.apply(plan).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("plan -> build"));

        // Build gate blocks until tasks are done/skipped.
        let mut t1 = req("task");
        t1.id = Some("t1".into());
        t1.status = Some("done".into());
        lc.apply(t1).unwrap();
        let mut skip_without_reason = req("task");
        skip_without_reason.id = Some("t2".into());
        skip_without_reason.status = Some("skipped".into());
        assert!(lc.apply(skip_without_reason).is_err());
        let mut t2 = req("task");
        t2.id = Some("t2".into());
        t2.status = Some("done".into());
        lc.apply(t2).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("build -> verify"));

        // Verify gate fails without evidence; failure evidence routes to Debug.
        assert!(lc.apply(req("advance")).is_err());
        let mut fail = req("evidence");
        fail.name = Some("test".into());
        fail.status = Some("fail".into());
        fail.command = Some("cargo test".into());
        fail.exit_code = Some(101);
        lc.apply(fail).unwrap();
        assert!(lc.apply(req("advance")).is_err());
        let mut to_debug = req("advance");
        to_debug.to = Some("debug".into());
        to_debug.reason = Some("unit test failed".into());
        assert!(lc.apply(to_debug).unwrap().contains("verify -> debug"));

        // Debug cannot advance without root cause.
        assert!(lc.apply(req("advance")).is_err());
        let mut rc = req("root_cause");
        rc.summary = Some("bad comparison".into());
        rc.reproduction = Some("cargo test x".into());
        rc.fix_plan = Some("fix comparison + regression test".into());
        lc.apply(rc).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("debug -> build"));
        // Reopen a task so the Build gate blocks until the fix is verified done again.
        let mut reopen = req("task");
        reopen.id = Some("t1".into());
        reopen.status = Some("doing".into());
        lc.apply(reopen).unwrap();
        assert!(lc.apply(req("advance")).is_err());
        let mut t1_again = req("task");
        t1_again.id = Some("t1".into());
        t1_again.status = Some("done".into());
        t1_again.detail = Some("fixed and verified".into());
        lc.apply(t1_again).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("build -> verify"));

        let mut pass = req("evidence");
        pass.name = Some("test".into());
        pass.status = Some("pass".into());
        pass.summary = Some("all tests pass".into());
        lc.apply(pass).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("verify -> review"));

        // Review gate requires review evidence and no blocking findings.
        let mut finding = req("finding");
        finding.title = Some("bug".into());
        finding.severity = Some("major".into());
        let id = lc.apply(finding).unwrap();
        assert!(id.contains("f1"));
        let mut accept = req("finding");
        accept.id = Some("f1".into());
        accept.status = Some("accepted".into());
        assert!(lc.apply(accept).is_err(), "major findings cannot be accepted");
        let mut review = req("evidence");
        review.name = Some("review".into());
        review.kind = Some("review".into());
        review.status = Some("pass".into());
        lc.apply(review).unwrap();
        assert!(lc.apply(req("advance")).is_err(), "open major blocks review gate");
        let mut resolve = req("finding");
        resolve.id = Some("f1".into());
        resolve.status = Some("resolved".into());
        lc.apply(resolve).unwrap();
        assert!(lc.apply(req("advance")).unwrap().contains("review -> release"));

        // Release gate requires criteria met and release evidence.
        let mut crit = req("criterion");
        crit.id = Some("c1".into());
        crit.status = Some("met".into());
        assert!(lc.apply(crit).is_err(), "met requires evidence");
        let mut crit = req("criterion");
        crit.id = Some("c1".into());
        crit.status = Some("met".into());
        crit.evidence = Some("e2 test pass".into());
        lc.apply(crit).unwrap();
        assert!(lc.apply(req("advance")).is_err());
        let mut release = req("evidence");
        release.name = Some("release".into());
        release.kind = Some("release".into());
        release.status = Some("pass".into());
        lc.apply(release).unwrap();
        let done = lc.apply(req("advance")).unwrap();
        assert!(done.contains("release -> done"), "{done}");
        assert!(done.contains("Status: done"));
        // State persisted under workspace/.ocr/lifecycle.
        let state_file = lc
            .root()
            .join("runs")
            .join(&lc.current().unwrap().unwrap().id)
            .join("state.json");
        assert!(state_file.is_file());
        // Further actions on a done run are rejected until a new start.
        assert!(lc.apply(req("evidence")).is_err());
    }

    #[test]
    fn operate_target_advances_to_operate_before_done_and_status_has_no_run() {
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        assert!(lc.apply(req("status")).unwrap().contains("No lifecycle run"));
        let mut start = req("start");
        start.goal = Some("Operate".into());
        start.target = Some("operated".into());
        lc.apply(start).unwrap();
        // Fast-forward by mutating only through actions.
        let mut plan = req("plan");
        plan.brief = Some("b".into());
        plan.summary = Some("s".into());
        plan.criteria = vec!["c".into()];
        plan.tasks = vec![TaskInput::Title("t".into())];
        lc.apply(plan).unwrap();
        lc.apply(req("advance")).unwrap();
        let mut t = req("task");
        t.id = Some("t1".into());
        t.status = Some("done".into());
        lc.apply(t).unwrap();
        lc.apply(req("advance")).unwrap();
        for (name, kind) in [("test", "command"), ("review", "review")] {
            let mut e = req("evidence");
            e.name = Some(name.into());
            e.kind = Some(kind.into());
            e.status = Some("pass".into());
            e.summary = Some("ok".into());
            lc.apply(e).unwrap();
        }
        lc.apply(req("advance")).unwrap(); // verify -> review
        lc.apply(req("advance")).unwrap(); // review -> release
        let mut c = req("criterion");
        c.id = Some("c1".into());
        c.status = Some("met".into());
        c.evidence = Some("tests".into());
        lc.apply(c).unwrap();
        let mut e = req("evidence");
        e.name = Some("release".into());
        e.kind = Some("release".into());
        e.status = Some("pass".into());
        e.summary = Some("published".into());
        lc.apply(e).unwrap();
        let msg = lc.apply(req("advance")).unwrap();
        assert!(msg.contains("release -> operate"), "{msg}");
        assert!(lc.apply(req("advance")).unwrap().contains("operate -> done"));
    }

    #[test]
    fn released_target_can_still_advance_into_operate() {
        // A run started with target `released` used to error on `advance to=operate`
        // ("the allowed next phase is done ... got operate") even though the tool
        // description and agent prompt document the Release -> Operate -> Done chain
        // (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 1).
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        let mut start = req("start");
        start.goal = Some("Ship it".into());
        start.target = Some("released".into());
        lc.apply(start).unwrap();
        let mut plan = req("plan");
        plan.brief = Some("b".into());
        plan.summary = Some("s".into());
        plan.criteria = vec!["c".into()];
        plan.tasks = vec![TaskInput::Title("t".into())];
        lc.apply(plan).unwrap();
        lc.apply(req("advance")).unwrap(); // plan -> build
        let mut t = req("task");
        t.id = Some("t1".into());
        t.status = Some("done".into());
        lc.apply(t).unwrap();
        lc.apply(req("advance")).unwrap(); // build -> verify
        for (name, kind) in [("test", "command"), ("review", "review")] {
            let mut e = req("evidence");
            e.name = Some(name.into());
            e.kind = Some(kind.into());
            e.status = Some("pass".into());
            e.summary = Some("ok".into());
            lc.apply(e).unwrap();
        }
        lc.apply(req("advance")).unwrap(); // verify -> review
        lc.apply(req("advance")).unwrap(); // review -> release
        let mut c = req("criterion");
        c.id = Some("c1".into());
        c.status = Some("met".into());
        c.evidence = Some("tests".into());
        lc.apply(c).unwrap();
        let mut e = req("evidence");
        e.name = Some("release".into());
        e.kind = Some("release".into());
        e.status = Some("pass".into());
        e.summary = Some("published".into());
        lc.apply(e).unwrap();

        let mut to_operate = req("advance");
        to_operate.to = Some("operate".into());
        let msg = lc.apply(to_operate).unwrap();
        assert!(msg.contains("release -> operate"), "{msg}");
        // The target was promoted so the run can finish from Operate.
        let state = lc.current().unwrap().unwrap();
        assert_eq!(state.target, "operated");
        assert_eq!(state.phase.as_str(), "operate");
        assert!(lc.apply(req("advance")).unwrap().contains("operate -> done"));
    }

    /// A stale failing check must not wedge the Verify gate forever: once a later
    /// passing record supersedes it, the gate opens again (Cody Reichenbach's report,
    /// 2027-01-01, ~/ocr_issues.md item 2).
    #[test]
    fn later_passing_evidence_supersedes_a_stale_failure_in_verify() {
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        let mut start = req("start");
        start.goal = Some("Gate stale failures".into());
        lc.apply(start).unwrap();
        let mut plan = req("plan");
        plan.brief = Some("b".into());
        plan.summary = Some("s".into());
        plan.criteria = vec!["c".into()];
        plan.tasks = vec![TaskInput::Title("t".into())];
        lc.apply(plan.clone()).unwrap();
        lc.apply(req("advance")).unwrap(); // plan -> build
        let mut t = req("task");
        t.id = Some("t1".into());
        t.status = Some("done".into());
        lc.apply(t.clone()).unwrap();
        lc.apply(req("advance")).unwrap(); // build -> verify

        // The first run of the suite fails under the check name `test`.
        let mut failed = req("evidence");
        failed.name = Some("test".into());
        failed.status = Some("fail".into());
        failed.summary = Some("3 tests failed".into());
        lc.apply(failed).unwrap();
        let blocked = lc.apply(req("advance")).unwrap_err().to_string();
        assert!(
            blocked.contains("latest evidence `test` is failing"),
            "a failing check must block Verify: {blocked}"
        );

        // A later green run recorded under a different name is the newer truth.
        let mut passing = req("evidence");
        passing.name = Some("cargo xtask check".into());
        passing.kind = Some("command".into());
        passing.status = Some("pass".into());
        passing.command = Some("cargo xtask check".into());
        passing.summary = Some("all checks passed".into());
        lc.apply(passing).unwrap();
        let state = lc.current().unwrap().unwrap();
        assert!(
            lc.gate(&state).is_empty(),
            "a later pass must supersede the stale failure: {:?}",
            lc.gate(&state)
        );
        assert!(
            lc.apply(req("advance")).is_ok(),
            "Verify must open once a passing record supersedes the stale failure"
        );

        // ... but a still-latest failure under its own name keeps the gate shut.
        let temp2 = tempfile::tempdir().unwrap();
        let lc2 = Lifecycle::new(temp2.path());
        let mut start2 = req("start");
        start2.goal = Some("Gate real failures".into());
        lc2.apply(start2).unwrap();
        lc2.apply(plan.clone()).unwrap();
        lc2.apply(req("advance")).unwrap();
        lc2.apply(t.clone()).unwrap();
        lc2.apply(req("advance")).unwrap();
        let mut real = req("evidence");
        real.name = Some("clippy".into());
        real.status = Some("fail".into());
        real.summary = Some("warning: unused variable".into());
        lc2.apply(real).unwrap();
        assert!(
            lc2.apply(req("advance")).is_err(),
            "the newest record failing must still block Verify"
        );
    }

    /// Runs written by an older build live under `.opencode/lifecycle`; `status`
    /// must see them instead of claiming the workspace has no lifecycle run
    /// (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 4).
    #[test]
    fn status_sees_legacy_opencode_lifecycle_runs() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        // A finished run written straight into the legacy directory, the way the
        // old build laid it out (runs/<id>/state.json, no `current` pointer).
        let run_dir = workspace.join(".opencode/lifecycle/runs/lc-legacy-1");
        std::fs::create_dir_all(&run_dir).unwrap();
        let state = serde_json::json!({
            "id": "lc-legacy-1",
            "title": "Legacy run",
            "goal": "Finish the old work",
            "target": "released",
            "autonomy": "autopilot",
            "status": "done",
            "phase": "done",
            "created_at": 1_700_000_000,
            "updated_at": 1_700_000_100,
            "criteria": [],
            "tasks": [],
            "evidence": [],
            "decisions": [],
            "findings": [],
        });
        std::fs::write(
            run_dir.join("state.json"),
            serde_json::to_vec_pretty(&state).unwrap(),
        )
        .unwrap();

        let lc = Lifecycle::new(workspace);
        let status = lc.apply(req("status")).unwrap();
        assert!(
            status.contains("lc-legacy-1"),
            "status must list the legacy run: {status}"
        );
        assert!(
            status.contains("Legacy run"),
            "status must show the legacy run's title: {status}"
        );
        assert!(
            !status.contains("No lifecycle run in this workspace"),
            "the legacy run must be visible instead of an empty workspace: {status}"
        );
        // The runs list is shared with the memory digest, so it is part of the API.
        let runs = lc.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, "lc-legacy-1");

        // A live run still wins over the legacy directory.
        let mut start = req("start");
        start.goal = Some("New work".into());
        lc.apply(start).unwrap();
        let status = lc.apply(req("status")).unwrap();
        assert!(status.contains("Lifecycle run lc-"), "{status}");
        assert!(status.contains("New work"), "{status}");
    }

    #[test]
    fn backward_moves_require_reason_and_unknown_ids_fail() {
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        let mut start = req("start");
        start.goal = Some("g".into());
        lc.apply(start).unwrap();
        lc.apply(req("plan")).ok();
        let mut bad = req("task");
        bad.id = Some("t99".into());
        bad.status = Some("done".into());
        assert!(lc.apply(bad).unwrap_err().to_string().contains("unknown task"));
        let mut back = req("advance");
        back.to = Some("build".into());
        // Plan -> build is forward only via gate; with no reason it still fails the plan gate.
        assert!(lc.apply(back).is_err());
        let mut unknown = req("frobnicate");
        unknown.reason = None;
        assert!(lc.apply(unknown).is_err());
    }

    /// `.ocr/` is per-workspace agent state, not source. Starting a run in a git
    /// repo must make sure `git add -A` cannot sweep it into a commit
    /// (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md item 6).
    #[test]
    fn starting_a_run_gitignores_ocr_state_once() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path();
        // A workspace that is a git repo but has no ignore rule yet.
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::write(workspace.join(".gitignore"), "/target/\n").unwrap();
        let lc = Lifecycle::new(workspace);
        let mut start = req("start");
        start.goal = Some("Keep state out of git".into());
        lc.apply(start).unwrap();
        let ignore = std::fs::read_to_string(workspace.join(".gitignore")).unwrap();
        assert!(ignore.contains(".ocr/"), "rule must be added: {ignore:?}");
        assert!(ignore.contains("/target/"), "existing rules are kept: {ignore:?}");

        // A second write must not append a duplicate rule.
        let mut t = req("task");
        t.title = Some("do a thing".into());
        lc.apply(t).unwrap();
        let ignore = std::fs::read_to_string(workspace.join(".gitignore")).unwrap();
        assert_eq!(
            ignore.matches(".ocr/").count(),
            1,
            "the rule must be added exactly once: {ignore:?}"
        );

        // A non-repo workspace is left alone.
        let plain = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(plain.path());
        let mut start = req("start");
        start.goal = Some("No git here".into());
        lc.apply(start).unwrap();
        assert!(
            !plain.path().join(".gitignore").exists(),
            "no .gitignore is created outside a git repo"
        );
    }

    /// `plan(replace=true)` without replacement lists must never delete recorded
    /// work. The BO3 run (`lc-20270101182117-160668`) sent
    /// `plan(replace=true, brief=…, summary=…)` and silently lost 8 tasks, six of
    /// them done (Cody Reichenbach's report, 2027-01-01, ~/ocr_issues.md).
    #[test]
    fn plan_replace_without_new_lists_refuses_instead_of_wiping_tasks() {
        let temp = tempfile::tempdir().unwrap();
        let lc = Lifecycle::new(temp.path());
        let mut start = req("start");
        start.goal = Some("Do not lose the plan".into());
        lc.apply(start).unwrap();

        let mut plan = req("plan");
        plan.brief = Some("brief".into());
        plan.summary = Some("summary".into());
        plan.criteria = vec!["stays done".into()];
        plan.tasks = vec![
            TaskInput::Title("first".into()),
            TaskInput::Title("second".into()),
        ];
        lc.apply(plan).unwrap();
        let mut done = req("task");
        done.id = Some("t1".into());
        done.status = Some("done".into());
        lc.apply(done).unwrap();

        // The destructive shape from the report: replace=true, lists empty.
        let mut wipe = req("plan");
        wipe.brief = Some("updated brief".into());
        wipe.summary = Some("updated summary".into());
        wipe.replace = true;
        let err = lc.apply(wipe).unwrap_err().to_string();
        assert!(
            err.contains("replace=true would drop"),
            "must refuse the wipe: {err}"
        );
        assert!(err.contains("task"), "{err}");

        // Nothing was lost: both tasks, the done status and the criterion survive.
        let state = lc.current().unwrap().unwrap();
        assert_eq!(state.tasks.len(), 2, "tasks survive a refused replace");
        assert_eq!(state.tasks[0].status, "done", "done status is kept");
        assert_eq!(state.criteria.len(), 1, "criteria survive too");
        assert_eq!(state.brief.as_deref(), Some("brief"), "brief unchanged");

        // A real replacement still works and says how much it replaced.
        let mut real = req("plan");
        real.replace = true;
        real.criteria = vec!["one criterion".into()];
        real.tasks = vec![TaskInput::Title("only task".into())];
        let msg = lc.apply(real).unwrap();
        assert!(msg.contains("Replaced 3 existing item(s)"), "{msg}");
        let state = lc.current().unwrap().unwrap();
        assert_eq!(state.tasks.len(), 1);
        assert_eq!(state.criteria.len(), 1);

        // Replacing one list while leaving the other untouched is also refused,
        // so a caller cannot drop criteria by supplying only tasks.
        let mut partial = req("plan");
        partial.replace = true;
        partial.tasks = vec![TaskInput::Title("another".into())];
        let err = lc.apply(partial).unwrap_err().to_string();
        assert!(
            err.contains("acceptance criteria"),
            "criteria must not be dropped silently: {err}"
        );
        let state = lc.current().unwrap().unwrap();
        assert_eq!(state.criteria.len(), 1, "criteria untouched after refusal");
    }
}
