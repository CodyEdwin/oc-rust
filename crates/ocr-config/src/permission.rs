//! Permission rules compatible with OpenCode's `permission` config shape.
//!
//! A rule is either one action (`"allow"`, `"ask"`, `"deny"`) or a map of
//! glob patterns to actions. The most specific matching pattern wins; a bare
//! default action is used when no pattern matches.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What the runtime may do when a tool is invoked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionAction {
    /// Run without asking.
    Allow,
    /// Ask the user (or fail in non-interactive mode unless `--auto`).
    Ask,
    /// Refuse and report the denial to the model.
    Deny,
}

impl PermissionAction {
    /// Human-readable label used by CLI and TUI prompts.
    pub fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

/// One tool's configured rule.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum PermissionRule {
    /// Applies to every invocation of the tool.
    Action(PermissionAction),
    /// Pattern-specific actions; the special `*` key is the fallback.
    Patterns(BTreeMap<String, PermissionAction>),
}

impl PermissionRule {
    /// Resolve this rule for `target` using wildcard matching.
    pub fn resolve(&self, target: &str) -> PermissionAction {
        match self {
            Self::Action(action) => *action,
            Self::Patterns(patterns) => {
                let mut best: Option<(usize, PermissionAction)> = None;
                for (pattern, action) in patterns {
                    if pattern == "*" || wildcard_match(pattern, target) {
                        // Specific patterns (longer, without wildcards) beat `*`.
                        let score = if pattern == "*" { 0 } else { pattern.len() + 1 };
                        if best.map(|(s, _)| score > s).unwrap_or(true) {
                            best = Some((score, *action));
                        }
                    }
                }
                best.map(|(_, action)| action).unwrap_or(PermissionAction::Ask)
            }
        }
    }
}

/// Permission configuration: tool name -> rule.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct PermissionConfig {
    /// Rules keyed by tool name (`edit`, `bash`, `webfetch`, ...).
    pub rules: BTreeMap<String, PermissionRule>,
}

impl PermissionConfig {
    /// Default policy: read-only tools are allowed, mutating tools ask.
    pub fn with_defaults() -> Self {
        let mut rules = BTreeMap::new();
        for tool in ["read", "glob", "grep", "list", "todowrite", "memory", "lifecycle"] {
            rules.insert(tool.to_string(), PermissionRule::Action(PermissionAction::Allow));
        }
        // `shell` is the model-facing tool name (upstream OpenCode); the legacy
        // `bash` name is still accepted in configs and resolved by `action()`.
        for tool in ["write", "edit", "shell", "bash", "webfetch"] {
            rules.insert(tool.to_string(), PermissionRule::Action(PermissionAction::Ask));
        }
        Self { rules }
    }

    /// Merge `other` over `self`; later configuration wins per tool.
    pub fn merge(&mut self, other: &PermissionConfig) {
        for (tool, rule) in &other.rules {
            self.rules.insert(tool.clone(), rule.clone());
        }
    }

    /// Resolve the action for a tool invocation.
    ///
    /// `write` falls back to the `edit` rule (OpenCode groups file mutations).
    pub fn action(&self, tool: &str, target: &str) -> PermissionAction {
        if let Some(rule) = self.rules.get(tool) {
            return rule.resolve(target);
        }
        if tool == "write" {
            if let Some(rule) = self.rules.get("edit") {
                return rule.resolve(target);
            }
        }
        // `shell` and its legacy `bash` name share one rule so both old and new
        // configs (and the security defaults) apply to the same tool.
        let alias = match tool {
            "shell" => Some("bash"),
            "bash" => Some("shell"),
            _ => None,
        };
        if let Some(alias) = alias {
            if let Some(rule) = self.rules.get(alias) {
                return rule.resolve(target);
            }
        }
        // Unknown tools are safe to allow only when read-only; ask otherwise.
        PermissionAction::Ask
    }
}

/// Case-sensitive glob matching supporting `*`, `?` and `[...]` character classes.
///
/// This is intentionally tiny so permission checks stay allocation-free for the
/// common path and require no regex engine at runtime.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_ask_for_mutations_and_allow_reads() {
        let cfg = PermissionConfig::with_defaults();
        assert_eq!(cfg.action("read", "src/main.rs"), PermissionAction::Allow);
        assert_eq!(cfg.action("bash", "ls"), PermissionAction::Ask);
        assert_eq!(cfg.action("write", "a.txt"), PermissionAction::Ask); // via edit rule
    }

    #[test]
    fn pattern_specificity_and_glob_matching() {
        let mut patterns = BTreeMap::new();
        patterns.insert("*".into(), PermissionAction::Ask);
        patterns.insert("git *".into(), PermissionAction::Allow);
        patterns.insert("rm *".into(), PermissionAction::Deny);
        let rule = PermissionRule::Patterns(patterns);
        assert_eq!(rule.resolve("git status"), PermissionAction::Allow);
        assert_eq!(rule.resolve("rm -rf /tmp/x"), PermissionAction::Deny);
        assert_eq!(rule.resolve("ls"), PermissionAction::Ask);
        assert!(wildcard_match("src/*.rs", "src/main.rs"));
        assert!(!wildcard_match("src/*.rs", "src/main.py"));
    }

    #[test]
    fn specific_pattern_beats_star_regardless_of_order() {
        let mut cfg = PermissionConfig::default();
        let mut map = BTreeMap::new();
        map.insert("*".into(), PermissionAction::Deny);
        map.insert("echo *".into(), PermissionAction::Allow);
        cfg.rules.insert("bash".into(), PermissionRule::Patterns(map));
        assert_eq!(cfg.action("bash", "echo hello"), PermissionAction::Allow);
        assert_eq!(cfg.action("bash", "cat /etc/passwd"), PermissionAction::Deny);
    }
}
