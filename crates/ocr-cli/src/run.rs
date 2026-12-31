//! Headless `ocr run` implementation.

use crate::{RunArgs, Setup};
use anyhow::{anyhow, Context, Result};
use ocr_agent::{AgentEvent, RunOptions};
use ocr_tools::{Approver, AutoApprover, DenyApprover, PermissionDecision, PermissionRequest};
use std::io::{IsTerminal, Read, Write};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Approver that asks on stderr/stdin when running in a terminal.
struct TerminalApprover;

#[async_trait::async_trait]
impl Approver for TerminalApprover {
    async fn approve(&self, request: &PermissionRequest) -> PermissionDecision {
        eprint!(
            "\n[permission] Allow {}? ({})\n  target: {}\n  [y/N] ",
            request.tool, request.detail, request.target
        );
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(_) if matches!(line.trim().to_lowercase().as_str(), "y" | "yes") => PermissionDecision::Allow,
            _ => PermissionDecision::Deny,
        }
    }
}

/// Execute a headless turn and stream events to the terminal.
pub async fn execute(args: RunArgs, setup: Setup) -> Result<()> {
    let runtime = setup.runtime()?;
    let prompt = if !args.message.is_empty() {
        args.message.join(" ")
    } else {
        if std::io::stdin().is_terminal() {
            eprintln!("Reading prompt from stdin (Ctrl-D to finish)...");
        }
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .context("failed to read prompt from stdin")?;
        buffer.trim().to_string()
    };
    if prompt.trim().is_empty() {
        return Err(anyhow!("no prompt provided; pass a message or pipe it on stdin"));
    }
    let agent_name = args
        .agent
        .clone()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or_else(|| runtime.config().selected_agent());
    runtime
        .resolve_agent(&agent_name)
        .map_err(|e| anyhow!(e.to_string()))?;

    let mut session = if let Some(id) = &args.session {
        runtime.load_session(id).map_err(|e| anyhow!("{e}"))?
    } else if args.r#continue {
        let meta = runtime
            .session_store()
            .latest_for(runtime.workspace())
            .ok_or_else(|| anyhow!("no existing session for this directory; run without --continue"))?;
        runtime.load_session(&meta.id).map_err(|e| anyhow!("{e}"))?
    } else {
        runtime
            .create_session(&agent_name, args.model.as_deref())
            .map_err(|e| anyhow!("{e}"))?
    };

    let approver: Arc<dyn Approver> = if args.auto {
        Arc::new(AutoApprover)
    } else if std::io::stdin().is_terminal() && std::io::stderr().is_terminal() {
        Arc::new(TerminalApprover)
    } else {
        Arc::new(DenyApprover)
    };
    let options = RunOptions {
        agent: agent_name,
        model: args.model.clone(),
        auto_approve: args.auto.then_some(true),
        max_steps: args.max_steps.map(|steps| steps.max(1)),
        max_tokens: args.max_tokens,
        temperature: args.temperature,
        reasoning_effort: args.reasoning_effort.clone(),
    };
    // Verbose by default: show all reasoning and full tool input/output, like OpenCode.
    let show_thinking = !args.no_thinking && !args.quiet;
    let show_tools = !args.quiet;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let worker = tokio::spawn(async move {
        let result = runtime
            .run_turn(&mut session, &prompt, options, approver, tx)
            .await;
        (session, result)
    });

    let mut streamed_any = false;
    let mut in_thinking = false;
    while let Some(event) = rx.recv().await {
        match event {
            AgentEvent::TextDelta(delta) => {
                if in_thinking {
                    eprintln!();
                    in_thinking = false;
                }
                print!("{delta}");
                let _ = std::io::stdout().flush();
                streamed_any = true;
            }
            AgentEvent::ReasoningDelta(delta) => {
                if show_thinking {
                    if !in_thinking {
                        eprint!("[thinking] ");
                        in_thinking = true;
                    }
                    eprint!("{delta}");
                    let _ = std::io::stderr().flush();
                }
            }
            AgentEvent::ToolStart { name, input, .. } => {
                if in_thinking {
                    eprintln!();
                    in_thinking = false;
                }
                if show_tools {
                    let full = serde_json::to_string(&input).unwrap_or_else(|_| input.to_string());
                    eprintln!("[tool] {name} {full}");
                }
            }
            AgentEvent::ToolEnd {
                name,
                output,
                is_error,
                ..
            } => {
                if show_tools {
                    let status = if is_error { "error" } else { "ok" };
                    // Full result up to the tool's own 30k-character cap, indented for readability.
                    eprintln!("[{status}] {name}:");
                    for line in output.lines() {
                        eprintln!("  {line}");
                    }
                    if output.is_empty() {
                        eprintln!("  (no output)");
                    }
                }
            }
            AgentEvent::StepFinished { .. } | AgentEvent::Usage(_) => {}
            AgentEvent::UserSteered { .. } => {}
            AgentEvent::TurnFinished { .. } => {}
            AgentEvent::Error(_) => {}
        }
    }
    if in_thinking {
        eprintln!();
    }
    let (session, result) = worker.await.context("agent task panicked")?;
    if streamed_any {
        println!();
    }
    let outcome = result.map_err(|e| anyhow!(e.to_string()))?;
    if !args.quiet {
        eprintln!(
            "session: {} · {} step(s) · {} tool call(s) · {} tokens",
            session.meta.id,
            outcome.steps,
            outcome.tool_calls,
            outcome.usage.total()
        );
    }
    Ok(())
}
