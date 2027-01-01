//! Rust-only developer tooling for `oc-rust` (author: Cody Reichenbach).
//!
//! No Python, Node or shell helper scripts live in this repository. Run:
//! - `cargo xtask build [--release] [--jobs N]`
//! - `cargo xtask check` (fmt, clippy, tests, release build)
//! - `cargo xtask bench-memory [--compare-opencode]` (idle TUI peak RSS)
//! - `cargo xtask version [--verify | --bump minor|patch|major]` (see
//!   `docs/versioning.md`; the single place version changes are made)
//! - `cargo xtask release [--bump minor|patch] [--dry-run]` (bump, verify,
//!   commit, tag, push and verify the published artifact)

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod release;
mod version;

/// Default RSS ceiling for the idle interactive TUI.
const DEFAULT_TUI_LIMIT_MIB: f64 = 50.0;

#[derive(Debug, Parser)]
#[command(name = "xtask", about = "Build, check and benchmark tasks for oc-rust")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Build the workspace with the isolated cargo environment.
    Build {
        /// Build the release profile (default: debug).
        #[arg(long)]
        release: bool,
        /// Limit parallel rustc jobs (keeps compile memory low).
        #[arg(long, default_value_t = 2)]
        jobs: usize,
    },
    /// Show, verify or bump the workspace version (see docs/versioning.md).
    Version {
        /// Cross-check every surface that must agree: Cargo.toml, the crate
        /// manifests, Cargo.lock, CHANGELOG.md, the git tag and the built binary.
        #[arg(long)]
        verify: bool,
        /// Write the next version into Cargo.toml and roll CHANGELOG.md.
        #[arg(long, value_name = "major|minor|patch")]
        bump: Option<String>,
        /// Allow `--bump major` while the workspace is still 0.x.
        #[arg(long)]
        allow_major_zero: bool,
    },
    /// Cut a release: bump, roll the changelog, commit, tag, push, verify the artifact.
    Release {
        /// Which component to advance (default: minor, a whole wave).
        #[arg(long, value_name = "major|minor|patch", default_value = "minor")]
        bump: String,
        /// Allow `--bump major` while the workspace is still 0.x.
        #[arg(long)]
        allow_major_zero: bool,
        /// Print the sequence and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Skip the GitHub artifact download + checksum verification.
        #[arg(long)]
        skip_artifact: bool,
    },
    /// Run formatting check, clippy, tests and a release build.
    Check,
    /// Measure peak RSS of the idle interactive `ocr tui` in a real pseudo-terminal.
    BenchMemory {
        /// Path to the ocr binary (default target/release/ocr).
        #[arg(long)]
        ocr: Option<PathBuf>,
        /// Also measure the installed `opencode` CLI for comparison.
        #[arg(long)]
        compare_opencode: bool,
        /// Fail if the OCR TUI peak RSS exceeds this many MiB.
        #[arg(long, default_value_t = DEFAULT_TUI_LIMIT_MIB)]
        limit_mib: f64,
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Task::Build { release, jobs } => {
            let mut args = vec!["build".to_string(), "--workspace".to_string()];
            if release {
                args.push("--release".to_string());
            }
            run_cargo(&args, Some(jobs))
        }
        Task::Check => check(),
        Task::Version {
            verify,
            bump,
            allow_major_zero,
        } => {
            let mode = if let Some(kind) = bump {
                version::Mode::Bump {
                    kind: version::Bump::parse(&kind)?,
                    allow_major_zero,
                }
            } else if verify {
                version::Mode::Verify
            } else {
                version::Mode::Show
            };
            version::run(mode)
        }
        Task::BenchMemory {
            ocr,
            compare_opencode,
            limit_mib,
            json,
        } => bench_memory(ocr, compare_opencode, limit_mib, json),
        Task::Release {
            bump,
            allow_major_zero,
            dry_run,
            skip_artifact,
        } => release::run(release::Options {
            bump: version::Bump::parse(&bump)?,
            allow_major_zero,
            dry_run,
            skip_artifact,
        }),
    }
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

fn root_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn run_cargo(args: &[String], jobs: Option<usize>) -> Result<()> {
    let cargo = cargo_bin();
    let mut command = Command::new(&cargo);
    command.args(args).current_dir(root_dir());
    if let Some(jobs) = jobs {
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
    println!("+ cargo {}", args.join(" "));
    let status = command
        .status()
        .with_context(|| format!("failed to run {}", cargo.display()))?;
    if !status.success() {
        bail!("cargo {} failed with {status}", args.join(" "));
    }
    Ok(())
}

pub(crate) fn check() -> Result<()> {
    let cargo = cargo_bin().to_string_lossy().to_string();
    let steps: [(&str, Vec<String>); 4] = [
        (
            "fmt",
            vec![
                cargo.clone(),
                "fmt".into(),
                "--all".into(),
                "--".into(),
                "--check".into(),
            ],
        ),
        (
            "clippy",
            vec![
                cargo.clone(),
                "clippy".into(),
                "--workspace".into(),
                "--all-targets".into(),
                "--".into(),
                "-D".into(),
                "warnings".into(),
            ],
        ),
        ("test", vec![cargo.clone(), "test".into(), "--workspace".into()]),
        (
            "release build",
            vec![cargo, "build".into(), "--release".into(), "--workspace".into()],
        ),
    ];
    for (name, argv) in steps {
        println!("\n== {name}");
        run_cargo(&argv[1..], Some(2))?;
    }
    println!("\nall checks passed");
    Ok(())
}

struct TaskResult {
    name: &'static str,
    peak_rss_kib: u64,
    idle_rss_kib: u64,
    seconds: f64,
    cpu_seconds: f64,
    exit_code: i32,
}

fn cpu_seconds(usage: &libc::rusage) -> f64 {
    let user = usage.ru_utime.tv_sec as f64 + usage.ru_utime.tv_usec as f64 / 1_000_000.0;
    let system = usage.ru_stime.tv_sec as f64 + usage.ru_stime.tv_usec as f64 / 1_000_000.0;
    user + system
}

fn read_status_kib(pid: u32) -> (u64, u64) {
    // Returns (VmRSS, VmHWM) in KiB; (0,0) if the process is gone.
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return (0, 0);
    };
    let mut rss = 0;
    let mut hwm = 0;
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("VmRSS:") {
            rss = value
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        } else if let Some(value) = line.strip_prefix("VmHWM:") {
            hwm = value
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
        }
    }
    (rss, hwm)
}

fn code_from_status(status: i32) -> i32 {
    // wait status: exited -> high byte; signaled -> 128 + signal.
    let signal = status & 0x7f;
    if signal == 0 {
        (status >> 8) & 0xff
    } else {
        128 + signal
    }
}

/// Wait for a child with WNOHANG, sampling RSS. Returns (exit code, maxrss KiB, CPU seconds).
fn wait_sampling(pid: u32, mut on_sample: impl FnMut(u64, u64), timeout: Duration) -> (i32, u64, f64) {
    let start = Instant::now();
    let mut peak = 0u64;
    loop {
        let (rss, hwm) = read_status_kib(pid);
        if rss > 0 {
            peak = peak.max(hwm.max(rss));
            on_sample(rss, hwm);
        }
        let mut status = 0i32;
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::wait4(pid as libc::pid_t, &mut status, libc::WNOHANG, &mut usage) };
        if result == pid as libc::pid_t {
            let rusage_peak = (usage.ru_maxrss as u64).max(peak);
            return (code_from_status(status), rusage_peak, cpu_seconds(&usage));
        }
        if result < 0 {
            return (-1, peak, 0.0);
        }
        if start.elapsed() > timeout {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            let mut status = 0i32;
            let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
            let _ = unsafe { libc::wait4(pid as libc::pid_t, &mut status, 0, &mut usage) };
            return (137, (usage.ru_maxrss as u64).max(peak), cpu_seconds(&usage));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn bench_oneshot(name: &'static str, program: &Path, args: &[&str], cwd: &Path) -> Result<TaskResult> {
    let started = Instant::now();
    let child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))?;
    let pid = child.id();
    let (exit_code, peak, cpu) = wait_sampling(pid, |_, _| {}, Duration::from_secs(30));
    drop(child);
    Ok(TaskResult {
        name,
        peak_rss_kib: peak,
        idle_rss_kib: peak,
        seconds: started.elapsed().as_secs_f64(),
        cpu_seconds: cpu,
        exit_code,
    })
}

/// Pseudo-terminal pair for running interactive TUIs.
struct Pty {
    master: File,
    slave: File,
}

fn open_pty() -> Result<Pty> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let result = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if result != 0 {
        bail!("openpty failed: {}", std::io::Error::last_os_error());
    }
    Ok(Pty {
        master: unsafe { File::from_raw_fd(master) },
        slave: unsafe { File::from_raw_fd(slave) },
    })
}

fn set_nonblocking(fd: RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn bench_tui(
    name: &'static str,
    program: &Path,
    args: &[&str],
    cwd: &Path,
    home: &Path,
) -> Result<TaskResult> {
    let pty = open_pty()?;
    set_nonblocking(pty.master.as_raw_fd());
    // Duplicate the slave for stdin/stdout/stderr so the child has a controlling terminal.
    let make_stdio = |fd: RawFd| -> Result<Stdio> {
        let dup = unsafe { libc::dup(fd) };
        if dup < 0 {
            bail!("dup failed: {}", std::io::Error::last_os_error());
        }
        Ok(Stdio::from(unsafe { File::from_raw_fd(dup) }))
    };
    let stdin = make_stdio(pty.slave.as_raw_fd())?;
    let stdout = make_stdio(pty.slave.as_raw_fd())?;
    let stderr = make_stdio(pty.slave.as_raw_fd())?;
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .env("OCR_HOME", home)
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("NO_COLOR", "1")
        .env_remove("OCR_MODEL")
        .env_remove("OCR_AGENT")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("OCR_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);
    unsafe {
        command.pre_exec(|| {
            // New session + controlling tty so crossterm raw mode works.
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let started = Instant::now();
    let child = command
        .spawn()
        .with_context(|| format!("failed to start {}", program.display()))?;
    let pid = child.id();
    // Parent no longer needs the slave side.
    drop(pty.slave);
    let mut master = pty.master;
    let mut peak = 0u64;
    let mut last_rss = 0u64;
    let mut sent_quit = false;
    let mut exit_code = -1;
    let mut rusage_peak = 0u64;
    let mut cpu = 0.0f64;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        let (rss, hwm) = read_status_kib(pid);
        if rss > 0 {
            last_rss = rss;
            peak = peak.max(hwm.max(rss));
        }
        // Drain terminal output so the child never blocks writing.
        let mut sink = [0u8; 8192];
        loop {
            match master.read(&mut sink) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        if !sent_quit && start.elapsed() > Duration::from_millis(1200) {
            let _ = master.write_all(b"/quit\r");
            let _ = master.flush();
            sent_quit = true;
        }
        let mut status = 0i32;
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let result = unsafe { libc::wait4(pid as libc::pid_t, &mut status, libc::WNOHANG, &mut usage) };
        if result == pid as libc::pid_t {
            exit_code = code_from_status(status);
            rusage_peak = usage.ru_maxrss as u64;
            cpu = cpu_seconds(&usage);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if exit_code < 0 {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
        let mut status = 0i32;
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        let _ = unsafe { libc::wait4(pid as libc::pid_t, &mut status, 0, &mut usage) };
        exit_code = 137;
        rusage_peak = usage.ru_maxrss as u64;
        cpu = cpu_seconds(&usage);
    }
    drop(child);
    drop(master);
    Ok(TaskResult {
        name,
        peak_rss_kib: peak.max(rusage_peak),
        idle_rss_kib: last_rss,
        seconds: started.elapsed().as_secs_f64(),
        cpu_seconds: cpu,
        exit_code,
    })
}

/// Default memory gate reused by `cargo xtask release`: the same benchmark a
/// human would run, at the 50 MiB idle ceiling, so a release cannot skip it.
pub(crate) fn bench_memory_defaults() -> Result<()> {
    bench_memory(None, false, DEFAULT_TUI_LIMIT_MIB, false)
}

fn bench_memory(ocr: Option<PathBuf>, compare_opencode: bool, limit_mib: f64, json: bool) -> Result<()> {
    let root = root_dir();
    let ocr = ocr.unwrap_or_else(|| root.join("target/release/ocr"));
    if !ocr.is_file() {
        bail!(
            "{} does not exist; run `cargo xtask build --release` first",
            ocr.display()
        );
    }
    let bench_home = std::env::temp_dir().join(format!("ocr-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&bench_home);
    fs::create_dir_all(&bench_home)?;

    let tui = bench_tui("ocr_tui", &ocr, &["tui"], &root, &bench_home)?;
    let version = bench_oneshot("ocr_version", &ocr, &["--version"], &root)?;
    let mut results = vec![tui, version];
    if compare_opencode {
        if let Some(opencode) = find_on_path("opencode") {
            let home = bench_home.join("opencode-home");
            fs::create_dir_all(&home)?;
            // Measure the startup baseline (does not touch OCR sessions).
            results.push(bench_oneshot(
                "opencode_version",
                &opencode,
                &["--version"],
                &root,
            )?);
            // Best-effort interactive sample; only included when OpenCode exits cleanly on /quit.
            match bench_tui("opencode_tui", &opencode, &[], &root, &home) {
                Ok(sample) if sample.exit_code == 0 => results.push(sample),
                Ok(sample) => eprintln!(
                    "note: opencode TUI reached {:.1} MiB before not exiting cleanly within the sample window (exit {})",
                    sample.peak_rss_kib as f64 / 1024.0,
                    sample.exit_code
                ),
                Err(error) => eprintln!("note: skipped opencode TUI sample: {error}"),
            }
        } else {
            eprintln!("warning: opencode was not found on PATH; skipping comparison");
        }
    }
    let _ = fs::remove_dir_all(&bench_home);

    let ocr_tui = results.iter().find(|r| r.name == "ocr_tui").unwrap();
    let peak_mib = ocr_tui.peak_rss_kib as f64 / 1024.0;
    if json {
        let value = serde_json::json!({
            "limitMiB": limit_mib,
            "pass": peak_mib <= limit_mib,
            "results": results.iter().map(|r| serde_json::json!({
                "name": r.name,
                "peakRssKiB": r.peak_rss_kib,
                "idleRssKiB": r.idle_rss_kib,
                "seconds": r.seconds,
                "cpuSeconds": r.cpu_seconds,
                "exitCode": r.exit_code,
            })).collect::<Vec<_>>()
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "{:<18} {:>12} {:>12} {:>12} {:>8} {:>6}",
            "TARGET", "PEAK RSS", "IDLE RSS", "CPU TIME", "WALL", "EXIT"
        );
        for result in &results {
            println!(
                "{:<18} {:>9.1} MiB {:>9.1} MiB {:>9.3}s {:>7.2}s {:>6}",
                result.name,
                result.peak_rss_kib as f64 / 1024.0,
                result.idle_rss_kib as f64 / 1024.0,
                result.cpu_seconds,
                result.seconds,
                result.exit_code
            );
        }
        println!(
            "limit: {limit_mib:.0} MiB -> {} ({peak_mib:.1} MiB)",
            if peak_mib <= limit_mib { "PASS" } else { "FAIL" }
        );
    }
    if ocr_tui.exit_code != 0 {
        bail!(
            "ocr tui did not exit cleanly (code {})\nPTY check failed",
            ocr_tui.exit_code
        );
    }
    if peak_mib > limit_mib {
        bail!("ocr tui peak RSS {peak_mib:.1} MiB exceeds limit {limit_mib:.0} MiB");
    }
    Ok(())
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
