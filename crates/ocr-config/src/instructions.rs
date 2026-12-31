//! Discovery of project and global instruction files (`AGENTS.md`).
//!
//! Files are read once at startup. Each file is capped at 64 KiB so a stray
//! giant file cannot inflate the process's memory or the prompt.

use crate::config::Config;
use crate::paths::Paths;
use globset::{Glob, GlobSetBuilder};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum bytes read from a single instruction file.
pub const MAX_INSTRUCTION_BYTES: usize = 64 * 1024;
/// Maximum number of configured instruction files expanded from `config.instructions`.
const MAX_CONFIGURED_FILES: usize = 24;

/// One instruction document supplied to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFile {
    /// Path shown in prompts and logs.
    pub path: String,
    /// File contents (possibly truncated at a valid UTF-8 boundary).
    pub content: String,
}

/// Discover global, ancestor and configured instruction files for `cwd`.
///
/// Order is global first, then ancestor `AGENTS.md` from outermost to closest,
/// then configured `instructions` entries. Duplicate canonical paths are skipped.
pub fn discover_instructions(cwd: &Path, paths: &Paths, config: &Config) -> Vec<InstructionFile> {
    let mut out = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    // Global instructions.
    let mut global = vec![paths.config_dir.join("AGENTS.md")];
    if let Some(legacy) = &paths.legacy_config_dir {
        global.push(legacy.join("AGENTS.md"));
    }
    for file in global {
        push_file(&file, &mut out, &mut seen);
    }

    // Project instructions: walk ancestors from the filesystem root towards cwd.
    let mut ancestors: Vec<&Path> = cwd.ancestors().collect();
    ancestors.reverse();
    for dir in ancestors {
        push_file(&dir.join("AGENTS.md"), &mut out, &mut seen);
        // OCR-specific override file next to AGENTS.md.
        push_file(&dir.join("OCR.md"), &mut out, &mut seen);
    }

    // Extra files/globs from config.instructions.
    let mut count = 0usize;
    for entry in &config.instructions {
        if count >= MAX_CONFIGURED_FILES {
            break;
        }
        let base = cwd.join(entry);
        if base.is_file() {
            if push_file(&base, &mut out, &mut seen) {
                count += 1;
            }
            continue;
        }
        if base.is_dir() {
            for file in ["AGENTS.md", "README.md", "CLAUDE.md"] {
                if count < MAX_CONFIGURED_FILES && push_file(&base.join(file), &mut out, &mut seen) {
                    count += 1;
                }
            }
            continue;
        }
        // Glob relative to cwd.
        if entry.contains(['*', '?', '[']) {
            if let Ok(pattern) = Glob::new(entry) {
                let mut builder = GlobSetBuilder::new();
                builder.add(pattern);
                if let Ok(set) = builder.build() {
                    let mut matches = Vec::new();
                    collect_matches(cwd, cwd, &set, &mut matches, 0);
                    matches.sort();
                    for file in matches {
                        if count >= MAX_CONFIGURED_FILES {
                            break;
                        }
                        if push_file(&file, &mut out, &mut seen) {
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    out
}

fn collect_matches(root: &Path, dir: &Path, set: &globset::GlobSet, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 8 || out.len() >= MAX_CONFIGURED_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if matches!(
                name.as_ref(),
                ".git" | "node_modules" | "target" | ".opencode" | ".ocr"
            ) {
                continue;
            }
            collect_matches(root, &path, set, out, depth + 1);
        } else if let Ok(rel) = path.strip_prefix(root) {
            if set.is_match(rel) {
                out.push(path);
            }
        }
    }
}

fn push_file(file: &Path, out: &mut Vec<InstructionFile>, seen: &mut BTreeSet<PathBuf>) -> bool {
    if !file.is_file() {
        return false;
    }
    let key = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !seen.insert(key) {
        return false;
    }
    let Ok(bytes) = fs::read(file) else { return false };
    let truncated = bytes.len() > MAX_INSTRUCTION_BYTES;
    let slice = if truncated {
        &bytes[..MAX_INSTRUCTION_BYTES]
    } else {
        &bytes[..]
    };
    let content = String::from_utf8_lossy(slice).trim().to_string();
    if content.is_empty() {
        return false;
    }
    let mut path = file.display().to_string();
    if truncated {
        path.push_str(" (truncated)");
    }
    out.push(InstructionFile { path, content });
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_global_ancestor_and_configured_instructions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let project = root.join("repo");
        let nested = project.join("packages/app");
        fs::create_dir_all(&nested).unwrap();
        let config_dir = root.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(config_dir.join("AGENTS.md"), "global rule").unwrap();
        fs::write(project.join("AGENTS.md"), "project rule").unwrap();
        fs::write(nested.join("AGENTS.md"), "nested rule").unwrap();
        fs::write(nested.join("EXTRA.md"), "extra rule").unwrap();
        fs::write(nested.join("IGNORED.md"), "ignored").unwrap();

        let paths = Paths {
            root: root.to_path_buf(),
            config_dir,
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        let config = Config {
            instructions: vec!["EXTRA.md".into()],
            ..Default::default()
        };
        let files = discover_instructions(&nested, &paths, &config);
        let paths_seen: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert!(paths_seen.iter().any(|p| p.ends_with("config/AGENTS.md")));
        assert!(paths_seen.iter().any(|p| p.ends_with("repo/AGENTS.md")));
        assert!(paths_seen.iter().any(|p| p.ends_with("app/AGENTS.md")));
        assert!(paths_seen.iter().any(|p| p.ends_with("EXTRA.md")));
        assert!(!paths_seen.iter().any(|p| p.ends_with("IGNORED.md")));
        // Global comes before project, project before nested.
        let pos = |suffix: &str| files.iter().position(|f| f.path.ends_with(suffix)).unwrap();
        assert!(pos("config/AGENTS.md") < pos("repo/AGENTS.md"));
        assert!(pos("repo/AGENTS.md") < pos("app/AGENTS.md"));
    }
}
