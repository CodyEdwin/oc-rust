//! Version management for `oc-rust` (author: Cody Reichenbach).
//!
//! The workspace version lives in exactly one hand-edited place:
//! `Cargo.toml` under `[workspace.package]`. Every crate inherits it with
//! `version.workspace = true`, so a bump is one number plus the changelog.
//!
//! This module implements `cargo xtask version`:
//! - no flags: print the current version and the candidate next bumps
//! - `--verify`: cross-check every surface that must agree (Cargo.toml,
//!   the crate manifests, Cargo.lock, CHANGELOG heading + link reference,
//!   the git tag and optionally the built binary's `--version`)
//! - `--bump minor|patch|major`: write the new version into `Cargo.toml` and
//!   roll `[Unreleased]` in `CHANGELOG.md` into a dated release section
//!
//! Nothing here shells out to a script: the plan in `docs/versioning.md`
//! requires all release logic to be Rust inside `xtask`.

use anyhow::{bail, Context, Result};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A `MAJOR.MINOR.PATCH` version. Pre-release suffixes are deliberately not
/// modelled: `docs/versioning.md` says this project does not use them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Parse `X.Y.Z`, rejecting anything else (including `v` prefixes and
    /// pre-release suffixes) so a typo cannot silently become a version.
    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.trim().split('.').collect();
        if parts.len() != 3 {
            bail!("version {text:?} is not MAJOR.MINOR.PATCH");
        }
        let mut numbers = [0u64; 3];
        for (slot, part) in numbers.iter_mut().zip(&parts) {
            *slot = part
                .parse()
                .with_context(|| format!("version {text:?} has a non-numeric part {part:?}"))?;
        }
        Ok(Self {
            major: numbers[0],
            minor: numbers[1],
            patch: numbers[2],
        })
    }

    /// The next version for a bump word. `major` is refused below `1.0.0`
    /// unless `allow_major_zero` is set, because the plan reserves `1.0.0`
    /// for when the CLI, config schema and session format are stable.
    pub fn bump(self, kind: Bump, allow_major_zero: bool) -> Result<Self> {
        match kind {
            Bump::Minor => Ok(Self {
                major: self.major,
                minor: self.minor + 1,
                patch: 0,
            }),
            Bump::Patch => Ok(Self {
                patch: self.patch + 1,
                ..self
            }),
            Bump::Major => {
                if self.major == 0 && !allow_major_zero {
                    bail!(
                        "refusing to bump {self} to 1.0.0: 1.0.0 means the CLI, config schema \
                         and session format are declared stable (see docs/versioning.md). \
                         Bump minor for a wave, or patch for a fix release."
                    );
                }
                Ok(Self {
                    major: self.major + 1,
                    minor: 0,
                    patch: 0,
                })
            }
        }
    }

    /// The git tag for this version.
    pub fn tag(self) -> String {
        format!("v{self}")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Which semver component to advance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bump {
    Major,
    Minor,
    Patch,
}

impl Bump {
    pub fn parse(text: &str) -> Result<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "major" => Ok(Bump::Major),
            "minor" => Ok(Bump::Minor),
            "patch" => Ok(Bump::Patch),
            other => bail!("unknown bump {other:?}: expected major, minor or patch"),
        }
    }
}

/// What `cargo xtask version` should do.
pub enum Mode {
    /// Print the current version and the candidate next versions.
    Show,
    /// Cross-check every version surface and fail on the first mismatch.
    Verify,
    /// Write the new version into `Cargo.toml` and `CHANGELOG.md`.
    Bump { kind: Bump, allow_major_zero: bool },
}

/// Workspace root (the parent of the `xtask` crate).
fn root_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read the workspace version out of `Cargo.toml` `[workspace.package]`.
///
/// A tiny hand-rolled scan is deliberate: this file is ours and adding a TOML
/// parser dependency to `xtask` would cost compile time and binary size for a
/// single string.
pub fn read_workspace_version(root: &Path) -> Result<Version> {
    let path = root.join("Cargo.toml");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut in_workspace_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_workspace_package = trimmed == "[workspace.package]";
            continue;
        }
        if in_workspace_package {
            if let Some(rest) = trimmed.strip_prefix("version") {
                let rest = rest.trim_start();
                if let Some(value) = rest.strip_prefix('=') {
                    return Version::parse(value.trim().trim_matches('"'));
                }
            }
        }
    }
    bail!("no version found under [workspace.package] in {}", path.display())
}

/// Replace the `[workspace.package]` version in `Cargo.toml` in place,
/// preserving every other line byte-for-byte.
fn write_workspace_version(root: &Path, version: Version) -> Result<()> {
    let path = root.join("Cargo.toml");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut out = String::with_capacity(text.len());
    let mut in_workspace_package = false;
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_workspace_package = trimmed == "[workspace.package]";
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_workspace_package && !replaced {
            if let Some(rest) = trimmed.strip_prefix("version") {
                if rest.trim_start().starts_with('=') {
                    out.push_str(&format!("version = \"{version}\"\n"));
                    replaced = true;
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        bail!(
            "no version line to replace under [workspace.package] in {}",
            path.display()
        );
    }
    fs::write(&path, out).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Roll `CHANGELOG.md` for a release: rename the top `## [Unreleased]`
/// heading to `## [x.y.z] — DATE`, open a fresh empty `## [Unreleased]`
/// above it, and add the link reference at the bottom.
fn roll_changelog(root: &Path, version: Version, date: &str) -> Result<()> {
    let path = root.join("CHANGELOG.md");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    if !text.contains("## [Unreleased]") {
        bail!("{} has no `## [Unreleased]` section to roll", path.display());
    }
    // An empty Unreleased section means there is nothing to release.
    let body_start = text.find("## [Unreleased]").unwrap() + "## [Unreleased]".len();
    let body_end = text[body_start..]
        .find("\n## ")
        .map(|offset| body_start + offset)
        .unwrap_or(text.len());
    if text[body_start..body_end].trim().is_empty() {
        bail!(
            "`## [Unreleased]` in {} is empty: there is nothing to release",
            path.display()
        );
    }
    let rolled = text.replacen(
        "## [Unreleased]",
        &format!("## [Unreleased]\n\n## [{version}] — {date}"),
        1,
    );
    // Add the link reference next to the existing ones at the bottom.
    let link = format!("[{version}]: https://github.com/CodyEdwin/oc-rust/releases/tag/v{version}");
    let updated = if rolled.contains(&format!("[{version}]:")) {
        rolled
    } else {
        let trimmed = rolled.trim_end().to_string();
        format!("{trimmed}\n{link}\n")
    };
    fs::write(&path, updated).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// Every crate manifest must inherit the workspace version rather than pin
/// its own, so a bump propagates once.
fn check_crate_manifests(root: &Path) -> Result<usize> {
    let crates_dir = root.join("crates");
    let mut checked = 0;
    for entry in fs::read_dir(&crates_dir).with_context(|| format!("reading {}", crates_dir.display()))? {
        let entry = entry?;
        let manifest = entry.path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = fs::read_to_string(&manifest)?;
        if !text.contains("version.workspace = true") && !text.contains("version.workspace=true") {
            bail!(
                "{} does not inherit the workspace version; use `version.workspace = true`",
                manifest.display()
            );
        }
        checked += 1;
    }
    if checked == 0 {
        bail!("no crate manifests found under {}", crates_dir.display());
    }
    Ok(checked)
}

/// `Cargo.lock` must record the workspace members at the same version.
fn check_lockfile(root: &Path, version: Version) -> Result<()> {
    let path = root.join("Cargo.lock");
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(()); // no lockfile yet: nothing to disagree with
    };
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        if *line != "[[package]]" {
            continue;
        }
        // The next few lines carry name/version for this package.
        let mut name = None;
        let mut found = None;
        for follow in lines.iter().skip(index + 1).take(4) {
            if let Some(value) = follow.strip_prefix("name = ") {
                name = Some(value.trim().trim_matches('"').to_string());
            } else if let Some(value) = follow.strip_prefix("version = ") {
                found = Some(value.trim().trim_matches('"').to_string());
            }
        }
        let (Some(name), Some(found)) = (name, found) else {
            continue;
        };
        if name.starts_with("ocr-") && found != version.to_string() {
            bail!(
                "Cargo.lock records {name} {found} but Cargo.toml says {version}; \
                 run `cargo build --workspace --offline` to refresh the lockfile"
            );
        }
    }
    Ok(())
}

/// The changelog must have a released heading and link reference for the
/// current version (the `[Unreleased]` section is expected to exist too).
fn check_changelog(root: &Path, version: Version) -> Result<()> {
    let path = root.join("CHANGELOG.md");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    if !text.contains("## [Unreleased]") {
        bail!("{} has no `## [Unreleased]` section", path.display());
    }
    if !text.contains(&format!("## [{version}]")) {
        bail!(
            "{} has no `## [{version}]` section; roll the changelog before releasing",
            path.display()
        );
    }
    if !text.contains(&format!("[{version}]:")) {
        bail!("{} has no link reference for {version}", path.display());
    }
    Ok(())
}

/// Check the git tag for the current version. A tag is only required once the
/// release has been cut, so this reports rather than fails when the tag is
/// absent.
fn check_tag(root: &Path, version: Version) -> Result<Option<String>> {
    let output = Command::new("git")
        .args(["tag", "--list", &version.tag()])
        .current_dir(root)
        .output()
        .context("running git tag")?;
    if !output.status.success() {
        return Ok(None);
    }
    let listed = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(if listed.is_empty() { None } else { Some(listed) })
}

/// Run the built binary and check the first line of `--version`.
fn check_binary(root: &Path, version: Version) -> Result<Option<String>> {
    let binary = root.join("target/release/ocr");
    if !binary.is_file() {
        return Ok(None);
    }
    let output = Command::new(&binary)
        .arg("--version")
        .current_dir(root)
        .output()
        .with_context(|| format!("running {}", binary.display()))?;
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let expected = format!("ocr {version}");
    if first != expected {
        bail!("{} reports {first:?}, expected {expected:?}", binary.display());
    }
    Ok(Some(first))
}

/// Run one `cargo xtask version` mode.
pub fn run(mode: Mode) -> Result<()> {
    run_in(&root_dir(), mode)
}

/// The same modes, parameterised on the repository root so `release.rs` can
/// drive an identical bump/verify sequence on another tree (its own tests use
/// this) without a second implementation drifting out of sync.
pub fn run_in(root: &Path, mode: Mode) -> Result<()> {
    match mode {
        Mode::Show => show(root),
        Mode::Verify => verify(root),
        Mode::Bump {
            kind,
            allow_major_zero,
        } => bump(root, kind, allow_major_zero),
    }
}

fn show(root: &Path) -> Result<()> {
    let current = read_workspace_version(root)?;
    println!("current: {current} (tag {})", current.tag());
    println!("next patch: {}", current.bump(Bump::Patch, false)?);
    println!("next minor: {}", current.bump(Bump::Minor, false)?);
    match current.bump(Bump::Major, false) {
        Ok(next) => println!("next major: {next}"),
        Err(_) => println!("next major: reserved until the CLI, config and session format are stable"),
    }
    Ok(())
}

fn verify(root: &Path) -> Result<()> {
    let version = read_workspace_version(root)?;
    println!("version: {version}");
    let crates = check_crate_manifests(root)?;
    println!("  ok  {crates} crate manifests inherit version.workspace = true");
    check_lockfile(root, version)?;
    println!("  ok  Cargo.lock matches {version}");
    check_changelog(root, version)?;
    println!("  ok  CHANGELOG.md has a [{version}] section and link reference");
    match check_tag(root, version)? {
        Some(tag) => println!("  ok  git tag {tag} exists"),
        None => println!("  ..  git tag {} not cut yet", version.tag()),
    }
    match check_binary(root, version)? {
        Some(line) => println!("  ok  target/release/ocr --version prints {line:?}"),
        None => println!("  ..  target/release/ocr not built yet"),
    }
    println!("all version surfaces agree");
    Ok(())
}

fn bump(root: &Path, kind: Bump, allow_major_zero: bool) -> Result<()> {
    let current = read_workspace_version(root)?;
    let next = current.bump(kind, allow_major_zero)?;
    let date = today_utc();
    write_workspace_version(root, next)?;
    println!("Cargo.toml: {current} -> {next}");
    roll_changelog(root, next, &date)?;
    println!("CHANGELOG.md: rolled [Unreleased] into [{next}] — {date}");
    println!(
        "next: cargo build --workspace --offline   # refresh Cargo.lock\n\
         then: cargo xtask version --verify\n\
         then: git commit -am 'Release {}' && git tag -a {} -m 'ocr {}' && git push && git push --tags",
        next.tag(),
        next.tag(),
        next
    );
    Ok(())
}

/// Today's date in UTC as `YYYY-MM-DD`, computed from the Unix clock so
/// `xtask` does not need a date/time crate dependency.
fn today_utc() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = seconds.div_euclid(86_400);
    // Civil date from days since the Unix epoch (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_semver_triple() {
        assert_eq!(
            Version::parse("0.2.3").unwrap(),
            Version {
                major: 0,
                minor: 2,
                patch: 3
            }
        );
        assert!(Version::parse("0.2").is_err());
        assert!(Version::parse("v0.2.3").is_err());
        assert!(Version::parse("0.2.3-rc.1").is_err());
    }

    #[test]
    fn bumps_each_component() {
        let start = Version::parse("0.1.4").unwrap();
        assert_eq!(start.bump(Bump::Patch, false).unwrap().to_string(), "0.1.5");
        assert_eq!(start.bump(Bump::Minor, false).unwrap().to_string(), "0.2.0");
        assert!(start.bump(Bump::Major, false).is_err());
        assert_eq!(start.bump(Bump::Major, true).unwrap().to_string(), "1.0.0");
    }

    #[test]
    fn today_is_an_iso_date() {
        let date = today_utc();
        assert_eq!(date.len(), 10, "{date}");
        assert_eq!(date.matches('-').count(), 2, "{date}");
    }
}
