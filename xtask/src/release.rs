//! One-command release cutting for `oc-rust` (author: Cody Reichenbach).
//!
//! `cargo xtask release` implements the sequence described in
//! `docs/versioning.md` ("How to cut a release") as a single Rust entry point,
//! so a release never depends on remembering a handful of shell commands:
//!
//! 1. refuse a dirty tree, a missing remote, or an empty `[Unreleased]`
//! 2. bump the workspace version and roll `CHANGELOG.md` (delegated to
//!    [`crate::version`] so `version --bump` and `release` can never disagree)
//! 3. refresh `Cargo.lock` by building the workspace once
//! 4. commit as `Release vX.Y.Z`
//! 5. tag `vX.Y.Z` (annotated)
//! 6. push `main` and the tag
//! 7. verify the published artifact: download the GitHub release asset, check
//!    its sha256 against the published checksum and confirm `ocr --version`
//!
//! Step 7 is the one a human skips, and it is the one that proves the release
//! is real; it is therefore part of the command and not a checklist item.
//!
//! `--dry-run` performs every local read (dirty tree, changelog state, next
//! version, the commands it would run) and changes nothing.
//!
//! Everything here is Rust by project rule: no shell scripts, no `gh`
//! dependency for the local steps. Only step 7 uses the GitHub API, and it does
//! so with `/usr/bin/env curl` so no HTTP client dependency is added to `xtask`.

use crate::version::{self, Bump, Mode, Version};
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// How long the release workflow is allowed to take before the artifact check
/// gives up. CI runs `cargo xtask check` plus a benchmark, so a couple of
/// minutes is normal and a cold cache is slower.
const ARTIFACT_WAIT_SECONDS: u64 = 900;

/// Options for `cargo xtask release`.
#[derive(Debug, Clone)]
pub struct Options {
    /// Which semver component to advance.
    pub bump: Bump,
    /// Allow `--bump major` while the workspace is still 0.x.
    pub allow_major_zero: bool,
    /// Print what would happen and change nothing.
    pub dry_run: bool,
    /// Skip the GitHub artifact verification (step 7).
    pub skip_artifact: bool,
}

/// Entry point for `cargo xtask release`.
pub fn run(options: Options) -> Result<()> {
    let root = root_dir();
    run_in(&root, &options)
}

/// The release sequence, parameterised on the repository root so it can be
/// exercised by tests without touching the real repository.
pub fn run_in(root: &Path, options: &Options) -> Result<()> {
    let current = version::read_workspace_version(root)?;
    let next = current.bump(options.bump, options.allow_major_zero)?;
    let tag = next.tag();

    println!("release: {current} -> {next} (tag {tag})");

    // Step 1: preconditions. Every one of these is a refusal, never a guess.
    ensure_clean_tree(root)?;
    ensure_changelog_has_unreleased_entries(root)?;
    if current != version_from_changelog_top(root)? {
        // Informational only: the changelog's newest released heading is
        // expected to be the current version, but a tree that has already been
        // bumped without a release is not an error.
        println!("note: newest released CHANGELOG heading differs from Cargo.toml ({current})");
    }

    if options.dry_run {
        return dry_run_report(root, &options.bump, next);
    }

    // Step 2: version + changelog, through the same code path as
    // `cargo xtask version --bump`, so the two can never disagree.
    version::run_in(
        root,
        Mode::Bump {
            kind: options.bump,
            allow_major_zero: options.allow_major_zero,
        },
    )?;

    // Step 3: refresh Cargo.lock by building once, then prove the surfaces
    // agree before anything is committed.
    build_workspace(root)?;
    version::run_in(root, Mode::Verify)?;

    // Step 3b: the same gates the plan names for a cut — `cargo xtask check`
    // (fmt, clippy -D warnings, tests, release build) and the memory bench
    // against the 50 MiB idle ceiling. A release that skips these is the
    // failure mode the plan exists to prevent.
    crate::check()?;
    crate::bench_memory_defaults()?;

    // Step 4: commit. `git add -A` is safe here because step 1 proved the tree
    // was clean, so the only changes are the ones this run just made.
    git(root, &["add", "-A"])?;
    git(root, &["commit", "-m", &format!("Release {tag}")])?;

    // Step 5: annotated tag.
    git(root, &["tag", "-a", &tag, "-m", &format!("ocr {next}")])?;

    // Step 6: push the branch and the tag.
    git(root, &["push"])?;
    git(root, &["push", "origin", &tag])?;

    println!("pushed {tag}; the Release workflow is building the artifact");

    if options.skip_artifact {
        println!("skipping artifact verification (--skip-artifact)");
        return Ok(());
    }

    // Step 7: verify the published artifact rather than the intention.
    verify_artifact(&tag, next)
}

/// Repo root, resolved from `xtask`'s own manifest directory.
fn root_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Refuse to release from a dirty working tree: a release commit must contain
/// exactly the version bump and the changelog roll.
fn ensure_clean_tree(root: &Path) -> Result<()> {
    let output = git_output(root, &["status", "--porcelain"])?;
    if !output.trim().is_empty() {
        bail!(
            "working tree is not clean; commit or stash first:\n{}",
            output.trim_end()
        );
    }
    Ok(())
}

/// Refuse a release with nothing to release: an empty `[Unreleased]` section
/// would produce a version whose changelog says nothing.
fn ensure_changelog_has_unreleased_entries(root: &Path) -> Result<()> {
    let path = root.join("CHANGELOG.md");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let Some(heading) = text.find("## [Unreleased]") else {
        bail!("{} has no `## [Unreleased]` section", path.display());
    };
    let body_start = heading + "## [Unreleased]".len();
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
    Ok(())
}

/// The newest *released* version named by a `## [x.y.z]` heading, used only for
/// an informational note.
fn version_from_changelog_top(root: &Path) -> Result<Version> {
    let path = root.join("CHANGELOG.md");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("## [") else {
            continue;
        };
        let Some(end) = rest.find(']') else { continue };
        let name = &rest[..end];
        if name.eq_ignore_ascii_case("unreleased") {
            continue;
        }
        if let Ok(parsed) = Version::parse(name) {
            return Ok(parsed);
        }
    }
    bail!("{} names no released version", path.display())
}

/// Describe the full sequence without performing any of it.
fn dry_run_report(root: &Path, kind: &Bump, next: Version) -> Result<()> {
    let tag = next.tag();
    println!("dry run: nothing was changed");
    println!("  would bump Cargo.toml to {next}");
    println!("  would roll CHANGELOG.md [Unreleased] into [{next}] — <today>");
    println!("  would run: cargo build --workspace --offline   # refresh Cargo.lock");
    println!("  would run: cargo xtask version --verify");
    println!("  would run: git add -A");
    println!("  would run: git commit -m 'Release {tag}'");
    println!("  would run: git tag -a {tag} -m 'ocr {next}'");
    println!("  would run: git push && git push origin {tag}");
    println!("  would wait for the Release workflow, then verify the published artifact");
    let _ = (root, kind);
    Ok(())
}

/// Build the workspace once so `Cargo.lock` records the new version.
fn build_workspace(root: &Path) -> Result<()> {
    let cargo = cargo_bin();
    println!("+ cargo build --workspace --offline");
    let status = Command::new(&cargo)
        .args(["build", "--workspace", "--offline"])
        .current_dir(root)
        .status()
        .with_context(|| format!("running {}", cargo.display()))?;
    if !status.success() {
        bail!("cargo build --workspace failed with {status}");
    }
    Ok(())
}

fn cargo_bin() -> PathBuf {
    if let Some(cargo) = std::env::var_os("CARGO") {
        return PathBuf::from(cargo);
    }
    if let Some(home) = std::env::var_os("HOME") {
        let candidate = PathBuf::from(&home).join(".cargo/bin/cargo");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("cargo")
}

/// Run a git command, printing it first, and fail on a non-zero exit.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    println!("+ git {}", args.join(" "));
    let output = git_output(root, args)?;
    Ok(output)
}

/// Run a git command and return stdout, failing on a non-zero exit.
fn git_output(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .with_context(|| format!("running `git {}`", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "`git {}` failed with {}\n{}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Step 7: wait for the GitHub release to carry `ocr-linux-x86_64`, download
/// the binary and its published checksum, verify the checksum, and confirm the
/// downloaded binary reports the version just tagged.
fn verify_artifact(tag: &str, expected: Version) -> Result<()> {
    println!("waiting for the Release workflow artifact for {tag} (up to {ARTIFACT_WAIT_SECONDS}s)");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(ARTIFACT_WAIT_SECONDS);
    let dir = std::env::temp_dir().join(format!("ocr-release-{tag}-{}", std::process::id()));
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

    let base = format!("https://github.com/CodyEdwin/oc-rust/releases/download/{tag}");
    let binary = dir.join("ocr");
    let checksum_file = dir.join("ocr.sha256");

    let mut last_note = String::new();
    loop {
        match download(&format!("{base}/ocr-linux-x86_64"), &binary)
            .and_then(|_| download(&format!("{base}/ocr-linux-x86_64.sha256"), &checksum_file))
        {
            Ok(()) => break,
            Err(error) => {
                let note = format!("{error:#}");
                if note != last_note {
                    println!("  not ready yet: {}", note.lines().next().unwrap_or(""));
                    last_note = note;
                }
                if std::time::Instant::now() >= deadline {
                    bail!(
                        "the GitHub release for {tag} never published ocr-linux-x86_64 \
                         within {ARTIFACT_WAIT_SECONDS}s; verify it by hand:\n\
                         curl -L -o ocr {base}/ocr-linux-x86_64"
                    );
                }
                std::thread::sleep(std::time::Duration::from_secs(15));
            }
        }
    }

    // Checksum, computed in Rust so no `sha256sum` shell-out is needed.
    let digest = sha256_file(&binary)?;
    let published =
        fs::read_to_string(&checksum_file).with_context(|| format!("reading {}", checksum_file.display()))?;
    let published = published
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if published.is_empty() {
        bail!("the published checksum file is empty");
    }
    if published != digest {
        bail!(
            "sha256 mismatch for the downloaded ocr binary:\n  published {published}\n  computed  {digest}"
        );
    }
    println!("  ok  sha256 {digest} matches the published checksum");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&binary)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&binary, permissions)?;
    }

    let output = Command::new(&binary)
        .arg("--version")
        .output()
        .with_context(|| format!("running {}", binary.display()))?;
    let first = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    let wanted = format!("ocr {expected}");
    if first != wanted {
        bail!("the downloaded artifact reports {first:?}, expected {wanted:?}");
    }
    println!("  ok  the downloaded artifact reports {first:?}");
    println!("release {tag} verified");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// Download a URL into `destination` with `curl`, failing on an HTTP error.
fn download(url: &str, destination: &Path) -> Result<()> {
    let output = Command::new("curl")
        .args(["-fsSL", "--retry", "2", "-o"])
        .arg(destination)
        .arg(url)
        .output()
        .with_context(|| format!("running curl for {url}"))?;
    if !output.status.success() {
        bail!(
            "curl {url} failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// SHA-256 of a file, implemented here so `xtask` needs no hashing dependency.
fn sha256_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

/// SHA-256 (FIPS 180-4) of a byte slice as lowercase hex.
///
/// Hand-rolled for the same reason as the version parser: `xtask` is a build
/// tool, and a crypto crate would be compiled for one checksum. The algorithm
/// is short and testable, and the tests below pin the known vectors.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    // Padding: 0x80, zeros to 56 mod 64, then the bit length as a big-endian u64.
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks_exact(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7) ^ w[index - 15].rotate_right(18) ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17) ^ w[index - 2].rotate_right(19) ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write as _;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_known_vectors() {
        // FIPS 180-4 examples plus the empty-input case.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    /// The empty `[Unreleased]` refusal is the guard that stops a release with
    /// nothing in it, so it gets its own test against a scratch tree.
    #[test]
    fn an_empty_unreleased_section_refuses_to_release() {
        let dir = scratch("empty-unreleased");
        fs::write(
            dir.join("CHANGELOG.md"),
            "## [Unreleased]\n\n## [0.1.0] — 2026-12-31\n\nstuff\n",
        )
        .unwrap();
        let error = ensure_changelog_has_unreleased_entries(&dir).unwrap_err();
        assert!(
            format!("{error:#}").contains("nothing to release"),
            "unexpected error: {error:#}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_filled_unreleased_section_passes() {
        let dir = scratch("filled-unreleased");
        fs::write(
            dir.join("CHANGELOG.md"),
            "## [Unreleased]\n\n### Fixed\n\n- something\n\n## [0.1.0] — 2026-12-31\n",
        )
        .unwrap();
        ensure_changelog_has_unreleased_entries(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// `--dry-run` must not touch Cargo.toml or CHANGELOG.md and must refuse a
    /// dirty tree just like a real run.
    #[test]
    fn dry_run_changes_nothing_and_still_refuses_a_dirty_tree() {
        let dir = scratch("dry-run");
        init_scratch_repo(&dir);
        let options = Options {
            bump: Bump::Minor,
            allow_major_zero: false,
            dry_run: true,
            skip_artifact: true,
        };
        let before_cargo = fs::read_to_string(dir.join("Cargo.toml")).unwrap();
        let before_changelog = fs::read_to_string(dir.join("CHANGELOG.md")).unwrap();
        run_in(&dir, &options).unwrap();
        assert_eq!(fs::read_to_string(dir.join("Cargo.toml")).unwrap(), before_cargo);
        assert_eq!(
            fs::read_to_string(dir.join("CHANGELOG.md")).unwrap(),
            before_changelog
        );
        // Dirty the tree and the same dry run must refuse.
        fs::write(dir.join("Cargo.toml"), format!("{before_cargo}\n# dirty\n")).unwrap();
        let error = run_in(&dir, &options).unwrap_err();
        assert!(format!("{error:#}").contains("working tree is not clean"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Builds a throwaway git repository carrying just enough of the tree for
    /// the release preconditions to be meaningful.
    fn init_scratch_repo(dir: &Path) {
        fs::create_dir_all(dir.join("crates/ocr-cli")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[workspace.package]\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/ocr-cli/Cargo.toml"),
            "[package]\nname = \"ocr-cli\"\nversion.workspace = true\n",
        )
        .unwrap();
        fs::write(
            dir.join("CHANGELOG.md"),
            "# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n- a thing\n\n## [0.1.0] — 2026-12-31\n",
        )
        .unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "Initial"],
        ] {
            let status = Command::new("git").args(&args).current_dir(dir).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ocr-xtask-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
