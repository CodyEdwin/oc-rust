//! Layered OpenCode-compatible configuration.
//!
//! Precedence (lowest to highest): legacy `~/.config/opencode`, `ocr`'s own
//! config directory, project `opencode.json[.jsonc]` / `ocr.json[.jsonc]`,
//! `OPENCODE_CONFIG_CONTENT` and `OCR_CONFIG_CONTENT`. Objects are deep-merged;
//! unknown keys are preserved so newer OpenCode documents still load.

use crate::jsonc::strip_jsonc;
use crate::paths::Paths;
use crate::permission::PermissionConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Agent used when neither `--agent`, `OCR_AGENT` nor `default_agent` selects one.
pub const DEFAULT_AGENT: &str = "autopilot";

/// How the assistant addresses the person it is helping unless configured otherwise.
pub const DEFAULT_USER_NAME: &str = "Cody Reichenbach";

/// Errors produced while reading configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// A configuration file could not be read.
    #[error("failed to read {path}: {source}")]
    Read {
        /// File that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// A configuration file was not valid JSON/JSONC.
    #[error("invalid JSON in {path}: {message}")]
    Parse {
        /// File that failed.
        path: PathBuf,
        /// Parser diagnostic.
        message: String,
    },
}

/// A model defined inline under `provider.<id>.models`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomModel {
    /// Display name shown by `ocr models`.
    pub name: Option<String>,
    /// Protocol override: `chat-completions`, `responses`, `messages`, `generate-content`.
    pub protocol: Option<String>,
    /// Context window in tokens.
    pub context: Option<u64>,
    /// Maximum output tokens.
    pub output: Option<u64>,
    /// Whether the model supports tool calling.
    pub tools: Option<bool>,
    /// Whether the model supports reasoning controls.
    pub reasoning: Option<bool>,
}

/// Provider-specific options used by OpenCode's provider configuration.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderOptions {
    /// Base URL override (camelCase in OpenCode configs).
    #[serde(alias = "baseURL")]
    pub base_url: Option<String>,
    /// API key override (camelCase in OpenCode configs).
    #[serde(alias = "apiKey")]
    pub api_key: Option<String>,
}

/// One provider entry under `provider`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    /// Base URL override.
    #[serde(alias = "baseURL")]
    pub base_url: Option<String>,
    /// API key override. Prefer environment variables or `ocr auth login`.
    #[serde(alias = "apiKey")]
    pub api_key: Option<String>,
    /// Protocol override for all models of this provider.
    pub protocol: Option<String>,
    /// Nested OpenCode-style options table.
    pub options: ProviderOptions,
    /// Custom model entries.
    pub models: BTreeMap<String, CustomModel>,
    /// Disable a provider inherited from an earlier configuration layer.
    pub disabled: Option<bool>,
}

impl ProviderConfig {
    /// Effective base URL from either `base_url` or `options.base_url`.
    pub fn effective_base_url(&self) -> Option<&str> {
        self.base_url
            .as_deref()
            .or(self.options.base_url.as_deref())
            .filter(|value| !value.is_empty())
    }

    /// Effective API key from either `api_key` or `options.api_key`.
    pub fn effective_api_key(&self) -> Option<&str> {
        self.api_key
            .as_deref()
            .or(self.options.api_key.as_deref())
            .filter(|value| !value.is_empty())
    }
}

/// Root configuration document.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Default model as `provider/model-id`.
    pub model: Option<String>,
    /// Cheap model for titles or summaries (reserved for future use).
    pub small_model: Option<String>,
    /// Name the assistant uses for the person it is talking to.
    pub user_name: String,
    /// Default agent when `--agent` and `OCR_AGENT` are absent.
    pub default_agent: String,
    /// Provider settings keyed by provider id.
    pub provider: BTreeMap<String, ProviderConfig>,
    /// Tool permission rules.
    pub permission: PermissionConfig,
    /// Extra instruction files or globs relative to the project directory.
    pub instructions: Vec<String>,
    /// Optional theme name (TUI falls back to a built-in palette).
    pub theme: Option<String>,
    /// TUI keybinding overrides keyed by command id (OpenCode's `keybinds` object).
    pub keybinds: BTreeMap<String, String>,
    /// Accepted for OpenCode config compatibility.
    pub share: Option<String>,
    /// Shell used by the `bash` tool and interactive shells (OpenCode's `shell`).
    /// An executable path or name; `None` keeps `sh -c`. `OCR_SHELL` overrides it.
    pub shell: Option<String>,
    /// Accepted for OpenCode config compatibility.
    pub autoupdate: Option<bool>,
    /// Unknown keys from newer OpenCode configs, preserved untouched.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: None,
            small_model: None,
            user_name: DEFAULT_USER_NAME.to_string(),
            default_agent: DEFAULT_AGENT.to_string(),
            provider: BTreeMap::new(),
            permission: PermissionConfig::with_defaults(),
            instructions: Vec::new(),
            theme: None,
            keybinds: BTreeMap::new(),
            share: None,
            shell: None,
            autoupdate: None,
            extra: BTreeMap::new(),
        }
    }
}

impl Config {
    /// Model selected by `OCR_MODEL`, then `model`, then the built-in Go default.
    pub fn selected_model(&self) -> String {
        if let Ok(value) = std::env::var("OCR_MODEL") {
            if !value.trim().is_empty() {
                return value.trim().to_string();
            }
        }
        self.model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "opencode-go/deepseek-v4.1-flash".to_string())
    }

    /// Agent selected by `OCR_AGENT`, then `default_agent`, then `autopilot`.
    pub fn selected_agent(&self) -> String {
        if let Ok(value) = std::env::var("OCR_AGENT") {
            if !value.trim().is_empty() {
                return value.trim().to_string();
            }
        }
        if self.default_agent.trim().is_empty() {
            DEFAULT_AGENT.to_string()
        } else {
            self.default_agent.trim().to_string()
        }
    }

    /// Name used when addressing the user, honouring `OCR_USER_NAME`.
    pub fn user_name(&self) -> String {
        if let Ok(value) = std::env::var("OCR_USER_NAME") {
            if !value.trim().is_empty() {
                return value.trim().to_string();
            }
        }
        if self.user_name.trim().is_empty() {
            DEFAULT_USER_NAME.to_string()
        } else {
            self.user_name.trim().to_string()
        }
    }

    /// Shell executable for the shell tool and child commands.
    ///
    /// Resolution order (matches upstream OpenCode's shell resolver):
    /// 1. `OCR_SHELL` — explicit `ocr` override.
    /// 2. config `shell` (OpenCode's `config.shell` key).
    /// 3. `$SHELL` — the user's login shell (`rsh`, `zsh`, `bash`, ...).
    /// 4. `sh` — POSIX fallback when no shell is configured.
    ///
    /// Returns the executable name or path to spawn with `-c`.
    pub fn shell_executable(&self) -> String {
        if let Ok(value) = std::env::var("OCR_SHELL") {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(configured) = self.shell.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return configured.to_string();
        }
        if let Some(login) = std::env::var("SHELL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            return login;
        }
        "sh".to_string()
    }
}

/// Load and merge every configuration layer for `cwd`.
pub fn load_config(cwd: &Path, paths: &Paths) -> Result<Config, ConfigError> {
    let mut merged = Value::Object(serde_json::Map::new());
    let mut files: Vec<PathBuf> = Vec::new();
    // Legacy OpenCode global config is the lowest-priority layer.
    if let Some(dir) = &paths.legacy_config_dir {
        if let Some(file) = first_existing(dir, &["opencode.json", "opencode.jsonc"]) {
            files.push(file);
        }
    }
    if let Some(file) = first_existing(&paths.config_dir, &["opencode.json", "opencode.jsonc"]) {
        files.push(file);
    }
    for name in ["opencode.json", "opencode.jsonc", "ocr.json", "ocr.jsonc"] {
        let candidate = cwd.join(name);
        if candidate.is_file() {
            files.push(candidate);
        }
    }
    for file in files {
        let value = read_file(&file)?;
        deep_merge(&mut merged, value);
    }
    for key in ["OPENCODE_CONFIG_CONTENT", "OCR_CONFIG_CONTENT"] {
        if let Ok(text) = std::env::var(key) {
            if !text.trim().is_empty() {
                let value: Value = serde_json::from_str(&text).map_err(|e| ConfigError::Parse {
                    path: PathBuf::from(format!("${key}")),
                    message: e.to_string(),
                })?;
                deep_merge(&mut merged, value);
            }
        }
    }
    // Validate the merged document as our typed config. Missing fields fall back to defaults.
    serde_json::from_value(merged).map_err(|e| ConfigError::Parse {
        path: cwd.to_path_buf(),
        message: e.to_string(),
    })
}

/// Read and parse one JSON or JSONC file.
pub fn read_file(path: &Path) -> Result<Value, ConfigError> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let cleaned = if path.extension().and_then(|e| e.to_str()) == Some("jsonc") {
        strip_jsonc(&text)
    } else {
        // Some OpenCode files use `.json` but still contain comments/trailing commas.
        strip_jsonc(&text)
    };
    serde_json::from_str(&cleaned).map_err(|e| ConfigError::Parse {
        path: path.to_path_buf(),
        message: e.to_string(),
    })
}

fn first_existing(dir: &Path, names: &[&str]) -> Option<PathBuf> {
    names.iter().map(|name| dir.join(name)).find(|p| p.is_file())
}

/// Recursively merge JSON objects; arrays and scalars from `overlay` replace `base`.
pub fn deep_merge(base: &mut Value, overlay: Value) {
    match (base, overlay) {
        (Value::Object(base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                match base_map.get_mut(&key) {
                    Some(existing) => deep_merge(existing, value),
                    None => {
                        base_map.insert(key, value);
                    }
                }
            }
        }
        (base_slot, overlay_value) => *base_slot = overlay_value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_select_autopilot_and_cody() {
        let cfg = Config::default();
        assert_eq!(cfg.selected_agent(), "autopilot");
        assert_eq!(cfg.user_name(), "Cody Reichenbach");
        assert_eq!(cfg.selected_model(), "opencode-go/deepseek-v4.1-flash");
    }

    #[test]
    fn deep_merge_keeps_unrelated_and_replaces_arrays() {
        let mut base = serde_json::json!({"a": {"b": 1, "c": 2}, "instructions": ["x"]});
        deep_merge(
            &mut base,
            serde_json::json!({"a": {"b": 9}, "instructions": ["y"]}),
        );
        assert_eq!(
            base,
            serde_json::json!({"a": {"b": 9, "c": 2}, "instructions": ["y"]})
        );
    }

    #[test]
    fn loads_project_over_global_and_parses_opencode_fields() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config_dir = root.join("home/config");
        let project = root.join("project");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(
            config_dir.join("opencode.json"),
            r#"{"model":"opencode-go/global","user_name":"Global Name","permission":{"bash":"allow"}}"#,
        )
        .unwrap();
        fs::write(
            project.join("opencode.jsonc"),
            r#"{
                // project settings win
                "model": "opencode-go/deepseek-v4.1-flash",
                "user_name": "Cody Reichenbach",
                "default_agent": "build",
                "permission": {"bash": {"git *": "allow", "*": "ask"}},
                "provider": {"opencode-go": {"options": {"baseURL": "https://example.test/go"}}},
                "unknown_future_key": true,
            }"#,
        )
        .unwrap();
        let paths = Paths {
            root: root.join("home"),
            config_dir: config_dir.clone(),
            data_dir: root.join("home/data"),
            cache_dir: root.join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        let cfg = load_config(&project, &paths).unwrap();
        assert_eq!(cfg.selected_model(), "opencode-go/deepseek-v4.1-flash");
        assert_eq!(cfg.user_name(), "Cody Reichenbach");
        assert_eq!(cfg.default_agent, "build");
        assert_eq!(
            cfg.provider["opencode-go"].effective_base_url(),
            Some("https://example.test/go")
        );
        assert!(cfg.extra.contains_key("unknown_future_key"));
        assert_eq!(
            cfg.permission.action("bash", "git status"),
            crate::permission::PermissionAction::Allow
        );
        assert_eq!(
            cfg.permission.action("bash", "rm -rf x"),
            crate::permission::PermissionAction::Ask
        );
        // The global config's permission for edit survives since project didn't override it.
        assert_eq!(
            cfg.permission.action("write", "x"),
            crate::permission::PermissionAction::Ask
        );
    }

    #[test]
    fn parses_keybind_overrides_from_opencode_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let config_dir = root.join("home/config");
        let project = root.join("project");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("opencode.json"),
            r#"{"keybinds":{"command_list":"ctrl+k","agent.list":"<leader>g"}}"#,
        )
        .unwrap();
        let paths = Paths {
            root: root.join("home"),
            config_dir,
            data_dir: root.join("home/data"),
            cache_dir: root.join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        let cfg = load_config(&project, &paths).unwrap();
        assert_eq!(
            cfg.keybinds.get("command_list").map(String::as_str),
            Some("ctrl+k")
        );
        assert_eq!(
            cfg.keybinds.get("agent.list").map(String::as_str),
            Some("<leader>g")
        );
    }

    /// Shell resolution: config `shell` wins over `$SHELL`, and an empty config
    /// falls back to `$SHELL` (the user's login shell, e.g. rsh) then `sh`.
    #[test]
    fn shell_executable_prefers_config_then_shell_env_then_sh() {
        // Config shell always wins when set.
        let cfg = Config {
            shell: Some("rsh".to_string()),
            ..Default::default()
        };
        assert_eq!(cfg.shell_executable(), "rsh");

        // With no config shell, $SHELL supplies the login shell.
        let saved_shell = std::env::var("SHELL").ok();
        std::env::set_var("SHELL", "/usr/local/bin/rsh");
        let empty = Config::default();
        assert_eq!(empty.shell_executable(), "/usr/local/bin/rsh");

        // No config and no $SHELL falls back to sh.
        std::env::remove_var("SHELL");
        // Only assert the fallback when OCR_SHELL is also unset in this process.
        if std::env::var("OCR_SHELL").is_err() {
            assert_eq!(Config::default().shell_executable(), "sh");
        }

        // Restore the environment for other tests in this binary.
        match saved_shell {
            Some(value) => std::env::set_var("SHELL", value),
            None => std::env::remove_var("SHELL"),
        }
    }
}
