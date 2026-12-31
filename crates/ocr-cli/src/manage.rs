//! `auth`, `models`, `sessions`, `stats` and `agents` command implementations.

use crate::{AuthCommand, IssuesArgs, IssuesCommand, SessionsCommand, Setup};
use anyhow::{bail, Context, Result};
use ocr_auth::{start_device_login, wait_for_device_login, Credential};
use ocr_config::load_agents;
use ocr_memory::MemoryStore;
use ocr_session::SessionStore;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{IsTerminal, Read};
use std::process::{Command as ProcessCommand, Stdio};

fn canonical_integration(name: Option<&str>) -> String {
    match name.unwrap_or("opencode").trim().to_lowercase().as_str() {
        "" | "opencode" | "opencode-go" | "go" | "opencode-console" | "console" => "opencode".to_string(),
        other => other.to_string(),
    }
}

/// Run an `ocr auth` subcommand.
pub async fn auth(command: AuthCommand, mut setup: Setup) -> Result<()> {
    match command {
        AuthCommand::Login {
            provider,
            key,
            server,
            no_browser,
        } => {
            let integration = canonical_integration(provider.as_deref());
            if key {
                let secret = if std::io::stdin().is_terminal() {
                    rpassword::prompt_password("API key: ").context("failed to read API key")?
                } else {
                    let mut buffer = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buffer)
                        .context("failed to read API key from stdin")?;
                    buffer.trim().to_string()
                };
                if secret.trim().is_empty() {
                    bail!("API key cannot be empty");
                }
                setup
                    .auth
                    .set_api_key(&integration, secret.trim(), server.as_deref())?;
                println!(
                    "Stored API key for `{integration}` in {}",
                    setup.auth.path().display()
                );
                if integration == "opencode" {
                    println!("You can now run `ocr models` or `ocr run \"...\"`.");
                }
                return Ok(());
            }
            if integration != "opencode" {
                bail!("device login is only available for OpenCode Console (`opencode`); use `--key` for other providers");
            }
            let login = start_device_login(&setup.http, server.as_deref()).await?;
            println!("Open this URL to authorize ocr with your OpenCode account:");
            println!("  {}", login.code.verification_uri_complete);
            println!("Enter code: {}", login.code.user_code);
            if !no_browser {
                open_browser(&login.code.verification_uri_complete);
            }
            println!("Waiting for approval in OpenCode Console...");
            let credential = wait_for_device_login(&setup.http, &login).await?;
            let (email, org) = match &credential {
                Credential::OAuth { metadata, .. } => (metadata.email.clone(), metadata.org_name.clone()),
                _ => (None, None),
            };
            setup.auth.set_credential("opencode", credential)?;
            println!(
                "Logged in{} — your OpenCode Go subscription is now connected.{}\nCredentials stored in {} (mode 0600).",
                email.map(|e| format!(" as {e}")).unwrap_or_default(),
                org.map(|o| format!(" Organization: {o}.")).unwrap_or_default(),
                setup.auth.path().display()
            );
            Ok(())
        }
        AuthCommand::List => {
            if setup.auth.is_empty() {
                println!("No credentials stored. Run `ocr auth login opencode` to connect your OpenCode Go subscription.");
                return Ok(());
            }
            println!(
                "{:<12} {:<7} {:<28} {:<20} {:<24} SERVER",
                "INTEGRATION", "TYPE", "ACCOUNT", "ORGANIZATION", "EXPIRES"
            );
            for (integration, credential) in setup.auth.iter() {
                let (kind, account, org, expires, server) = match credential {
                    Credential::OAuth {
                        expires_at, metadata, ..
                    } => {
                        let expiry = chrono::DateTime::from_timestamp(*expires_at, 0)
                            .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
                            .unwrap_or_else(|| "?".into());
                        let expired = if *expires_at < chrono::Utc::now().timestamp() {
                            " (expired)"
                        } else {
                            ""
                        };
                        (
                            "oauth",
                            metadata.email.clone().unwrap_or_else(|| "-".into()),
                            metadata.org_name.clone().unwrap_or_else(|| "-".into()),
                            format!("{expiry}{expired}"),
                            metadata.server.clone().unwrap_or_else(|| "-".into()),
                        )
                    }
                    Credential::ApiKey { metadata, .. } => (
                        "api_key",
                        "-".into(),
                        metadata.org_name.clone().unwrap_or_else(|| "-".into()),
                        "no expiry".into(),
                        metadata.server.clone().unwrap_or_else(|| "-".into()),
                    ),
                };
                println!("{integration:<12} {kind:<7} {account:<28} {org:<20} {expires:<24} {server}");
            }
            Ok(())
        }
        AuthCommand::Logout { provider } => {
            let integration = canonical_integration(provider.as_deref());
            if setup.auth.logout(&setup.http, &integration).await? {
                println!("Logged out of `{integration}` and removed local credentials.");
            } else {
                println!("No credential stored for `{integration}`.");
            }
            Ok(())
        }
        AuthCommand::Status { provider } => {
            let integration = canonical_integration(provider.as_deref());
            let Some(credential) = setup.auth.credential(&integration).cloned() else {
                println!("Not logged in to `{integration}`. Run `ocr auth login opencode`.");
                return Ok(());
            };
            println!("Integration: {integration}");
            match credential {
                Credential::OAuth {
                    expires_at, metadata, ..
                } => {
                    println!("Type: OpenCode Console account (OAuth device flow)");
                    println!("Account: {}", metadata.email.as_deref().unwrap_or("-"));
                    println!("Organization: {}", metadata.org_name.as_deref().unwrap_or("-"));
                    println!("Organization id: {}", metadata.org_id.as_deref().unwrap_or("-"));
                    println!("Server: {}", metadata.server.as_deref().unwrap_or("-"));
                    let expiry = chrono::DateTime::from_timestamp(expires_at, 0)
                        .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                        .unwrap_or_else(|| "unknown".into());
                    println!("Access token expires: {expiry} (auto-refreshes when needed)");
                }
                Credential::ApiKey { metadata, .. } => {
                    println!("Type: API key (secret hidden)");
                    println!("Server: {}", metadata.server.as_deref().unwrap_or("-"));
                }
            }
            println!("Credentials file: {} (mode 0600)", setup.auth.path().display());
            Ok(())
        }
        AuthCommand::Usage => {
            let provider = setup.provider();
            let usage = provider.go_usage().await?;
            println!("{}", format_usage(&usage));
            Ok(())
        }
    }
}

fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "cmd"
    } else {
        "xdg-open"
    };
    let mut command = ProcessCommand::new(program);
    if cfg!(target_os = "windows") {
        command.args(["/C", "start", ""]);
    }
    let _ = command
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn format_usage(value: &Value) -> String {
    let Some(usage) = value.get("usage") else {
        return serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    };
    let mut lines = vec!["OpenCode Go usage".to_string()];
    let mut any = false;
    for key in ["rolling", "weekly", "monthly"] {
        if let Some(meter) = usage.get(key) {
            any = true;
            let status = meter.get("status").and_then(Value::as_str).unwrap_or("?");
            let percent = meter
                .get("percent")
                .and_then(Value::as_f64)
                .map(|p| format!("{p:.0}%"))
                .unwrap_or_else(|| "?".into());
            let resets = meter
                .get("resetsAt")
                .or_else(|| meter.get("resets_at"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            lines.push(format!(
                "- {key:<8} {percent:>5}  status={status}  resets={resets}"
            ));
        }
    }
    if !any {
        return serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    }
    lines.join("\n")
}

/// Run `ocr models`.
pub async fn models(provider_filter: Option<String>, refresh: bool, json: bool, setup: Setup) -> Result<()> {
    let provider = setup.provider();
    let catalog = provider.catalog(refresh).await;
    for warning in &catalog.warnings {
        eprintln!("warning: {warning}");
    }
    let filter = provider_filter.map(|p| p.to_lowercase());
    let models: Vec<&ocr_provider::Model> = catalog
        .models
        .iter()
        .filter(|m| filter.as_deref().map(|p| m.provider == p).unwrap_or(true))
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"models": models, "warnings": catalog.warnings})
            )?
        );
        return Ok(());
    }
    if models.is_empty() {
        println!(
            "No models found{}. Run `ocr models` to see providers, or check provider/model config.",
            filter.map(|p| format!(" for provider `{p}`")).unwrap_or_default()
        );
        return Ok(());
    }
    let mut current = "";
    for model in models {
        if model.provider != current {
            current = &model.provider;
            println!("\n{}:", current);
        }
        let reasoning = if model.reasoning { " · reasoning" } else { "" };
        let cost = match (model.cost_input, model.cost_output) {
            (Some(input), Some(output)) => format!(" · ${input:.2}/${output:.2} per M"),
            _ => String::new(),
        };
        println!(
            "  {:<42} {:<10} ctx={:<9} out={:<7} {}{}{}",
            format!("{}/{}", model.provider, model.id),
            format!("[{}]", model.protocol.as_str()),
            model.context_limit,
            model.output_limit,
            model.name,
            reasoning,
            cost
        );
    }
    println!("\nDefault model: {}", setup.config.selected_model());
    Ok(())
}

/// Run `ocr sessions`.
pub fn sessions(command: Option<SessionsCommand>, setup: &Setup) -> Result<()> {
    let store = SessionStore::new(&setup.paths);
    match command.unwrap_or(SessionsCommand::List) {
        SessionsCommand::List => {
            let sessions = store.list();
            if sessions.is_empty() {
                println!("No sessions yet. Run `ocr run \"...\"` or `ocr tui`.");
                return Ok(());
            }
            println!(
                "{:<36} {:<16} {:>5} {:>10}  {:<28} TITLE",
                "ID", "UPDATED", "MSGS", "TOKENS", "MODEL"
            );
            for meta in sessions {
                let updated = meta
                    .updated_at
                    .get(..16)
                    .unwrap_or(&meta.updated_at)
                    .replace('T', " ");
                let title: String = meta.title.chars().take(60).collect();
                println!(
                    "{:<36} {:<16} {:>5} {:>10}  {:<28} {}",
                    meta.id,
                    updated,
                    meta.message_count,
                    meta.tokens.total(),
                    meta.model
                        .as_deref()
                        .unwrap_or("-")
                        .chars()
                        .take(28)
                        .collect::<String>(),
                    title
                );
            }
            Ok(())
        }
        SessionsCommand::Show { id } => {
            print!("{}", store.export_markdown(&id)?);
            Ok(())
        }
        SessionsCommand::Delete { id } => {
            if store.delete(&id)? {
                println!("Deleted session {id}.");
                Ok(())
            } else {
                bail!("session not found: {id}")
            }
        }
        SessionsCommand::Rename { id, title } => {
            let title = title.join(" ");
            if title.trim().is_empty() {
                bail!("new title cannot be empty");
            }
            let meta = store.rename(&id, &title)?;
            println!("Renamed {} to \"{}\".", meta.id, meta.title);
            Ok(())
        }
        SessionsCommand::Export { id, format, output } => {
            let content = match format.to_lowercase().as_str() {
                "md" | "markdown" => store.export_markdown(&id)?,
                "json" => store.export_json(&id)?,
                other => bail!("unsupported export format `{other}` (use md or json)"),
            };
            match output {
                Some(path) => {
                    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                        std::fs::create_dir_all(parent)
                            .with_context(|| format!("cannot create {}", parent.display()))?;
                    }
                    std::fs::write(&path, content)
                        .with_context(|| format!("cannot write {}", path.display()))?;
                    println!("Exported session {id} to {}", path.display());
                }
                None => {
                    print!("{content}");
                    if !content.ends_with('\n') {
                        println!();
                    }
                }
            }
            Ok(())
        }
    }
}

/// Run `ocr stats`.
pub fn stats(json: bool, setup: &Setup) -> Result<()> {
    let store = SessionStore::new(&setup.paths);
    let stats = store.stats();
    let memory = MemoryStore::open(&setup.workspace, &setup.paths)?;
    let mem_status = memory.status()?;
    if json {
        let by_model: BTreeMap<&str, usize> = stats.by_model.iter().map(|(m, n)| (m.as_str(), *n)).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "sessions": stats.sessions,
                "messages": stats.messages,
                "tokens": stats.tokens,
                "by_model": by_model,
                "memory": {
                    "total": mem_status.total,
                    "pinned": mem_status.pinned,
                    "archived": mem_status.archived,
                    "db": mem_status.db_path,
                    "project_key": mem_status.project_key
                }
            }))?
        );
        return Ok(());
    }
    println!("ocr statistics");
    println!("Sessions: {}", stats.sessions);
    println!("Messages: {}", stats.messages);
    println!(
        "Tokens: {} total (input={}, output={}, cache_read={}, cache_write={})",
        stats.tokens.total(),
        stats.tokens.input_tokens,
        stats.tokens.output_tokens,
        stats.tokens.cache_read_tokens,
        stats.tokens.cache_write_tokens
    );
    if stats.by_model.is_empty() {
        println!("Models: none yet");
    } else {
        println!("Models:");
        for (model, count) in &stats.by_model {
            println!("  {model} — {count} session(s)");
        }
    }
    println!(
        "Memory: {} active · {} pinned · {} archived · db {}",
        mem_status.total, mem_status.pinned, mem_status.archived, mem_status.db_path
    );
    Ok(())
}

/// Run `ocr agents`.
pub fn agents(setup: &Setup) -> Result<()> {
    let agents = load_agents(&setup.workspace, &setup.paths, &setup.config);
    let default = setup.config.selected_agent();
    println!(
        "Default agent: {default} · assistant addresses you as {} · sessions in {}",
        setup.config.user_name(),
        setup.paths.sessions_dir().display()
    );
    for agent in &agents {
        let marker = if agent.name == default { "*" } else { " " };
        let origin = if agent.builtin { "built-in" } else { "custom" };
        let flags = format!(
            "{}{}",
            if agent.auto_approve { ", auto-approve" } else { "" },
            if agent.allows_tool("lifecycle") {
                ", lifecycle"
            } else {
                ""
            }
        );
        println!(
            "{marker} {:<10} [{}, {}{}] — {}",
            agent.name, agent.mode, origin, flags, agent.description
        );
    }
    Ok(())
}

/// Run `ocr issues` to list, inspect, add, resolve or reopen tracked issues.
pub fn issues(args: IssuesArgs, setup: &Setup) -> Result<()> {
    let mut store = ocr_tools::IssueStore::open(&setup.paths)?;
    match args.command {
        None | Some(IssuesCommand::List) => {
            let listed = if args.all {
                store.list(None)
            } else {
                store.active()
            };
            if args.json {
                println!("{}", serde_json::to_string_pretty(&listed)?);
                return Ok(());
            }
            if listed.is_empty() {
                println!("No tracked OpenCode issues.");
                return Ok(());
            }
            println!("{}", store.render(&listed));
            Ok(())
        }
        Some(IssuesCommand::Show { id }) => {
            let Some(issue) = store.show(&id) else {
                return Err(anyhow::anyhow!(
                    "no issue `{id}` (run `ocr issues list` to see tracked ids)"
                ));
            };
            if args.json {
                println!("{}", serde_json::to_string_pretty(&issue)?);
                return Ok(());
            }
            println!("{}", store.render(std::slice::from_ref(&issue)));
            Ok(())
        }
        Some(IssuesCommand::Report {
            title,
            detail,
            kind,
            reference,
        }) => {
            let kind = ocr_tools::IssueKind::parse(&kind)
                .ok_or_else(|| anyhow::anyhow!("unknown kind `{kind}` (bug, ux, api or docs)"))?;
            let title = title.join(" ");
            let workspace = setup.workspace.display().to_string();
            let outcome = store.report(&title, &detail, kind, &reference, &workspace, None)?;
            if outcome.duplicate {
                println!(
                    "Already tracked as {}.\n\n{}",
                    outcome.issue.id,
                    store.render(std::slice::from_ref(&outcome.issue))
                );
            } else {
                println!(
                    "Tracked as {}.\n\n{}",
                    outcome.issue.id,
                    store.render(std::slice::from_ref(&outcome.issue))
                );
            }
            Ok(())
        }
        Some(IssuesCommand::Update { id, status, note }) => {
            let status = match status {
                Some(value) => Some(ocr_tools::IssueStatus::parse(&value).ok_or_else(|| {
                    anyhow::anyhow!("unknown status `{value}` (open, triaged, resolved, closed)")
                })?),
                None => None,
            };
            let issue = store.update(&id, status, note.as_deref())?;
            println!("{}", store.render(std::slice::from_ref(&issue)));
            Ok(())
        }
        Some(IssuesCommand::Resolve { id, note }) => {
            let issue = store.update(&id, Some(ocr_tools::IssueStatus::Resolved), note.as_deref())?;
            println!("Resolved.\n\n{}", store.render(std::slice::from_ref(&issue)));
            Ok(())
        }
        Some(IssuesCommand::Reopen { id }) => {
            let issue = store.update(&id, Some(ocr_tools::IssueStatus::Open), None)?;
            println!("Reopened.\n\n{}", store.render(std::slice::from_ref(&issue)));
            Ok(())
        }
    }
}
