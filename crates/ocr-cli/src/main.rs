//! `ocr` command line interface.
//!
//! Binary entry point for the low-memory Rust OpenCode implementation.
//! Application and tooling logic is Rust-only; author: Cody Reichenbach.

mod manage;
mod run;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use ocr_agent::AgentRuntime;
use ocr_auth::{build_http_client, AuthStore};
use ocr_config::{load_config, Config, Paths};
use ocr_provider::ProviderClient;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Command line arguments.
#[derive(Debug, Parser)]
#[command(
    name = "ocr",
    version,
    author = "Cody Reichenbach",
    about = "OpenCode, rebuilt in Rust for a fraction of the memory",
    long_about = "ocr is a standalone, low-memory Rust implementation of the OpenCode coding agent. It signs in with your OpenCode Go subscription through Console device OAuth, streams Go and provider models, runs tools with permissions, persists sessions, keeps always-on per-project memory, and includes an autopilot lifecycle workflow."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a single prompt headlessly (streams the answer to stdout).
    Run(RunArgs),
    /// Start the interactive terminal UI.
    Tui(TuiArgs),
    /// Manage OpenCode Console / provider credentials.
    Auth(AuthArgs),
    /// List available models from the Go catalog and configured providers.
    Models(ModelsArgs),
    /// List, inspect, rename, export or delete sessions.
    Sessions(SessionsArgs),
    /// Show local usage statistics.
    Stats(StatsArgs),
    /// List built-in and project agents.
    Agents,
    /// List, inspect and update tracked upstream OpenCode issues.
    Issues(IssuesArgs),
}

/// Arguments for `ocr issues`.
#[derive(Debug, Args)]
struct IssuesArgs {
    #[command(subcommand)]
    command: Option<IssuesCommand>,
    /// Show issues in every state (default: open and triaged).
    #[arg(long, global = true)]
    all: bool,
    /// Emit JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum IssuesCommand {
    /// List tracked issues (default when no subcommand is given).
    List,
    /// Show one issue in full.
    Show {
        /// Issue id, e.g. oc_0001.
        id: String,
    },
    /// Add a new issue report.
    Report {
        /// Short issue title.
        title: Vec<String>,
        /// What happened, what was expected, how to reproduce.
        #[arg(long, default_value = "")]
        detail: String,
        /// Problem kind: bug, ux, api or docs.
        #[arg(long, default_value = "bug")]
        kind: String,
        /// Optional upstream reference (file, URL, function or docs page).
        #[arg(long, default_value = "")]
        reference: String,
    },
    /// Update an issue: change status and/or append a note.
    Update {
        /// Issue id.
        id: String,
        /// New status: open, triaged, resolved or closed.
        #[arg(long)]
        status: Option<String>,
        /// Note to append.
        #[arg(long)]
        note: Option<String>,
    },
    /// Mark an issue resolved.
    Resolve {
        /// Issue id.
        id: String,
        /// Optional resolution note.
        #[arg(long)]
        note: Option<String>,
    },
    /// Reopen a resolved or closed issue.
    Reopen {
        /// Issue id.
        id: String,
    },
}

/// Arguments for `ocr run`.
#[derive(Debug, Args, Clone)]
pub struct RunArgs {
    /// Prompt text. If omitted, reads stdin.
    #[arg(value_name = "MESSAGE")]
    pub message: Vec<String>,
    /// Agent name (default: configured default, autopilot).
    #[arg(long, short = 'a')]
    pub agent: Option<String>,
    /// Model reference as provider/model-id.
    #[arg(long, short = 'm')]
    pub model: Option<String>,
    /// Resume an existing session id.
    #[arg(long, short = 's')]
    pub session: Option<String>,
    /// Continue the latest session for this directory.
    #[arg(long = "continue", short = 'c')]
    pub r#continue: bool,
    /// Auto-approve ask permissions (explicit deny rules still block).
    #[arg(long)]
    pub auto: bool,
    /// Maximum model/tool steps (default: unlimited like OpenCode; agent `steps` or a 10000 safety cap applies).
    #[arg(long)]
    pub max_steps: Option<usize>,
    /// Hide reasoning/thinking deltas (shown by default, like OpenCode's verbose view).
    #[arg(long)]
    pub no_thinking: bool,
    /// Only stream the final answer; suppress thinking, tool logs and the session summary.
    #[arg(long)]
    pub quiet: bool,
    /// Optional output token cap.
    #[arg(long)]
    pub max_tokens: Option<u32>,
    /// Optional sampling temperature.
    #[arg(long)]
    pub temperature: Option<f32>,
    /// Optional reasoning effort (low, medium, high, max).
    #[arg(long)]
    pub reasoning_effort: Option<String>,
}

/// Arguments for `ocr tui` and the bare `ocr` command.
#[derive(Debug, Args, Clone, Default)]
pub struct TuiArgs {
    /// Agent name (default: autopilot).
    #[arg(long, short = 'a')]
    pub agent: Option<String>,
    /// Model reference as provider/model-id.
    #[arg(long, short = 'm')]
    pub model: Option<String>,
    /// Resume a specific session id.
    #[arg(long, short = 's')]
    pub session: Option<String>,
    /// Continue the latest session for this directory (default when opening the TUI).
    #[arg(long = "continue", short = 'c')]
    pub r#continue: bool,
    /// Force a fresh session instead of resuming this directory's latest chat.
    #[arg(long, short = 'n')]
    pub new: bool,
    /// Auto-approve ask permissions.
    #[arg(long)]
    pub auto: bool,
}

/// Arguments for `ocr auth`.
#[derive(Debug, Args)]
struct AuthArgs {
    #[command(subcommand)]
    command: AuthCommand,
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Log in to OpenCode Console (device OAuth) or store an API key.
    Login {
        /// Integration: opencode (default), or a provider id for --key.
        provider: Option<String>,
        /// Store an API key instead of starting device OAuth.
        #[arg(long)]
        key: bool,
        /// Console server URL (default https://opencode.ai/console).
        #[arg(long)]
        server: Option<String>,
        /// Do not try to open the browser during device login.
        #[arg(long)]
        no_browser: bool,
    },
    /// List stored credentials without revealing secrets.
    List,
    /// Log out and revoke OAuth refresh tokens.
    Logout {
        /// Integration (default: opencode).
        provider: Option<String>,
    },
    /// Show details about a stored credential.
    Status {
        /// Integration (default: opencode).
        provider: Option<String>,
    },
    /// Fetch OpenCode Go usage limits.
    Usage,
}

/// Arguments for `ocr models`.
#[derive(Debug, Args)]
struct ModelsArgs {
    /// Only show one provider (for example opencode-go).
    #[arg(long, short = 'p')]
    provider: Option<String>,
    /// Ignore the cached Go catalog and refetch it.
    #[arg(long)]
    refresh: bool,
    /// Emit JSON.
    #[arg(long)]
    json: bool,
}

/// Arguments for `ocr sessions`.
#[derive(Debug, Args)]
struct SessionsArgs {
    #[command(subcommand)]
    command: Option<SessionsCommand>,
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// List sessions (default when no subcommand is given).
    #[command(alias = "ls")]
    List,
    /// Print a session as Markdown.
    Show {
        /// Session id.
        id: String,
    },
    /// Delete a session and its transcript.
    Delete {
        /// Session id.
        id: String,
    },
    /// Rename a session.
    Rename {
        /// Session id.
        id: String,
        /// New title (words are joined with spaces).
        title: Vec<String>,
    },
    /// Export a session as Markdown or JSON.
    Export {
        /// Session id.
        id: String,
        /// Output format: md (default) or json.
        #[arg(long, default_value = "md")]
        format: String,
        /// Write to a file instead of stdout.
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
}

/// Arguments for `ocr stats`.
#[derive(Debug, Args)]
struct StatsArgs {
    /// Emit JSON.
    #[arg(long)]
    json: bool,
}

/// Shared command context loaded once per invocation.
#[derive(Clone)]
pub(crate) struct Setup {
    pub workspace: PathBuf,
    pub paths: Paths,
    pub config: Config,
    pub auth: AuthStore,
    pub http: reqwest::Client,
}

impl Setup {
    fn load() -> Result<Self> {
        let cwd = std::env::current_dir().context("cannot determine current directory")?;
        let workspace = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        let paths = Paths::discover();
        let config = load_config(&workspace, &paths)?;
        paths
            .ensure_data_dirs()
            .context("cannot create ocr data directories")?;
        let auth = AuthStore::load(paths.auth_file())?;
        let http = build_http_client();
        Ok(Self {
            workspace,
            paths,
            config,
            auth,
            http,
        })
    }

    /// Build the full runtime (creates the workspace memory DB and loads agents).
    pub(crate) fn runtime(self) -> Result<AgentRuntime> {
        let auth = Arc::new(Mutex::new(self.auth));
        AgentRuntime::new(self.workspace, self.config, self.paths, auth, self.http).map_err(Into::into)
    }

    /// Lightweight provider client for catalog and usage commands.
    pub(crate) fn provider(&self) -> ProviderClient {
        ProviderClient::new(
            self.http.clone(),
            Arc::new(Mutex::new(self.auth.clone())),
            Arc::new(self.config.clone()),
            self.paths.clone(),
        )
    }
}

/// Rust ignores `SIGPIPE` by default, which turns `ocr ... | head` into a panic when the
/// reader closes early. Restore the Unix default so pipelines end quietly like normal CLIs.
#[cfg(unix)]
fn restore_sigpipe_default() {
    // SAFETY: setting a signal disposition to SIG_DFL is async-signal-safe and done once
    // before any threads, tasks or handlers are started.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe_default() {}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    restore_sigpipe_default();
    let cli = Cli::parse();
    if let Err(error) = execute(cli).await {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

async fn execute(cli: Cli) -> Result<()> {
    let command = cli.command.unwrap_or(Command::Tui(TuiArgs::default()));
    match command {
        Command::Run(args) => {
            let setup = Setup::load()?;
            run::execute(args, setup).await
        }
        Command::Tui(args) => execute_tui(args).await,
        Command::Auth(args) => {
            let setup = Setup::load()?;
            manage::auth(args.command, setup).await
        }
        Command::Models(args) => {
            let setup = Setup::load()?;
            manage::models(args.provider, args.refresh, args.json, setup).await
        }
        Command::Sessions(args) => {
            let setup = Setup::load()?;
            manage::sessions(args.command, &setup)
        }
        Command::Stats(args) => {
            let setup = Setup::load()?;
            manage::stats(args.json, &setup)
        }
        Command::Agents => {
            let setup = Setup::load()?;
            manage::agents(&setup)
        }
        Command::Issues(args) => {
            let setup = Setup::load()?;
            manage::issues(args, &setup)
        }
    }
}

async fn execute_tui(args: TuiArgs) -> Result<()> {
    let setup = Setup::load()?;
    let configured_agent = setup.config.selected_agent();
    let runtime = setup.runtime()?;
    let explicit_agent = args.agent.clone().filter(|a| !a.trim().is_empty());
    if let Some(agent) = &explicit_agent {
        // Validate the agent early for a clear error before touching the terminal.
        runtime.resolve_agent(agent)?;
    }

    // Opening `ocr` / `ocr tui` in a directory resumes its latest session so the whole
    // conversation loads immediately; `--new` starts fresh and `--session ID` picks one.
    let (session, agent) = if let Some(id) = &args.session {
        let session = runtime.load_session(id).map_err(|e| anyhow::anyhow!("{e}"))?;
        let agent = explicit_agent
            .or_else(|| session.meta.agent.clone())
            .filter(|a| runtime.resolve_agent(a).is_ok())
            .unwrap_or(configured_agent);
        (session, agent)
    } else if args.new {
        let agent = explicit_agent.unwrap_or(configured_agent);
        let session = runtime
            .create_session(&agent, args.model.as_deref())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        (session, agent)
    } else if let Some(meta) = runtime.session_store().latest_for(runtime.workspace()) {
        let session = runtime
            .load_session(&meta.id)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let agent = explicit_agent
            .or_else(|| meta.agent.clone())
            .filter(|a| runtime.resolve_agent(a).is_ok())
            .unwrap_or(configured_agent);
        (session, agent)
    } else {
        let agent = explicit_agent.unwrap_or(configured_agent);
        let session = runtime
            .create_session(&agent, args.model.as_deref())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        (session, agent)
    };

    let options = ocr_tui::TuiOptions {
        agent,
        model: args.model.clone(),
        auto_approve: args.auto.then_some(true),
    };
    ocr_tui::run_tui(runtime, session, options)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}
