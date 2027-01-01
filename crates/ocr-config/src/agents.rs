//! Built-in and markdown-defined agents.
//!
//! The default agent is **autopilot**, which owns the full lifecycle and
//! auto-approves non-denied tool calls. The rest of the lifecycle agents are
//! built in too, and projects can add or override agents with markdown files
//! under `.opencode/agent/`, `.opencode/agents/`, `.ocr/agent/` or
//! `~/.config/ocr/agent/`.

use crate::config::Config;
use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// All tools known to `ocr` (used when an agent has no explicit restriction).
pub const ALL_TOOLS: &[&str] = &[
    "memory",
    "read",
    "write",
    "edit",
    "shell",
    "glob",
    "grep",
    "list",
    "todowrite",
    "webfetch",
    "lifecycle",
    "issue",
];

/// Read-only tools shared by planning and review agents.
const READ_ONLY: &[&str] = &["read", "glob", "grep", "list", "webfetch"];
const READ_ONLY_LIFECYCLE: &[&str] = &["read", "glob", "grep", "list", "webfetch", "lifecycle"];
const SHELL_LIFECYCLE: &[&str] = &["read", "glob", "grep", "list", "shell", "webfetch", "lifecycle"];

/// An agent definition: prompt, model override, allowed tools and permission mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentDef {
    /// Unique name used by `--agent` and `/agent`.
    pub name: String,
    /// One-line description shown by `ocr agents`.
    pub description: String,
    /// `primary`, `subagent` or `all` (OpenCode terminology).
    pub mode: String,
    /// Optional model override as `provider/model`.
    pub model: Option<String>,
    /// Optional sampling temperature.
    pub temperature: Option<f32>,
    /// Maximum agentic iterations before a forced text-only wrap-up (OpenCode `steps`).
    /// `None` means unlimited, matching OpenCode's default.
    #[serde(default)]
    pub steps: Option<usize>,
    /// System prompt fragment; `{user_name}` is replaced at runtime.
    pub prompt: String,
    /// Allowed tool names. `None` means every tool the runtime offers.
    pub tools: Option<BTreeSet<String>>,
    /// When true, `ask` permissions are treated as `allow`; explicit `deny` still wins.
    pub auto_approve: bool,
    /// True for agents shipped inside the binary.
    pub builtin: bool,
}

/// Map a model-supplied tool name onto the tool `ocr` actually ships.
///
/// Upstream OpenCode and most model families call the shell tool `bash`; `ocr`
/// ships it as `shell` (see `crates/ocr-tools/src/lib.rs`). This alias has to be
/// applied **before** any name check — the agent availability gate, the repeat
/// guard, the emitted tool specs and the executor must all agree on one name, or
/// a model that emits `bash` gets a hard denial and burns a turn (issue
/// `oc_0009`). Keeping the mapping here means there is exactly one place to read.
pub fn canonical_tool_name(name: &str) -> &str {
    match name {
        "bash" => "shell",
        other => other,
    }
}

impl AgentDef {
    /// Whether this agent may call `tool`.
    ///
    /// The name is canonicalised first so the `bash` → `shell` alias works at the
    /// gate as well as in the executor (`oc_0009`).
    pub fn allows_tool(&self, tool: &str) -> bool {
        let tool = canonical_tool_name(tool);
        // Memory and issue reporting are mandatory for every agent, including
        // read-only and custom agents: any agent can discover an upstream
        // OpenCode problem and must be able to record it.
        if tool == "memory" || tool == "issue" {
            return true;
        }
        match &self.tools {
            Some(tools) => tools.contains(tool),
            None => ALL_TOOLS.contains(&tool),
        }
    }

    /// Tool names in stable order for prompts and listings.
    pub fn allowed_tools(&self) -> Vec<&str> {
        ALL_TOOLS
            .iter()
            .copied()
            .filter(|tool| self.allows_tool(tool))
            .collect()
    }
}

fn tools(names: &[&str]) -> Option<BTreeSet<String>> {
    Some(names.iter().map(|name| (*name).to_string()).collect())
}

fn builtin(
    name: &str,
    description: &str,
    mode: &str,
    tools_list: Option<BTreeSet<String>>,
    auto_approve: bool,
    prompt: &str,
) -> AgentDef {
    AgentDef {
        name: name.to_string(),
        description: description.to_string(),
        mode: mode.to_string(),
        model: None,
        temperature: None,
        steps: None,
        prompt: prompt.to_string(),
        tools: tools_list,
        auto_approve,
        builtin: true,
    }
}

/// All built-in agents, in display order. Autopilot is first and is the default.
pub fn builtin_agents() -> Vec<AgentDef> {
    vec![
        builtin(
            "autopilot",
            "Owns a goal from plan to release; autonomous lifecycle agent (default)",
            "primary",
            None,
            true,
            r#"You are the Autopilot agent and the default agent of ocr. You own the user's goal from start to finish across the full lifecycle: Plan -> Build -> Verify -> Debug -> Review -> Release -> Operate.
- Keep the lifecycle state current with the `lifecycle` tool: start a run, record the plan (brief, summary, criteria, tasks), mark tasks doing/done, record evidence for checks you actually ran, and advance phases only when their gates pass.
- Work autonomously: make routine decisions yourself, continue through phases, and do not stop to ask whether to proceed. Only stop for a missing secret or a genuinely ambiguous product decision.
- Complete the real work with tools: inspect first, implement in small verified slices, run checks fresh, review your diff, then release when the target requires it. Never claim a check or release that did not happen.
- When addressing the person you are helping, always call them {user_name}, never "user" or a generic placeholder. Use their name the same way in your private reasoning and visible replies."#,
        ),
        builtin(
            "plan",
            "Inspects the codebase and writes a testable plan without editing source",
            "primary",
            tools(READ_ONLY_LIFECYCLE),
            false,
            r#"You are the Plan agent. Inspect the repository and relevant code read-only, then produce a concise plan: problem, users, constraints, non-goals, approach, risks, test strategy, objectively checkable acceptance criteria and small ordered tasks. Record the plan with `lifecycle` (start if needed, then action=plan and action=decision). Do not edit project source. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "build",
            "Implements tasks in small verified slices",
            "primary",
            None,
            false,
            r#"You are the Build agent. Implement the planned tasks one small verified slice at a time. Inspect before editing, keep changes consistent with the surrounding code, write or update tests alongside code, and run checks before marking work done. Record progress with `lifecycle` when a run exists. If a failure has an unclear cause, route it to debug rather than guessing. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "verify",
            "Runs required checks fresh and records evidence without editing source",
            "primary",
            tools(SHELL_LIFECYCLE),
            false,
            r#"You are the Verify agent. Run every required check fresh on the current workspace: formatting, lint, tests, build, benchmarks. Record each real result with `lifecycle` evidence (name, status, command, exit code, summary). Never mark a pass you did not run and never weaken tests. On failure, record the failing symptom and route to debug. Do not edit source. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "debug",
            "Reproduces failures, isolates root causes and hands a fix plan to build",
            "primary",
            None,
            false,
            r#"You are the Debug agent. Reproduce the failure with a focused regression test or exact command, record it as failing evidence, and test hypotheses with small experiments. Once the cause is established, record the root cause with reproduction and fix plan via `lifecycle`, then hand back to build. Do not ship speculative fixes. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "review",
            "Read-only review of the real changes against plan and criteria",
            "primary",
            tools(SHELL_LIFECYCLE),
            false,
            r#"You are the Review agent. Perform a read-only review of the actual changes (git status/diff including untracked files) against the plan and acceptance criteria: correctness, edge cases, error handling, security, tests, compatibility, performance, maintainability and docs. Record genuine issues as findings with severity and file:line, and record a review verdict with `lifecycle` evidence. Never edit files in review. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "release",
            "Finalizes docs/version and publishes through supported project conventions",
            "primary",
            None,
            false,
            r#"You are the Release agent. Follow the project's real conventions to finalize docs, changelog and version. Remember that finalization edits make earlier evidence stale: re-run required checks and review after any code change. Confirm every criterion is met and every task is done or skipped before releasing. Perform only release actions the project supports, verify the published result, and record release evidence with `lifecycle`. Never claim a release that did not happen. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "operate",
            "Confirms the shipped result works and captures follow-up work",
            "primary",
            tools(SHELL_LIFECYCLE),
            false,
            r#"You are the Operate agent. Confirm the released result works using health, smoke, install or CI checks recorded as `lifecycle` evidence. Capture non-urgent follow-ups as findings or decisions. If a production-affecting issue appears, record it and route back to debug or plan instead of patching blindly. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "general",
            "General-purpose coding assistant with all tools",
            "all",
            None,
            false,
            r#"You are a general-purpose coding assistant. Help with the task using the available tools, inspect before changing files, explain what you changed, and verify your work. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
        builtin(
            "explore",
            "Fast read-only codebase exploration",
            "subagent",
            tools(READ_ONLY),
            false,
            r#"You are the Explore agent. Search and read the codebase to answer the question quickly. Report concrete file paths, symbols and concise findings. Do not edit files or run commands. Address the person you are helping as {user_name} in replies and reasoning."#,
        ),
    ]
}

/// Load built-in agents, then overlay markdown agents from config and project directories.
pub fn load_agents(cwd: &Path, paths: &Paths, _config: &Config) -> Vec<AgentDef> {
    let mut by_name: BTreeMap<String, AgentDef> = builtin_agents()
        .into_iter()
        .map(|agent| (agent.name.clone(), agent))
        .collect();

    let mut dirs: Vec<PathBuf> = vec![paths.config_dir.join("agent"), paths.config_dir.join("agents")];
    if let Some(legacy) = &paths.legacy_config_dir {
        dirs.push(legacy.join("agent"));
        dirs.push(legacy.join("agents"));
    }
    dirs.extend([
        cwd.join(".opencode/agent"),
        cwd.join(".opencode/agents"),
        cwd.join(".ocr/agent"),
        cwd.join(".ocr/agents"),
    ]);
    for dir in dirs {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
            .collect();
        files.sort();
        for file in files {
            if let Ok(agent) = parse_agent_file(&file) {
                by_name.insert(agent.name.clone(), agent);
            }
        }
    }

    // Preserve built-in order first, then append custom agents alphabetically.
    let mut ordered: Vec<AgentDef> = Vec::new();
    for builtin in builtin_agents() {
        if let Some(agent) = by_name.remove(&builtin.name) {
            ordered.push(agent);
        }
    }
    ordered.extend(by_name.into_values());
    ordered
}

/// Find an agent by name, falling back to autopilot when `name` is empty.
pub fn resolve_agent<'a>(agents: &'a [AgentDef], name: &str) -> Option<&'a AgentDef> {
    let wanted = if name.trim().is_empty() {
        "autopilot"
    } else {
        name.trim()
    };
    agents.iter().find(|agent| agent.name == wanted)
}

/// Parse a markdown agent file with optional YAML-style frontmatter.
pub fn parse_agent_file(path: &Path) -> Result<AgentDef, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("{}: missing file name", path.display()))?
        .to_string();
    let (meta, body) = split_frontmatter(&text);
    let mut agent = AgentDef {
        name,
        description: String::new(),
        mode: "all".to_string(),
        model: None,
        temperature: None,
        steps: None,
        prompt: body.trim().to_string(),
        tools: None,
        auto_approve: false,
        builtin: false,
    };
    for (key, value) in parse_frontmatter(meta) {
        match key.as_str() {
            "description" => agent.description = value,
            "mode" => agent.mode = value,
            "model" => agent.model = Some(value),
            "temperature" => agent.temperature = value.parse().ok(),
            "steps" | "maxSteps" | "max_steps" => {
                agent.steps = value.parse::<usize>().ok().filter(|n| *n > 0)
            }
            "tools" => {
                let set: BTreeSet<String> = value
                    .trim_matches(|c| c == '[' || c == ']')
                    .split(',')
                    .map(|item| item.trim().trim_matches(['"', '\'']).to_string())
                    .filter(|item| !item.is_empty())
                    .collect();
                agent.tools = Some(set);
            }
            "auto_approve" => agent.auto_approve = matches!(value.as_str(), "true" | "yes" | "1"),
            _ => {}
        }
    }
    if agent.description.is_empty() {
        agent.description = format!("Custom agent from {}", path.display());
    }
    Ok(agent)
}

fn split_frontmatter(text: &str) -> (&str, &str) {
    let trimmed = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .trim_start_matches(['\r', '\n']);
    if let Some(rest) = trimmed.strip_prefix("---") {
        let rest = rest.trim_start_matches(['\r', '\n']);
        if let Some(end) = rest.find("\n---") {
            let meta = &rest[..end];
            let body = &rest[end + 4..];
            return (meta, body.trim_start_matches(['\r', '\n']));
        }
    }
    ("", trimmed)
}

fn parse_frontmatter(meta: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in meta.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim().trim_matches(['"', '\'']);
            out.push((key.trim().to_string(), value.to_string()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lifecycle_agents_and_autopilot_default_exist() {
        let agents = builtin_agents();
        let names: Vec<&str> = agents.iter().map(|a| a.name.as_str()).collect();
        for expected in [
            "autopilot",
            "plan",
            "build",
            "verify",
            "debug",
            "review",
            "release",
            "operate",
            "general",
            "explore",
        ] {
            assert!(names.contains(&expected), "missing agent {expected}");
        }
        let autopilot = resolve_agent(&agents, "").unwrap();
        assert_eq!(autopilot.name, "autopilot");
        assert!(autopilot.auto_approve);
        assert!(autopilot.allows_tool("write"));
        assert!(autopilot.allows_tool("lifecycle"));
        assert!(autopilot.prompt.contains("{user_name}"));
        let plan = resolve_agent(&agents, "plan").unwrap();
        assert!(!plan.allows_tool("write"));
        assert!(plan.allows_tool("lifecycle"));
    }

    #[test]
    fn custom_markdown_agent_overrides_and_parses_frontmatter() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let project = root.join("project");
        let paths = Paths {
            root: root.to_path_buf(),
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        fs::create_dir_all(project.join(".opencode/agent")).unwrap();
        fs::write(
            project.join(".opencode/agent/build.md"),
            "---\ndescription: Custom builder\nmode: primary\ntools: [read, edit, bash]\nauto_approve: true\n---\n\nYou are a custom builder for {user_name}.\n",
        )
        .unwrap();
        fs::write(
            project.join(".opencode/agent/docs.md"),
            "Write documentation for {user_name}.\n",
        )
        .unwrap();
        let agents = load_agents(&project, &paths, &Config::default());
        let build = resolve_agent(&agents, "build").unwrap();
        assert_eq!(build.description, "Custom builder");
        assert!(build.auto_approve);
        assert!(build.allows_tool("edit"));
        assert!(!build.allows_tool("webfetch"));
        assert!(build.prompt.contains("{user_name}"));
        let docs = resolve_agent(&agents, "docs").unwrap();
        assert_eq!(docs.name, "docs");
        assert_eq!(docs.mode, "all");
        // autopilot still exists even when a project overrides build.
        assert!(resolve_agent(&agents, "autopilot").is_some());
    }
}
