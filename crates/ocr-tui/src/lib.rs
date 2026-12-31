//! Low-memory interactive terminal UI for `ocr`.
//!
//! Built on ratatui/crossterm with a single `current_thread` runtime and
//! event-driven redraws (one 200 ms tick only while visible for the spinner).
//! Features: streaming text/reasoning, tool activity, scrollback, input
//! editing, slash commands, session switching and a permission modal.

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use futures_util::StreamExt;
use ocr_agent::{AgentEvent, AgentRuntime, RunOptions};
use ocr_memory::{format_memory, SearchInput};
use ocr_session::{Message, Part, Session, TokenTotals};
use ocr_tools::{Approver, PermissionDecision, PermissionRequest};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Options for launching the TUI.
#[derive(Clone, Debug)]
pub struct TuiOptions {
    /// Active agent (empty means configured default).
    pub agent: String,
    /// Explicit model override; `None` uses session/config default.
    pub model: Option<String>,
    /// Permission auto-approval override.
    pub auto_approve: Option<bool>,
}

/// TUI errors (terminal I/O).
#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    /// Terminal setup, draw or input failure.
    #[error("terminal error: {0}")]
    Io(#[from] std::io::Error),
}

const SPINNER: [&str; 4] = ["⠋", "⠙", "⠹", "⠸"];
const SIDEBAR_WIDTH: u16 = 30;
const MAX_NOTICES: usize = 12;

/// Run the interactive UI until the user quits.
pub async fn run_tui(runtime: AgentRuntime, session: Session, options: TuiOptions) -> Result<(), TuiError> {
    let user_name = runtime.config().user_name();
    if options.agent.trim().is_empty() {
        // Resolve the default lazily through the runtime for a stable header label.
        runtime
            .resolve_agent("")
            .map_err(|e| TuiError::Io(std::io::Error::other(e.to_string())))?;
    }
    let runtime = Arc::new(runtime);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<AppEvent>();
    let mut app = App::new(runtime, session, options, ui_tx, &user_name);
    app.refresh_memory().await;
    app.refresh_sidebar();

    enable_raw_mode()?;
    execute!(std::io::stdout(), EnterAlternateScreen)?;
    let _guard = TerminalGuard;
    install_panic_hook();
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let mut events = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| app.render(frame))?;
        if app.quit {
            break;
        }
        tokio::select! {
            _ = ticker.tick() => {
                if app.running {
                    app.spinner = (app.spinner + 1) % SPINNER.len();
                }
            }
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                        app.handle_key(key).await?;
                    }
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        app.add_system(format!("Input error: {error}"));
                    }
                    None => break,
                }
            }
            app_event = ui_rx.recv() => {
                if let Some(event) = app_event {
                    app.on_app_event(event).await;
                }
            }
        }
    }

    // Best-effort cleanup of any in-flight task.
    app.cancel_worker(false);
    drop(terminal);
    Ok(())
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
    }
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
        original(info);
    }));
}

/// Events delivered to the UI loop from worker tasks and approvers.
#[derive(Debug)]
enum AppEvent {
    Agent(AgentEvent),
    Approval {
        request: PermissionRequest,
        respond: oneshot::Sender<PermissionDecision>,
    },
    Finished {
        session: Box<Session>,
        result: Result<ocr_agent::TurnOutcome, String>,
    },
}

/// Approver that asks the TUI to show a modal and awaits the user's decision.
struct TuiApprover {
    tx: mpsc::UnboundedSender<AppEvent>,
}

#[async_trait::async_trait]
impl Approver for TuiApprover {
    async fn approve(&self, request: &PermissionRequest) -> PermissionDecision {
        let (respond, rx) = oneshot::channel();
        if self
            .tx
            .send(AppEvent::Approval {
                request: request.clone(),
                respond,
            })
            .is_err()
        {
            return PermissionDecision::Deny;
        }
        rx.await.unwrap_or(PermissionDecision::Deny)
    }
}

struct ToolView {
    call_id: String,
    name: String,
    input: Value,
    output: Option<String>,
    is_error: bool,
    done: bool,
}

struct LiveAssistant {
    text: String,
    reasoning: String,
    tools: Vec<ToolView>,
    started: Instant,
}

impl LiveAssistant {
    fn new() -> Self {
        Self {
            text: String::new(),
            reasoning: String::new(),
            tools: Vec::new(),
            started: Instant::now(),
        }
    }
}

enum Item {
    User(String),
    Assistant {
        text: String,
        reasoning: String,
        tools: Vec<ToolView>,
    },
    System(String),
}

struct App {
    runtime: Arc<AgentRuntime>,
    session: Session,
    options: TuiOptions,
    ui_tx: mpsc::UnboundedSender<AppEvent>,
    input: Vec<char>,
    cursor: usize,
    items: Vec<Item>,
    notices: Vec<String>,
    live: Option<LiveAssistant>,
    pending_approval: Option<(PermissionRequest, oneshot::Sender<PermissionDecision>)>,
    worker: Option<JoinHandle<()>>,
    forwarder: Option<JoinHandle<()>>,
    running: bool,
    quit: bool,
    spinner: usize,
    status: Option<(String, bool)>,
    scroll: usize,
    follow: bool,
    last_max_scroll: usize,
    last_chat_height: usize,
    memory_lines: Vec<String>,
    sidebar_sessions: Vec<String>,
    turn_usage: Option<TokenTotals>,
    /// When true (default), render full thinking and full tool input/output.
    verbose: bool,
}

impl App {
    fn new(
        runtime: Arc<AgentRuntime>,
        session: Session,
        options: TuiOptions,
        ui_tx: mpsc::UnboundedSender<AppEvent>,
        user_name: &str,
    ) -> Self {
        let mut app = Self {
            runtime,
            options,
            ui_tx,
            input: Vec::new(),
            cursor: 0,
            items: Vec::new(),
            notices: Vec::new(),
            live: None,
            pending_approval: None,
            worker: None,
            forwarder: None,
            running: false,
            quit: false,
            spinner: 0,
            status: None,
            scroll: 0,
            follow: true,
            last_max_scroll: 0,
            last_chat_height: 24,
            memory_lines: Vec::new(),
            sidebar_sessions: Vec::new(),
            turn_usage: None,
            verbose: true,
            session,
        };
        app.items = build_items(&app.session, &app.session.messages);
        if let Some(name) = app.session.meta.agent.clone() {
            if app.options.agent.trim().is_empty() {
                app.options.agent = name;
            }
        }
        let welcome = format!(
            "Welcome, {user_name}. Agent: {}. Model: {}. Verbose view is ON: full thinking and full tool input/output stream here. Type /help for commands; /verbose toggles detail; autopilot is the default and auto-approves tools unless a rule denies them.",
            app.agent_label(),
            app.model_label()
        );
        // The welcome banner belongs to the opening screen only; later notices are replayed
        // after the persisted transcript when a turn finishes.
        app.items.push(Item::System(welcome));
        app
    }

    fn agent_label(&self) -> String {
        if self.options.agent.trim().is_empty() {
            self.runtime.config().selected_agent()
        } else {
            self.options.agent.clone()
        }
    }

    fn model_label(&self) -> String {
        self.options
            .model
            .clone()
            .or_else(|| self.session.meta.model.clone())
            .unwrap_or_else(|| self.runtime.config().selected_model())
    }

    /// Current workspace directory shown in the bottom status bar (`~` abbreviates HOME).
    fn workspace_label(&self) -> String {
        let path = self.runtime.workspace().display().to_string();
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() && path.starts_with(&home) {
                return format!("~{}", &path[home.len()..]);
            }
        }
        path
    }

    fn add_system(&mut self, text: impl Into<String>) {
        let text = truncate(&text.into(), 4_000);
        self.notices.push(text.clone());
        if self.notices.len() > MAX_NOTICES {
            self.notices.remove(0);
        }
        self.items.push(Item::System(text));
        if self.follow {
            self.scroll = usize::MAX; // clamped at render
        }
    }

    fn rebuild_items(&mut self) {
        self.items = build_items(&self.session, &self.session.messages);
        for notice in &self.notices {
            self.items.push(Item::System(notice.clone()));
        }
    }

    fn refresh_sidebar(&mut self) {
        let sessions = self.runtime.session_store().list();
        self.sidebar_sessions = sessions
            .into_iter()
            .take(7)
            .map(|meta| {
                let marker = if meta.id == self.session.meta.id {
                    "●"
                } else {
                    "○"
                };
                format!("{marker} {} · {}", meta.short_id(), truncate(&meta.title, 22))
            })
            .collect();
    }

    async fn refresh_memory(&mut self) {
        let memory_arc = self.runtime.memory();
        let mut store = memory_arc.lock().await;
        let mut lines = Vec::new();
        match store.status() {
            Ok(status) => {
                lines.push(format!(
                    "{} active · {} pinned · {} archived",
                    status.total, status.pinned, status.archived
                ));
            }
            Err(error) => lines.push(format!("memory error: {error}")),
        }
        if let Ok(pinned) = store.search(&SearchInput {
            pinned: Some(true),
            limit: Some(5),
            ..Default::default()
        }) {
            let pinned: Vec<_> = pinned.into_iter().filter(|m| m.source != "lifecycle").collect();
            if !pinned.is_empty() {
                lines.push("Pinned:".into());
                for memory in pinned {
                    lines.push(format!("• {}", truncate(&memory.title, 26)));
                }
            }
        }
        if let Ok(recent) = store.search(&SearchInput {
            limit: Some(4),
            ..Default::default()
        }) {
            let recent: Vec<_> = recent.into_iter().filter(|m| m.source != "lifecycle").collect();
            if !recent.is_empty() {
                lines.push("Recent:".into());
                for memory in recent {
                    lines.push(format!("• {}", truncate(&memory.title, 26)));
                }
            }
        }
        self.memory_lines = lines;
    }

    fn run_options(&self) -> RunOptions {
        RunOptions {
            agent: self.agent_label(),
            model: self.options.model.clone(),
            auto_approve: self.options.auto_approve,
            ..Default::default()
        }
    }

    fn cancel_worker(&mut self, announce: bool) {
        if let Some((_, respond)) = self.pending_approval.take() {
            let _ = respond.send(PermissionDecision::Deny);
        }
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
        if let Some(forwarder) = self.forwarder.take() {
            forwarder.abort();
        }
        let was_running = self.running;
        self.running = false;
        self.live = None;
        self.turn_usage = None;
        if was_running {
            // Reload persisted steps (the user prompt and any completed tool steps).
            if let Ok(session) = self.runtime.session_store().load(&self.session.meta.id) {
                self.session = session;
            }
            self.rebuild_items();
            if announce {
                self.add_system("Cancelled current turn. Persisted steps were kept.");
            }
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<(), TuiError> {
        // Permission modal captures keys first.
        if self.pending_approval.is_some() {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let allow = match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Some(true),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Some(false),
                KeyCode::Char('c') | KeyCode::Char('C') if ctrl => None,
                _ => return Ok(()),
            };
            match allow {
                Some(true) => self.resolve_approval(true),
                Some(false) => self.resolve_approval(false),
                None => {
                    self.resolve_approval(false);
                    self.cancel_worker(true);
                }
            }
            return Ok(());
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if self.running {
                    self.cancel_worker(true);
                } else {
                    self.quit = true;
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.input.is_empty() {
                    if self.running {
                        self.cancel_worker(true);
                    }
                    self.quit = true;
                }
            }
            KeyCode::Char('u') if ctrl => {
                self.input.clear();
                self.cursor = 0;
            }
            KeyCode::Esc => {
                if self.running {
                    self.cancel_worker(true);
                } else {
                    self.input.clear();
                    self.cursor = 0;
                }
            }
            KeyCode::PageUp => {
                let base = if self.follow {
                    self.last_max_scroll
                } else {
                    self.scroll
                };
                self.scroll = base.saturating_sub(self.last_chat_height.max(4));
                self.follow = self.scroll >= self.last_max_scroll;
            }
            KeyCode::PageDown => {
                let base = if self.follow {
                    self.last_max_scroll
                } else {
                    self.scroll
                };
                self.scroll = (base + self.last_chat_height.max(4)).min(self.last_max_scroll);
                self.follow = self.scroll >= self.last_max_scroll;
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.input.len()),
            KeyCode::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.input.remove(self.cursor);
                }
            }
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    self.input.remove(self.cursor);
                }
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                if !c.is_control() {
                    self.input.insert(self.cursor, c);
                    self.cursor += 1;
                }
            }
            KeyCode::Enter => {
                if self.running {
                    self.status = Some((
                        "Still working — Esc cancels, approval may be waiting".into(),
                        true,
                    ));
                } else {
                    let text: String = self.input.iter().collect();
                    let prompt = text.trim().to_string();
                    self.input.clear();
                    self.cursor = 0;
                    if prompt.is_empty() {
                        self.status = None;
                    } else if prompt.starts_with('/') {
                        self.handle_slash(&prompt).await;
                    } else {
                        self.submit(&prompt);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn resolve_approval(&mut self, allow: bool) {
        if let Some((request, respond)) = self.pending_approval.take() {
            let _ = respond.send(if allow {
                PermissionDecision::Allow
            } else {
                PermissionDecision::Deny
            });
            self.status = Some((
                format!("{} {}", if allow { "Approved" } else { "Denied" }, request.tool),
                false,
            ));
        }
    }

    fn submit(&mut self, prompt: &str) {
        self.items.push(Item::User(prompt.to_string()));
        self.live = Some(LiveAssistant::new());
        self.running = true;
        self.follow = true;
        self.scroll = usize::MAX;
        self.status = None;
        self.turn_usage = None;

        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
        let forward_tx = self.ui_tx.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(event) = ev_rx.recv().await {
                if forward_tx.send(AppEvent::Agent(event)).is_err() {
                    break;
                }
            }
        });
        let runtime = self.runtime.clone();
        let mut worker_session = self.session.clone();
        let options = self.run_options();
        let prompt = prompt.to_string();
        let ui_tx = self.ui_tx.clone();
        let worker = tokio::spawn(async move {
            let approver = Arc::new(TuiApprover { tx: ui_tx.clone() });
            let result = runtime
                .run_turn(&mut worker_session, &prompt, options, approver, ev_tx)
                .await
                .map_err(|e| e.to_string());
            let _ = ui_tx.send(AppEvent::Finished {
                session: Box::new(worker_session),
                result,
            });
        });
        self.forwarder = Some(forwarder);
        self.worker = Some(worker);
    }

    async fn handle_slash(&mut self, input: &str) {
        let mut parts = input.splitn(2, char::is_whitespace);
        let command = parts.next().unwrap_or("").to_lowercase();
        let rest = parts.next().unwrap_or("").trim();
        match command.as_str() {
            "/help" => self.add_system(HELP_TEXT),
            "/quit" | "/exit" => self.quit = true,
            "/new" => {
                let agent = self.agent_label();
                match self.runtime.create_session(&agent, self.options.model.as_deref()) {
                    Ok(session) => {
                        self.session = session;
                        self.notices.clear();
                        self.items = build_items(&self.session, &self.session.messages);
                        self.scroll = 0;
                        self.follow = true;
                        let msg = format!(
                            "New session {}. Agent: {}. Model: {}.",
                            self.session.meta.id,
                            self.agent_label(),
                            self.model_label()
                        );
                        self.add_system(msg);
                        self.refresh_sidebar();
                        self.refresh_memory().await;
                    }
                    Err(error) => self.add_system(format!("Could not create session: {error}")),
                }
            }
            "/agent" => {
                if rest.is_empty() {
                    let names: Vec<&str> = self.runtime.agents().iter().map(|a| a.name.as_str()).collect();
                    self.add_system(format!("Current agent: {}. Available: {}", self.agent_label(), names.join(", ")));
                } else {
                    let wanted = rest.split_whitespace().next().unwrap_or("");
                    match self.runtime.resolve_agent(wanted) {
                        Ok(agent) => {
                            let info = format!(
                                "Agent: {} — {}{}",
                                agent.name,
                                agent.description,
                                if agent.auto_approve { " (auto-approves asks; explicit deny rules still apply)" } else { "" }
                            );
                            self.options.agent = agent.name.clone();
                            self.session.meta.agent = Some(agent.name.clone());
                            let _ = self.runtime.session_store().save_meta(&self.session.meta);
                            self.add_system(info);
                        }
                        Err(error) => self.add_system(error.to_string()),
                    }
                }
            }
            "/model" => {
                if rest.is_empty() {
                    self.add_system(format!(
                        "Current model: {}. Use /model provider/model-id, or run `ocr models` to list.",
                        self.model_label()
                    ));
                } else {
                    let reference = rest.split_whitespace().next().unwrap_or("").to_string();
                    match self.runtime.provider().resolve_model(&reference, false).await {
                        Ok(model) => {
                            self.options.model = Some(model.reference());
                            self.session.meta.model = Some(model.reference());
                            let _ = self.runtime.session_store().save_meta(&self.session.meta);
                            self.add_system(format!("Model: {} [{}]", model.reference(), model.protocol.as_str()));
                        }
                        Err(error) => self.add_system(format!("Model not changed: {error}")),
                    }
                }
            }
            "/sessions" => {
                let list = self.runtime.session_store().list();
                if list.is_empty() {
                    self.add_system("No sessions yet.");
                } else {
                    let mut text = format!("Sessions in {}:\n", self.runtime.paths().sessions_dir().display());
                    for meta in list.into_iter().take(12) {
                        text.push_str(&format!(
                            "{}  {}  {} msgs  {}\n",
                            if meta.id == self.session.meta.id { "*" } else { " " },
                            meta.id,
                            meta.message_count,
                            truncate(&meta.title, 50)
                        ));
                    }
                    text.push_str("Resume with `ocr tui --session <id>` or `ocr run --session <id> \"...\"`.");
                    self.add_system(text);
                }
            }
            "/title" => {
                if rest.is_empty() {
                    self.add_system(format!("Title: {}. Usage: /title New title", self.session.meta.title));
                } else {
                    match self.runtime.session_store().rename(&self.session.meta.id, rest) {
                        Ok(meta) => {
                            self.session.meta.title = meta.title.clone();
                            self.add_system(format!("Renamed session to \"{}\".", meta.title));
                            self.refresh_sidebar();
                        }
                        Err(error) => self.add_system(format!("Rename failed: {error}")),
                    }
                }
            }
            "/usage" => {
                let totals = self.turn_usage.clone().unwrap_or_else(|| self.session.meta.tokens.clone());
                self.add_system(format!(
                    "Token usage ({}): input={} output={} cache_read={} cache_write={} total={}",
                    if self.turn_usage.is_some() { "latest turn" } else { "session so far" },
                    totals.input_tokens,
                    totals.output_tokens,
                    totals.cache_read_tokens,
                    totals.cache_write_tokens,
                    totals.total()
                ));
            }
            "/verbose" => {
                let value = rest.trim().to_lowercase();
                self.verbose = match value.as_str() {
                    "" => !self.verbose,
                    "on" | "true" | "1" | "yes" => true,
                    "off" | "false" | "0" | "no" => false,
                    _ => {
                        self.add_system("Usage: /verbose [on|off]");
                        return;
                    }
                };
                self.add_system(format!(
                    "Verbose view {}: {}",
                    if self.verbose { "ON" } else { "OFF" },
                    if self.verbose {
                        "showing full thinking, reasoning and tool input/output"
                    } else {
                        "showing compact previews (thinking capped at 600 chars, tool output at 3 lines)"
                    }
                ));
            }
            "/memory" => self.handle_memory_command(rest).await,
            "/compact" => self.add_system(
                "Context compaction is automatic: older tool outputs are trimmed before each model call. Use /new for a fresh session.",
            ),
            other => self.add_system(format!("Unknown command `{other}`. Type /help for commands.")),
        }
    }

    async fn handle_memory_command(&mut self, rest: &str) {
        let mut parts = rest.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("recap").to_lowercase();
        let arg = parts.next().unwrap_or("").trim();
        let memory_arc = self.runtime.memory();
        let result: Result<String, String> = {
            let mut store = memory_arc.lock().await;
            match sub.as_str() {
                "status" => store.status().map(|s| s.render()).map_err(|e| e.to_string()),
                "recap" | "" => store
                    .digest(ocr_memory::DEFAULT_DIGEST_CHARS, Some(&self.session.meta.id))
                    .map_err(|e| e.to_string()),
                "remember" => {
                    if arg.is_empty() {
                        Err("usage: /memory remember <text>".into())
                    } else {
                        store
                            .remember(ocr_memory::RememberInput {
                                content: arg.to_string(),
                                kind: Some("note".into()),
                                session_id: Some(self.session.meta.id.clone()),
                                ..Default::default()
                            })
                            .map(|memory| format!("Remembered:\n{}", format_memory(&memory, true)))
                            .map_err(|e| e.to_string())
                    }
                }
                "sync" => store
                    .sync_lifecycle()
                    .map(|s| {
                        format!(
                            "Lifecycle synced: scanned={} created={} updated={} unchanged={}",
                            s.scanned, s.created, s.updated, s.unchanged
                        )
                    })
                    .map_err(|e| e.to_string()),
                "search" => {
                    let hits = store
                        .search(&SearchInput {
                            query: Some(arg.to_string()),
                            touch: true,
                            ..Default::default()
                        })
                        .map_err(|e| e.to_string());
                    match hits {
                        Ok(list) if list.is_empty() => Ok("No matching memories.".into()),
                        Ok(list) => Ok(list
                            .iter()
                            .map(|m| format_memory(m, false))
                            .collect::<Vec<_>>()
                            .join("\n\n")),
                        Err(error) => Err(error),
                    }
                }
                other => Err(format!(
                    "unknown /memory subcommand `{other}` (use status, recap, remember, search, sync)"
                )),
            }
        };
        match result {
            Ok(text) => self.add_system(text),
            Err(error) => self.add_system(format!("Memory error: {error}")),
        }
        self.refresh_memory().await;
    }

    async fn on_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Agent(agent_event) => self.on_agent_event(agent_event),
            AppEvent::Approval { request, respond } => {
                self.status = Some((format!("Permission requested for {}", request.tool), true));
                self.pending_approval = Some((request, respond));
            }
            AppEvent::Finished { session, result } => {
                self.session = *session;
                self.running = false;
                self.worker = None;
                self.forwarder = None;
                self.live = None;
                self.turn_usage = None;
                self.pending_approval = None;
                self.rebuild_items();
                match result {
                    Ok(outcome) => {
                        let tokens = outcome.usage.total();
                        self.status = Some((
                            format!(
                                "Done in {} step(s), {} tool call(s), {} tokens — session {}",
                                outcome.steps,
                                outcome.tool_calls,
                                tokens,
                                self.session.meta.short_id()
                            ),
                            false,
                        ));
                    }
                    Err(error) => {
                        self.add_system(format!("Turn failed: {error}"));
                        self.status = Some(("Turn failed — see conversation".into(), true));
                    }
                }
                self.follow = true;
                self.refresh_sidebar();
                self.refresh_memory().await;
            }
        }
    }

    fn on_agent_event(&mut self, event: AgentEvent) {
        let Some(live) = self.live.as_mut() else { return };
        match event {
            AgentEvent::TextDelta(delta) => live.text.push_str(&delta),
            AgentEvent::ReasoningDelta(delta) => live.reasoning.push_str(&delta),
            AgentEvent::ToolStart { call_id, name, input } => {
                live.tools.push(ToolView {
                    call_id,
                    name,
                    input,
                    output: None,
                    is_error: false,
                    done: false,
                });
            }
            AgentEvent::ToolEnd {
                call_id,
                name,
                output,
                is_error,
            } => {
                if let Some(tool) = live
                    .tools
                    .iter_mut()
                    .rev()
                    .find(|t| t.call_id == call_id || t.name == name)
                {
                    tool.output = Some(output);
                    tool.is_error = is_error;
                    tool.done = true;
                }
            }
            AgentEvent::Usage(usage) => self.turn_usage = Some(usage),
            AgentEvent::StepFinished { .. } | AgentEvent::TurnFinished { .. } | AgentEvent::Error(_) => {}
        }
    }

    // ---------------------------------------------------------------------
    // Rendering
    // ---------------------------------------------------------------------

    fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(4),
                Constraint::Length(1),
            ])
            .split(area);
        self.render_header(frame, chunks[0]);

        let main = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(if area.width >= 100 {
                vec![Constraint::Min(40), Constraint::Length(SIDEBAR_WIDTH)]
            } else {
                vec![Constraint::Min(20)]
            })
            .split(chunks[1]);
        self.render_chat(frame, main[0]);
        if main.len() > 1 {
            self.render_sidebar(frame, main[1]);
        }
        self.render_input(frame, chunks[2]);
        self.render_status(frame, chunks[3]);
        if self.pending_approval.is_some() {
            self.render_approval(frame, area);
        }
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: Rect) {
        let theme = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        let text = " ocr · OpenCode in Rust";
        let right = format!("agent: {} · model: {} ", self.agent_label(), self.model_label());
        let right = truncate(
            &right,
            area.width.saturating_sub(text.width() as u16 + 2) as usize,
        );
        let used = UnicodeWidthStr::width(text) + UnicodeWidthStr::width(right.as_str());
        let pad = (area.width as usize).saturating_sub(used);
        let line = Line::from(vec![
            Span::styled(text, theme),
            Span::raw(" ".repeat(pad)),
            Span::styled(right, Style::default().fg(Color::DarkGray)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
    }

    fn render_chat(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let inner_width = area.width.saturating_sub(2).max(10) as usize;
        let inner_height = area.height.saturating_sub(2).max(1) as usize;
        let mut lines: Vec<Line<'static>> = Vec::new();
        for item in &self.items {
            push_item_lines(&mut lines, item, inner_width, self.verbose);
        }
        if let Some(live) = &self.live {
            push_live_lines(&mut lines, live, inner_width, self.spinner, self.verbose);
        }
        let total = lines.len();
        let max_scroll = total.saturating_sub(inner_height);
        self.last_max_scroll = max_scroll;
        self.last_chat_height = inner_height;
        let scroll = if self.follow {
            max_scroll
        } else {
            self.scroll.min(max_scroll)
        };
        self.scroll = scroll;
        if scroll >= max_scroll {
            self.follow = true;
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                format!(" Conversation · {} ", self.session.meta.title),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            ));
        let paragraph = Paragraph::new(Text::from(lines))
            .block(block)
            .scroll((scroll.min(u16::MAX as usize) as u16, 0));
        frame.render_widget(paragraph, area);
    }

    fn render_sidebar(&self, frame: &mut Frame<'_>, area: Rect) {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let heading = Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD);
        lines.push(Line::from(Span::styled("Session", heading)));
        lines.push(Line::from(format!(" {}", self.session.meta.short_id())));
        lines.push(Line::from(format!(" msgs: {}", self.session.meta.message_count)));
        let tokens = self.session.meta.tokens.total();
        lines.push(Line::from(format!(" tokens: {tokens}")));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Memory", heading)));
        for line in &self.memory_lines {
            for wrapped in wrap_text(line, area.width.saturating_sub(3) as usize) {
                lines.push(Line::from(format!(" {wrapped}")));
            }
        }
        if self.memory_lines.is_empty() {
            lines.push(Line::from(" (loading)"));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Recent sessions", heading)));
        for line in &self.sidebar_sessions {
            lines.push(Line::from(format!(" {line}")));
        }
        if self.sidebar_sessions.is_empty() {
            lines.push(Line::from(" (none yet)"));
        }
        let visible = area.height.saturating_sub(2) as usize;
        if lines.len() > visible {
            lines.truncate(visible);
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::DarkGray));
        frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
    }

    fn render_input(&self, frame: &mut Frame<'_>, area: Rect) {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if self.running {
                Color::DarkGray
            } else {
                Color::Cyan
            }))
            .title(Span::styled(
                if self.running {
                    " Working — Esc cancel · PgUp/PgDn scroll "
                } else {
                    " Message · Enter send · /help · PgUp/PgDn scroll "
                },
                Style::default().fg(Color::DarkGray),
            ));
        let mut chars: Vec<char> = self.input.clone();
        let cursor = self.cursor.min(chars.len());
        chars.insert(cursor, '▌');
        let text: String = chars.into_iter().collect();
        let paragraph = Paragraph::new(Text::from(text))
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, area);
    }

    fn render_status(&self, frame: &mut Frame<'_>, area: Rect) {
        let (text, is_error) = if let Some((message, is_error)) = &self.status {
            (format!(" {message}"), *is_error)
        } else if self.running {
            let tool = self
                .live
                .as_ref()
                .and_then(|live| live.tools.iter().rev().find(|t| !t.done))
                .map(|t| format!(" · running {}", t.name))
                .unwrap_or_default();
            (
                format!(
                    " {} Working in {}{} · {:.1}s · Esc cancel",
                    SPINNER[self.spinner % SPINNER.len()],
                    self.workspace_label(),
                    tool,
                    self.live
                        .as_ref()
                        .map(|l| l.started.elapsed().as_secs_f32())
                        .unwrap_or(0.0)
                ),
                false,
            )
        } else {
            (
                format!(
                    " Ready · {} · {} · agent {}{} · verbose {} · /help · Ctrl+C quit",
                    self.workspace_label(),
                    self.model_label(),
                    self.agent_label(),
                    if self.options.auto_approve == Some(true) {
                        " · --auto"
                    } else {
                        ""
                    },
                    if self.verbose { "on" } else { "off" }
                ),
                false,
            )
        };
        let style = if is_error {
            Style::default().fg(Color::Red)
        } else if self.running {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let text = truncate(&text, area.width as usize);
        frame.render_widget(Paragraph::new(Line::from(Span::styled(text, style))), area);
    }

    fn render_approval(&self, frame: &mut Frame<'_>, area: Rect) {
        let Some((request, _)) = &self.pending_approval else {
            return;
        };
        let width = area.width.saturating_sub(8).clamp(40, 84).min(area.width);
        let height = 9.min(area.height);
        let popup = Rect {
            x: area.x + (area.width.saturating_sub(width)) / 2,
            y: area.y + (area.height.saturating_sub(height)) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Yellow))
            .title(Span::styled(
                " Permission required ",
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ));
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Tool: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    request.tool.clone(),
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("Target: ", Style::default().fg(Color::DarkGray)),
                Span::raw(truncate(&request.target, width.saturating_sub(12) as usize)),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                " y / Enter allow   ·   n / Esc deny   ·   Ctrl+C deny & cancel ",
                Style::default().fg(Color::Cyan),
            )),
        ];
        // Keep modal lines inside its height.
        let inner = height.saturating_sub(2) as usize;
        lines.truncate(inner);
        frame.render_widget(Paragraph::new(Text::from(lines)).block(block), popup);
    }
}

fn build_items(session: &Session, messages: &[Message]) -> Vec<Item> {
    let _ = session;
    let mut items = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "user" => items.push(Item::User(message.text())),
            "assistant" => {
                let mut tools = Vec::new();
                for part in &message.parts {
                    if let Part::Tool {
                        call_id,
                        name,
                        input,
                        output,
                        error,
                        ..
                    } = part
                    {
                        tools.push(ToolView {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            input: input.clone(),
                            output: output.clone().or_else(|| error.clone()),
                            is_error: error.is_some(),
                            done: true,
                        });
                    }
                }
                let text = message.text();
                let reasoning = message.reasoning();
                if !text.is_empty() || !reasoning.is_empty() || !tools.is_empty() {
                    items.push(Item::Assistant {
                        text,
                        reasoning,
                        tools,
                    });
                } else if let Some(error) = &message.error {
                    items.push(Item::System(format!("Assistant error: {error}")));
                }
            }
            _ => {}
        }
    }
    items
}

fn push_item_lines(lines: &mut Vec<Line<'static>>, item: &Item, width: usize, verbose: bool) {
    match item {
        Item::User(text) => {
            let wrapped = wrap_text(text, width.saturating_sub(6).max(8));
            for (index, line) in wrapped.iter().enumerate() {
                if index == 0 {
                    lines.push(Line::from(vec![
                        Span::styled(
                            "You › ",
                            Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(line.clone()),
                    ]));
                } else {
                    lines.push(Line::from(format!("      {line}")));
                }
            }
            lines.push(Line::from(""));
        }
        Item::Assistant {
            text,
            reasoning,
            tools,
        } => {
            push_assistant_lines(lines, text, reasoning, tools, width, None, verbose);
        }
        Item::System(text) => {
            let color = if text.starts_with("Turn failed")
                || text.starts_with("Memory error")
                || text.starts_with("Unknown command")
            {
                Color::Red
            } else {
                Color::DarkGray
            };
            for (index, line) in wrap_text(text, width.saturating_sub(2).max(8)).iter().enumerate() {
                let prefix = if index == 0 { "• " } else { "  " };
                lines.push(Line::from(Span::styled(
                    format!("{prefix}{line}"),
                    Style::default().fg(color),
                )));
            }
            lines.push(Line::from(""));
        }
    }
}

fn push_assistant_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    reasoning: &str,
    tools: &[ToolView],
    width: usize,
    spinner: Option<usize>,
    verbose: bool,
) {
    let mut first = true;
    let prefix = |first: &mut bool| -> Vec<Span<'static>> {
        if *first {
            *first = false;
            vec![Span::styled(
                "ocr › ",
                Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            )]
        } else {
            vec![Span::raw("      ")]
        }
    };
    if !reasoning.trim().is_empty() {
        // Verbose (default) shows every reasoning token; compact mode keeps a 600-char preview.
        let rendered = if verbose {
            reasoning.trim().to_string()
        } else {
            truncate(&reasoning.replace('\n', " "), 600)
        };
        for (index, line) in wrap_text(&rendered, width.saturating_sub(12).max(8))
            .iter()
            .enumerate()
        {
            let mut spans = prefix(&mut first);
            if index == 0 {
                spans.push(Span::styled(
                    "thinking: ",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ));
            } else {
                spans.push(Span::raw("          "));
            }
            spans.push(Span::styled(
                line.clone(),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ));
            lines.push(Line::from(spans));
        }
    }
    if !text.is_empty() {
        for line in wrap_text(text, width.saturating_sub(6).max(8)) {
            let mut spans = prefix(&mut first);
            spans.push(Span::raw(line));
            lines.push(Line::from(spans));
        }
    }
    for tool in tools {
        // Verbose shows the full input JSON; compact shows a short single-line preview.
        let input_text = if verbose {
            compact_value(&tool.input, usize::MAX)
        } else {
            truncate(&compact_value(&tool.input, 160), width.saturating_sub(24).max(12))
        };
        for (index, line) in wrap_text(&input_text, width.saturating_sub(12).max(8))
            .iter()
            .enumerate()
        {
            let mut spans = prefix(&mut first);
            if index == 0 {
                spans.push(Span::styled(
                    format!("⚙ {} ", tool.name),
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(line.clone(), Style::default().fg(Color::DarkGray)));
            lines.push(Line::from(spans));
        }
        match &tool.output {
            Some(output) if tool.done => {
                let color = if tool.is_error {
                    Color::Red
                } else {
                    Color::DarkGray
                };
                let marker = if tool.is_error { "✗" } else { "↳" };
                // Verbose prints every output line (up to the tool's own output cap);
                // compact prints at most three wrapped lines of a 360-char preview.
                let rendered = if verbose {
                    output.trim_end().to_string()
                } else {
                    truncate(&output.replace('\n', " ⏎ "), 360)
                };
                let wrapped = wrap_text(&rendered, width.saturating_sub(12).max(8));
                for (index, line) in wrapped.iter().enumerate() {
                    if !verbose && index >= 3 {
                        lines.push(Line::from(Span::styled(
                            "             …",
                            Style::default().fg(color),
                        )));
                        break;
                    }
                    let lead = if index == 0 {
                        format!("  {marker} ")
                    } else {
                        "    ".to_string()
                    };
                    lines.push(Line::from(Span::styled(
                        format!("{lead}{line}"),
                        Style::default().fg(color),
                    )));
                }
                if wrapped.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("  {marker} (empty output)"),
                        Style::default().fg(color),
                    )));
                }
            }
            _ => {
                let frame = spinner.unwrap_or(0);
                lines.push(Line::from(Span::styled(
                    format!("  {} running...", SPINNER[frame % SPINNER.len()]),
                    Style::default().fg(Color::Yellow),
                )));
            }
        }
    }
    if text.is_empty() && reasoning.is_empty() && tools.is_empty() {
        let frame = spinner.unwrap_or(0);
        lines.push(Line::from(vec![
            Span::styled(
                "ocr › ",
                Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} thinking...", SPINNER[frame % SPINNER.len()]),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }
    lines.push(Line::from(""));
}

fn push_live_lines(
    lines: &mut Vec<Line<'static>>,
    live: &LiveAssistant,
    width: usize,
    spinner: usize,
    verbose: bool,
) {
    push_assistant_lines(
        lines,
        &live.text,
        &live.reasoning,
        &live.tools,
        width,
        Some(spinner),
        verbose,
    );
}

fn compact_value(value: &Value, max: usize) -> String {
    let text = serde_json::to_string(value).unwrap_or_else(|_| value.to_string());
    truncate(&text, max)
}

fn truncate(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Simple character-width-aware wrap that preserves newlines and indentation.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut current = String::new();
        let mut used = 0usize;
        for ch in paragraph.chars() {
            let char_width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + char_width > width && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(ch);
            used += char_width;
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

/// Built-in slash command help.
const HELP_TEXT: &str = "Slash commands:
  /help                       show this help
  /new                        start a new session
  /agent [name]               show or switch agents (autopilot is default)
  /model [provider/model]     show or switch model
  /sessions                   list recent sessions
  /title [text]               show or rename this session
  /usage                      show token usage
  /verbose [on|off]           full thinking + tool input/output (default ON) or compact previews
  /memory [status|recap|remember <text>|search <text>|sync]   memory commands
  /compact                    explain automatic context compaction
  /quit or /exit              quit

Verbose view is ON by default, matching OpenCode: every reasoning/thinking token from the model and
complete tool inputs/outputs stream into the conversation. Use /verbose off for compact previews.
Keys: Enter send · Esc cancel turn/clear input · PgUp/PgDn scroll · Ctrl+U clear input · Ctrl+C cancel/quit · Ctrl+D quit
Permission modal: y/Enter allow · n/Esc deny · Ctrl+C deny & cancel.";

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_auth::{build_http_client, AuthStore};
    use ocr_config::{Config, Paths};
    use ratatui::backend::TestBackend;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn make_runtime(temp: &tempfile::TempDir, workspace: &std::path::Path) -> AgentRuntime {
        let paths = Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        paths.ensure_data_dirs().unwrap();
        let store = AuthStore::load(paths.auth_file()).unwrap();
        AgentRuntime::new(
            workspace,
            Config::default(),
            paths,
            Arc::new(tokio::sync::Mutex::new(store)),
            build_http_client(),
        )
        .unwrap()
    }

    fn render_text(app: &mut App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..height {
            for x in 0..width {
                out.push_str(buffer.cell((x, y)).map(|c| c.symbol()).unwrap_or(" "));
            }
            out.push('\n');
        }
        out
    }

    fn new_app(
        temp: &tempfile::TempDir,
        workspace: &std::path::Path,
    ) -> (App, mpsc::UnboundedReceiver<AppEvent>) {
        let runtime = Arc::new(make_runtime(temp, workspace));
        let session = runtime.create_session("autopilot", None).unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let app = App::new(runtime, session, options, tx, "Cody Reichenbach");
        (app, rx)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn renders_welcome_sidebar_live_stream_tools_and_approval_modal() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.refresh_memory().await;
        app.refresh_sidebar();
        let expected_ws = app.runtime.workspace().display().to_string();

        let text = render_text(&mut app, 110, 30);
        assert!(text.contains("ocr · OpenCode in Rust"), "{text}");
        assert!(text.contains("Welcome, Cody Reichenbach"), "{text}");
        assert!(text.contains("Conversation"), "{text}");
        assert!(
            text.contains("Memory") && text.contains("Recent sessions"),
            "sidebar missing: {text}"
        );
        assert!(text.contains("Message · Enter send"), "{text}");
        assert!(text.contains("Ready"), "{text}");
        // The bottom status bar shows the current workspace directory right next to "Ready".
        assert!(
            text.contains(&format!("Ready · {expected_ws}")),
            "directory missing from status bar: {text}"
        );

        // Simulate an in-flight turn and stream events into the live overlay.
        app.running = true;
        app.live = Some(LiveAssistant::new());
        app.on_agent_event(AgentEvent::ReasoningDelta("checking files".into()));
        app.on_agent_event(AgentEvent::TextDelta("Hello Cody Reichenbach".into()));
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_1".into(),
            name: "read".into(),
            input: json!({"path": "README.md"}),
        });
        let text = render_text(&mut app, 120, 32);
        assert!(text.contains("ocr ›"), "{text}");
        assert!(text.contains("Hello Cody Reichenbach"), "{text}");
        assert!(text.contains("thinking: checking files"), "{text}");
        assert!(text.contains("read"), "{text}");
        assert!(text.contains("running"), "{text}");
        // While a turn is running the bottom bar keeps the workspace visible as "Working in <dir>".
        assert!(
            text.contains(&format!("Working in {expected_ws}")),
            "directory missing while working: {text}"
        );

        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call_1".into(),
            name: "read".into(),
            output: "line one\nline two".into(),
            is_error: false,
        });
        let text = render_text(&mut app, 120, 32);
        assert!(text.contains("line one"), "{text}");

        // Permission modal overlays the UI and shows the tool and target.
        let (respond, _decision_rx) = oneshot::channel();
        app.pending_approval = Some((
            PermissionRequest {
                tool: "bash".into(),
                target: "rm -rf build".into(),
                detail: "bash: rm -rf build".into(),
            },
            respond,
        ));
        let text = render_text(&mut app, 110, 30);
        assert!(text.contains("Permission required"), "{text}");
        assert!(text.contains("bash") && text.contains("rm -rf build"), "{text}");
        assert!(text.contains("y / Enter allow"), "{text}");
        // `n` denies and delivers the decision through the oneshot.
        let (_tx_unused, _rx_decision) = (0, 0);
        app.handle_key(key(KeyCode::Esc)).await.unwrap();
        assert!(app.pending_approval.is_none());
        assert!(app.running, "denying an approval should not cancel the turn");
    }

    #[tokio::test]
    async fn input_editing_slash_commands_and_scroll_keys() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        for ch in "hello".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Left)).await.unwrap();
        app.handle_key(key(KeyCode::Backspace)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "helo");
        app.handle_key(key(KeyCode::Char('X'))).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "helXo");
        app.handle_key(key(KeyCode::Delete)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "helX");
        app.handle_key(key(KeyCode::End)).await.unwrap();
        app.handle_key(key(KeyCode::Char('!'))).await.unwrap();
        let text = render_text(&mut app, 100, 24);
        assert!(text.contains("helX!▌"), "{text}");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.input.is_empty());

        // /help adds a system notice.
        for ch in "/help".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.notices.iter().any(|n| n.contains("Slash commands:")));
        let text = render_text(&mut app, 100, 28);
        // Follow mode scrolls to the bottom of the help, where the verbose/key notes live.
        assert!(text.contains("Permission modal"), "{text}");

        // /agent switches only to known agents.
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "agent explore".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert_eq!(app.options.agent, "explore");
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "agent nope".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert_eq!(app.options.agent, "explore");
        assert!(app.notices.last().unwrap().contains("unknown agent"));

        // /title renames and persists; /usage shows tokens; unknown commands explain themselves.
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "title Demo session".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert_eq!(app.session.meta.title, "Demo session");
        assert_eq!(
            app.runtime.load_session(&app.session.meta.id).unwrap().meta.title,
            "Demo session"
        );
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "usage".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.notices.last().unwrap().contains("Token usage"));
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "bogus".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.notices.last().unwrap().contains("Unknown command"));

        // /memory remember works from the TUI and refreshes the sidebar cache.
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "memory remember Prefer Rust in this repo".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(
            app.notices.last().unwrap().contains("Remembered"),
            "{:?}",
            app.notices.last()
        );
        assert!(
            app.memory_lines
                .iter()
                .any(|l| l.contains("Prefer Rust in this repo")),
            "{:?}",
            app.memory_lines
        );

        // PgUp/PgDn update scroll state without panicking on short content.
        app.handle_key(key(KeyCode::PageUp)).await.unwrap();
        app.handle_key(key(KeyCode::PageDown)).await.unwrap();
        // /verbose toggles full detail and back on.
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "verbose off".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(!app.verbose);
        assert!(
            app.notices.last().unwrap().contains("Verbose view OFF"),
            "{:?}",
            app.notices.last()
        );
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "verbose".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.verbose);
        // /quit sets the quit flag instead of submitting a prompt.
        app.handle_key(key(KeyCode::Char('/'))).await.unwrap();
        for ch in "quit".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.quit);
    }

    #[test]
    fn verbose_mode_renders_all_thinking_and_tool_output() {
        let reasoning = format!("{}TAIL-OF-THINKING", "reasoning step ".repeat(80));
        let output = format!("{}TAIL-OF-TOOL-OUTPUT", "tool output line\n".repeat(60));
        let tools = vec![ToolView {
            call_id: "c1".into(),
            name: "read".into(),
            input: json!({"path": "src/main.rs", "offset": 1}),
            output: Some(output),
            is_error: false,
            done: true,
        }];
        let mut verbose_lines = Vec::new();
        push_assistant_lines(&mut verbose_lines, "final", &reasoning, &tools, 100, None, true);
        let verbose_text: String = verbose_lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            verbose_text.contains("TAIL-OF-THINKING"),
            "full reasoning must be visible"
        );
        assert!(
            verbose_text.contains("TAIL-OF-TOOL-OUTPUT"),
            "full tool output must be visible"
        );
        assert!(
            verbose_text.contains("\"offset\":1"),
            "full tool input must be visible"
        );
        assert!(
            verbose_text.contains("tool output line"),
            "tool output lines must be visible"
        );

        let mut compact_lines = Vec::new();
        push_assistant_lines(&mut compact_lines, "final", &reasoning, &tools, 100, None, false);
        let compact_text: String = compact_lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !compact_text.contains("TAIL-OF-THINKING"),
            "compact mode must shorten reasoning"
        );
        assert!(
            !compact_text.contains("TAIL-OF-TOOL-OUTPUT"),
            "compact mode must shorten tool output"
        );
        assert!(
            compact_text.contains("reasoning step"),
            "compact mode still shows a preview"
        );
    }

    async fn mock_go() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let chat_calls = Arc::new(StdMutex::new(0usize));
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let chat_calls = chat_calls.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let mut first = lines.next().unwrap_or_default().split_whitespace();
                    let _method = first.next();
                    let path = first.next().unwrap_or("").to_string();
                    let mut len = 0usize;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    while buf.len() < header_end + len {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let (content_type, body) = if path == "/v1/models" {
                        (
                            "application/json",
                            json!({"data": [{
                                "id": "deepseek-v4.1-flash", "name": "DeepSeek", "recommended_api": "chat-completions",
                                "api": {"chat-completions": {}}, "limit": {"context": 100000, "output": 10000},
                                "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}}
                            }]})
                            .to_string(),
                        )
                    } else if path == "/openai/v1/chat/completions" {
                        let mut count = chat_calls.lock().unwrap();
                        *count += 1;
                        let n = *count;
                        drop(count);
                        let data = if n == 1 {
                            json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_ui", "function": {"name": "write", "arguments": "{\"path\":\"ui.txt\",\"content\":\"from tui\"}"}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string()
                        } else {
                            json!({"choices": [{"delta": {"content": "UI done, Cody Reichenbach."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 3}}).to_string()
                        };
                        ("text/event-stream", format!("data: {data}\n\ndata: [DONE]\n\n"))
                    } else {
                        ("application/json", "{}".into())
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn submitted_turn_streams_through_ui_runs_tool_persists_and_renders_final_answer() {
        let server = mock_go().await;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        paths.ensure_data_dirs().unwrap();
        let mut store = AuthStore::load(paths.auth_file()).unwrap();
        store
            .set_api_key("opencode", "tui-test-key", Some(&server))
            .unwrap();
        let runtime = Arc::new(
            AgentRuntime::new(
                &workspace,
                Config::default(),
                paths,
                Arc::new(tokio::sync::Mutex::new(store)),
                build_http_client(),
            )
            .unwrap()
            .with_go_base(&server),
        );
        let session = runtime.create_session("autopilot", None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime, session, options, tx, "Cody Reichenbach");

        // Type the prompt and press Enter through the real key handler.
        for ch in "Create ui.txt".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.running, "turn should have started");

        // Drive the UI event pump until the background worker finishes.
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.running {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "TUI turn timed out");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => app.on_app_event(event).await,
                other => panic!("unexpected UI channel state: {other:?}"),
            }
        }
        assert_eq!(
            std::fs::read_to_string(workspace.join("ui.txt")).unwrap(),
            "from tui"
        );
        assert_eq!(app.session.messages.len(), 3);
        assert_eq!(app.session.meta.title, "Create ui.txt");
        let text = render_text(&mut app, 120, 34);
        assert!(text.contains("Create ui.txt"), "{text}");
        assert!(text.contains("UI done, Cody Reichenbach."), "{text}");
        assert!(text.contains("write"), "{text}");
        assert!(text.contains("from tui"), "{text}");
        assert!(text.contains("Done in 2 step(s)"), "{text}");
        assert!(!text.contains("Working"), "{text}");

        // /sessions now lists the persisted session in the UI.
        for ch in "/sessions".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(
            app.notices.last().unwrap().contains(&app.session.meta.id),
            "{:?}",
            app.notices.last()
        );
    }
}
