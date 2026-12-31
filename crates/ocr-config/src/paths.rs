//! XDG-aware paths for configuration, data and cache files.
//!
//! `OCR_HOME` is the single override used by tests and by the memory benchmark:
//! when set, everything lives below that directory and no user configuration is
//! touched. Without it, standard XDG locations under `ocr` are used.

use std::env;
use std::path::PathBuf;

/// All directories `ocr` reads from or writes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Root directory when `OCR_HOME` is set (otherwise the user's home).
    pub root: PathBuf,
    /// Configuration files (`opencode.json`, `AGENTS.md`).
    pub config_dir: PathBuf,
    /// Sessions and credentials.
    pub data_dir: PathBuf,
    /// Model catalog cache and other disposable files.
    pub cache_dir: PathBuf,
    /// Optional OpenCode config directory read for compatibility.
    pub legacy_config_dir: Option<PathBuf>,
    /// True when `OCR_HOME` selected an isolated root.
    pub isolated: bool,
}

impl Paths {
    /// Discover paths from `OCR_HOME`, `XDG_*` and `HOME`.
    pub fn discover() -> Self {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));

        // Tests and benchmarks use OCR_HOME to stay completely isolated.
        if let Some(root) = env::var_os("OCR_HOME").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            return Self {
                config_dir: root.join("config"),
                data_dir: root.join("data"),
                cache_dir: root.join("cache"),
                root,
                legacy_config_dir: None,
                isolated: true,
            };
        }

        let config_home = xdg_dir("XDG_CONFIG_HOME", &home.join(".config"));
        let data_home = xdg_dir("XDG_DATA_HOME", &home.join(".local/share"));
        let cache_home = xdg_dir("XDG_CACHE_HOME", &home.join(".cache"));
        Self {
            root: home.clone(),
            config_dir: config_home.join("ocr"),
            data_dir: data_home.join("ocr"),
            cache_dir: cache_home.join("ocr"),
            legacy_config_dir: Some(config_home.join("opencode")),
            isolated: false,
        }
    }

    /// Credential file (`auth.json`, mode 0600 when written by ocr).
    pub fn auth_file(&self) -> PathBuf {
        self.data_dir.join("auth.json")
    }

    /// Directory holding one `.json` metadata and one `.jsonl` message file per session.
    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    /// Cached Go model catalog.
    pub fn go_models_cache(&self) -> PathBuf {
        self.cache_dir.join("go-models.json")
    }

    /// Ensure the writable data directories exist.
    pub fn ensure_data_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.data_dir)?;
        std::fs::create_dir_all(self.sessions_dir())?;
        std::fs::create_dir_all(&self.cache_dir)?;
        Ok(())
    }
}

/// Read an XDG directory variable, falling back to the standard home-relative path.
fn xdg_dir(var: &str, fallback: &std::path::Path) -> PathBuf {
    match env::var_os(var).filter(|v| !v.is_empty()) {
        Some(value) => PathBuf::from(value),
        None => fallback.to_path_buf(),
    }
}

/// Default OpenCode Console server used for device login and Console APIs.
pub const DEFAULT_CONSOLE_URL: &str = "https://opencode.ai/console";

/// Default OpenCode Go inference base (without a protocol suffix).
pub const DEFAULT_GO_BASE_URL: &str = "https://opencode.ai/inference/go";

/// OAuth client id used by the OpenCode CLI; Console binds refresh/revoke to it.
pub const OAUTH_CLIENT_ID: &str = "opencode-cli";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_home_derives_all_directories() {
        // Construct directly to avoid mutating process-wide environment variables in tests.
        let root = PathBuf::from("/tmp/ocr-test");
        let paths = Paths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            root: root.clone(),
            legacy_config_dir: None,
            isolated: true,
        };
        assert_eq!(paths.auth_file(), root.join("data/auth.json"));
        assert_eq!(paths.sessions_dir(), root.join("data/sessions"));
        assert_eq!(paths.go_models_cache(), root.join("cache/go-models.json"));
    }
}
