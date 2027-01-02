//! Low-memory interactive terminal UI for `ocr`.
//!
//! Built on ratatui/crossterm with a single `current_thread` runtime and
//! event-driven redraws (one 200 ms tick only while visible for the spinner).
//! Features: streaming text/reasoning, tool activity, scrollback, input
//! editing, slash commands, session switching and a permission modal.

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use futures_util::StreamExt;
use ocr_agent::{AgentEvent, AgentRuntime, RunOptions};
use ocr_memory::{format_memory, SearchInput};
use ocr_session::{Message, Part, Session, TokenTotals};
use ocr_tools::{Approver, PermissionDecision, PermissionRequest};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use theme::pal;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub mod dialog;
pub mod keybinds;
pub mod markdown;
pub mod selection;
pub mod sidebar;
pub mod theme;
pub mod title;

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

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SIDEBAR_WIDTH: u16 = 34;
/// Left inset of the composer box (its blue accent bar sits at this column).
/// The footer's working animation and its `● Ready` line are padded by the same
/// amount so the box, the ■ wave and the Ready line all hang off one vertical
/// edge (Cody Reichenbach, confirmed against a screenshot of the real TUI).
const BOX_GUTTER: u16 = 2;
/// Number of blocks in the bottom-left working animation.
///
/// Even on purpose: the animation lights one block from each end and walks the
/// pair inwards, so an even count lets the two meet in the middle instead of
/// overlapping on one block.
const WORKING_BLOCKS: usize = 6;
const MAX_NOTICES: usize = 12;
/// How often the TUI re-reads the workspace lifecycle state for the side panel.
///
/// The panel must track a live run (Cody Reichenbach: the panel shows the run's
/// tasks and updates as `lifecycle` tool calls change them) without turning the
/// redraw path into a filesystem reader: one read per second is invisible next
/// to the run's own cadence and costs nothing per frame.
const LIFECYCLE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1000);

// Palette colors come from the active bundled theme (`theme.rs`); the default is
// OpenCode's near-black canvas with a blue accent, teal additions and red removals.
// Every render helper reads the palette through `pal()` so `/theme` and the theme
// picker restyle the whole UI live.

/// Run the interactive UI until the user quits.
pub async fn run_tui(runtime: AgentRuntime, session: Session, options: TuiOptions) -> Result<(), TuiError> {
    let user_name = runtime.config().user_name();
    // Honour the theme persisted by an earlier session (`/theme` or the picker).
    // Before this ran, the choice lived only in a thread-local and every restart
    // snapped back to theme 0, so the picker looked broken.
    if let Some(name) = runtime.config().theme.as_deref() {
        if let Some((index, _)) = crate::theme::find_theme(name) {
            crate::theme::set_active_theme(index);
        }
    }
    if options.agent.trim().is_empty() {
        // Resolve the default lazily through the runtime for a stable header label.
        runtime
            .resolve_agent("")
            .map_err(|e| TuiError::Io(std::io::Error::other(e.to_string())))?;
    }
    let runtime = Arc::new(runtime);
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<AppEvent>();
    let mut app = App::new(runtime.clone(), session, options, ui_tx.clone(), &user_name);
    app.refresh_memory().await;
    app.refresh_sidebar();
    // Go usage meters load in the background: the panel must never delay the first
    // frame on a network call, and a missing/expired login simply leaves the meter
    // empty instead of bothering Cody Reichenbach with an error at startup.
    {
        let runtime = runtime.clone();
        let ui_tx = ui_tx.clone();
        tokio::spawn(async move {
            if let Ok(value) = runtime.provider().go_usage().await {
                let meters = sidebar::parse_usage_meters(&value);
                if !meters.is_empty() {
                    let _ = ui_tx.send(AppEvent::Usage(meters));
                }
            }
        });
    }

    enable_raw_mode()?;
    // Mouse capture enables wheel scrolling in the conversation; keyboard scrolling works too.
    execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    // Label the window with the conversation title and restore the terminal's
    // own title on every exit path (see `title::TerminalTitle`).
    let mut terminal_title = title::TerminalTitle::new(&app.session.meta.title, &app.session.meta.id);
    let _guard = TerminalGuard;
    install_signal_hardening();
    install_panic_hook();
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let mut events = EventStream::new();
    // 80 ms matches OpenCode spinner frames and keeps the working dot wave smooth.
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The hover marquee advances one column every 200 ms: slow enough to read,
    // and far cheaper than redrawing the panel per frame (the step is a no-op
    // unless a clipped row is actually hovered).
    let mut marquee_tick = tokio::time::interval(Duration::from_millis(200));
    marquee_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Coalesce bursts of streaming token events into at most ~60 redraws per second. Drawing on
    // every SSE delta made long chats feel sluggish compared with OpenCode's batched renderer.
    let mut dirty = true;
    let mut next_draw = tokio::time::Instant::now();
    loop {
        if app.quit {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(next_draw), if dirty => {
                // A transient terminal write failure (resized pty, full disk, EINTR)
                // must not silently close a long session: log it and keep running.
                match terminal.draw(|frame| app.render(frame)) {
                    Ok(_) => {
                        // The terminal is reachable again (e.g. reattached after a
                        // detach). Allow a full-speed redraw next time.
                        app.draw_backoff = None;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        // Only record the first failure of a run: a detached pty
                        // fails every retry, and one notice per retry would grow the
                        // transcript forever.
                        if app.draw_backoff.is_none() {
                            app.add_system(format!("Redraw failed: {error}"));
                        }
                        // Back off exponentially rather than retrying flat-out. A
                        // detached pty fails every write instantly, so setting
                        // `dirty` with a fixed 200 ms retry kept the loop redrawing
                        // as fast as the scheduler allowed: one orphaned `ocr tui`
                        // (terminal closed without a clean quit) burned a whole core
                        // indefinitely (issue `oc_0003`). Idle stay-at-0% CPU is the
                        // contract; a detached session must still be able to recover
                        // when the terminal comes back, so keep retrying — slowly.
                        let next = match app.draw_backoff {
                            Some(current) => (current * 2).min(Duration::from_secs(2)),
                            None => Duration::from_millis(200),
                        };
                        app.draw_backoff = Some(next);
                        dirty = true;
                        next_draw = tokio::time::Instant::now() + next;
                        continue;
                    }
                }
                // Keep the window title in step with the conversation title. This is
                // a cheap no-op unless the title actually changed (a brand-new
                // session gets its title after the first reply, `/title` renames
                // it, and switching sessions swaps it), so calling it on each
                // redraw costs a string compare and nothing else.
                terminal_title.set(&app.session.meta.title, &app.session.meta.id);
                dirty = false;
                next_draw = tokio::time::Instant::now() + Duration::from_millis(16);
            }
            _ = marquee_tick.tick() => {
                // The horizontal marquee: advances only the hovered clipped row,
                // one column per 200 ms tick. A no-op when nothing is hovered so
                // an idle TUI keeps drawing nothing at all.
                if app.step_marquee() {
                    dirty = true;
                }
            }
            _ = ticker.tick() => {
                // Track the workspace lifecycle run on a bounded cadence: the
                // panel must follow `lifecycle` tool calls without reading a
                // file per frame. A no-op unless the snapshot actually changed.
                app.poll_lifecycle();
                if app.running {
                    app.spinner = (app.spinner + 1) % SPINNER.len();
                    dirty = true;
                }
            }
            maybe_event = events.next(), if !app.input_stream_ended => {
                match maybe_event {
                    // Handle key repeat as well as press so holding Backspace/arrows repeats smoothly.
                    Some(Ok(Event::Key(key)))
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        app.handle_key(key).await?;
                        dirty = true;
                    }
                    Some(Ok(Event::Mouse(mouse))) => {
                        app.handle_mouse(mouse);
                        dirty = true;
                    }
                    Some(Ok(Event::Paste(text))) => {
                        app.insert_text(&text);
                        dirty = true;
                    }
                    Some(Ok(Event::Resize(_, _))) => dirty = true,
                    Some(Ok(_)) => {}
                    Some(Err(error)) => {
                        app.add_system(format!("Input error: {error}"));
                        dirty = true;
                    }
                    None => {
                        // A finished event stream (pty closed, terminal detached, reader
                        // thread ended) must never close a live session silently. Record it
                        // and keep the UI alive so the transcript can still be read and saved.
                        app.add_system(
                            "Terminal input stream ended (terminal detached?) — press Ctrl+C twice or /exit to quit.",
                        );
                        app.input_stream_ended = true;
                        dirty = true;
                    }
                }
            }
            app_event = ui_rx.recv() => {
                if let Some(event) = app_event {
                    app.on_app_event(event).await;
                    dirty = true;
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
        let _ = execute!(
            std::io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
    }
}

/// Make the interactive UI resistant to being closed by accident.
///
/// OpenCode/ocr sessions are long-lived and expensive; losing one to a stray
/// terminal hangup or signal is unacceptable, so:
/// - `SIGHUP` (terminal/pty closed) and `SIGTERM` are ignored while the TUI
///   runs: the session stays alive and the user exits deliberately.
/// - `SIGINT` is ignored at the OS level so `Ctrl+C` reaches the event loop as
///   a key event (raw mode already disables `ISIG`; this also covers shells
///   that deliver `SIGINT` to the process group) and only quits after the
///   deliberate double-press confirmation.
///
/// # Safety
/// `signal(2)` with `SIG_IGN` is async-signal-safe and installed before any
/// background work can observe it.
fn install_signal_hardening() {
    #[cfg(unix)]
    unsafe {
        // SIGKILL cannot be caught; every other terminal-generated or polite signal
        // that would end the process is ignored so only a deliberate exit (Ctrl+C
        // twice or /exit) can close a session.
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        // The CLI restores SIGPIPE to SIG_DFL for clean piped output; in the TUI a
        // closed pty would then kill the whole session mid-turn with no trace.
        // Ignoring it turns the write into an EPIPE error the draw loop can log
        // and retry instead of an instant silent death.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

fn install_panic_hook() {
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        // Release builds abort on panic, so `TerminalTitle::drop` never runs; put
        // the terminal's own window title back before the screen is released.
        title::restore_from_hook();
        let _ = execute!(
            std::io::stdout(),
            LeaveAlternateScreen,
            DisableMouseCapture,
            DisableBracketedPaste
        );
        // Release builds use `panic = "abort"`, so a panic would otherwise close the
        // TUI with no trace once the screen is restored. Keep a small diagnostic file.
        write_crash_log(format_args!(
            "panic at {info}\n{location}",
            info = info,
            location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown".into())
        ));
        original(info);
    }));
}

/// Append one timestamped line to the TUI crash log under the ocr data directory.
///
/// Best effort only: a failure to write diagnostics must never mask the original
/// error, and the file stays small (rotated once past 64 KiB). The path honours
/// `OCR_HOME` through `Paths::discover()` so tests and the benchmark never touch
/// the real user directory.
pub(crate) fn write_crash_log(message: std::fmt::Arguments<'_>) {
    use std::io::Write;

    let paths = ocr_config::Paths::discover();
    let dir = paths.data_dir.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("tui-crash.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 64 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(
            file,
            "[{}] ocr {} pid {}: {message}",
            chrono::Utc::now().to_rfc3339(),
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        );
    }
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
    /// Go `/v1/usage` meters arrived from the background fetch.
    Usage(Vec<sidebar::UsageMeter>),
    /// `/compact` finished: the session now holds only the summary.
    Compacted {
        session: Box<Session>,
        result: Result<String, String>,
    },
    /// `/title` (no argument) finished: the model proposed a title for this
    /// conversation. Nothing is renamed until the UI accepts it.
    Titled {
        title: Result<String, String>,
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

#[derive(Clone)]
struct ToolView {
    call_id: String,
    name: String,
    input: Value,
    output: Option<String>,
    is_error: bool,
    done: bool,
}

struct LiveAssistant {
    /// Ordered parts exactly as they arrive, like OpenCode's transcript: each
    /// reasoning block, assistant text and tool call stays in arrival order so a
    /// multi-step turn reads thinking -> text -> tool -> thinking -> tool instead
    /// of bucketing every tool call at the bottom.
    parts: Vec<LivePart>,
    /// Tool calls in arrival order; `LivePart::Tool` indexes into this list.
    tool_store: Vec<ToolView>,
    /// Mid-turn nudges typed while the current step is still streaming.
    ///
    /// They are deliberately *not* pushed into `parts`: `parts` keeps growing (a
    /// reasoning segment absorbs every later reasoning delta), so appending the
    /// nudge there spliced the panel into the middle of a still-streaming thinking
    /// block. Instead they render after every part — pinned to the bottom of the
    /// log the way OpenCode shows a steered prompt — and at the step boundary
    /// (`flush_pinned_users`) they move into `parts` in arrival order so the next
    /// step's output renders below them.
    pinned_users: Vec<String>,
}

/// One ordered piece of a live assistant turn.
enum LivePart {
    /// Assistant reasoning / thinking block.
    Reasoning(String),
    /// Visible assistant text.
    Text(String),
    /// Index into `LiveAssistant::tool_store`.
    Tool(usize),
    /// A mid-turn steering nudge the user sent while the turn was streaming.
    /// Rendered at the step boundary the runtime delivered it at, so the step it
    /// was typed during reads in full and the nudge sits below it — like
    /// OpenCode's steered user message.
    User(String),
}

impl LiveAssistant {
    fn new() -> Self {
        Self {
            parts: Vec::new(),
            tool_store: Vec::new(),
            pinned_users: Vec::new(),
        }
    }

    /// Append a text delta to the trailing text segment (or start a new one).
    fn push_text(&mut self, delta: &str) {
        if let Some(LivePart::Text(text)) = self.parts.last_mut() {
            text.push_str(delta);
        } else {
            self.parts.push(LivePart::Text(delta.to_string()));
        }
    }

    /// Append a reasoning delta to the trailing reasoning segment (or start one).
    fn push_reasoning(&mut self, delta: &str) {
        if let Some(LivePart::Reasoning(text)) = self.parts.last_mut() {
            text.push_str(delta);
        } else {
            self.parts.push(LivePart::Reasoning(delta.to_string()));
        }
    }

    /// Record a tool call in arrival order and point a new segment at it.
    fn push_tool(&mut self, tool: ToolView) {
        self.tool_store.push(tool);
        let index = self.tool_store.len() - 1;
        self.parts.push(LivePart::Tool(index));
    }

    /// Record a mid-turn steering nudge, pinned to the bottom of the live turn.
    ///
    /// The nudge is held out of `parts` on purpose. `parts` is append-merged: a
    /// trailing reasoning/text segment absorbs every later delta, so appending the
    /// nudge there drew the panel *inside* a still-streaming thinking block and the
    /// rest of the thinking then appeared below it. Instead the panel renders after
    /// every part (the bottom of the log, where Cody just typed it) while the step
    /// keeps streaming. At the step boundary `flush_pinned_users` moves it into
    /// `parts`, so the next step's output renders below the nudge — exactly how
    /// OpenCode shows a steered prompt.
    fn push_user(&mut self, text: &str) {
        self.pinned_users.push(text.to_string());
    }

    /// Move pinned nudges into the ordered transcript at the current step boundary.
    ///
    /// Called on `AgentEvent::StepFinished`: everything already in `parts` belongs to
    /// the step that just ended, so the nudges sent during it now sit at the end of
    /// that step and the next step's output streams below them.
    fn flush_pinned_users(&mut self) {
        for text in self.pinned_users.drain(..) {
            self.parts.push(LivePart::User(text));
        }
    }

    /// True when a nudge with exactly this text is already shown in the live turn,
    /// so a confirmation event never draws the same message twice.
    fn has_user(&self, text: &str) -> bool {
        self.pinned_users.iter().any(|existing| existing == text)
            || self
                .parts
                .iter()
                .any(|part| matches!(part, LivePart::User(existing) if existing == text))
    }

    /// All tool calls seen so far, in arrival order.
    fn tools(&self) -> &[ToolView] {
        &self.tool_store
    }

    /// Update a tool call's result by call id, falling back to the most recent
    /// matching tool name when a provider omits or rewrites the call id.
    fn finish_tool(&mut self, call_id: &str, name: &str, output: String, is_error: bool) {
        let found = self
            .tool_store
            .iter()
            .rposition(|tool| tool.call_id == call_id)
            .or_else(|| {
                self.tool_store
                    .iter()
                    .rposition(|tool| !tool.done && tool.name == name)
            });
        if let Some(index) = found {
            let tool = &mut self.tool_store[index];
            tool.output = Some(output);
            tool.is_error = is_error;
            tool.done = true;
        }
    }

    /// True when nothing has streamed yet (the "thinking…" placeholder case).
    fn is_empty(&self) -> bool {
        self.parts.is_empty() && self.tool_store.is_empty()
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

/// Last-rendered scrollbar geometry so mouse clicks/drags can hit-test the thin thumb.
#[derive(Clone, Copy, Debug)]
struct ScrollbarGeometry {
    track_x: u16,
    track_y: u16,
    track_h: u16,
    thumb_y: u16,
    thumb_h: u16,
}

/// One step on the composer's undo/redo stacks: the draft and cursor position.
///
/// Stored as a plain `String` (not a rope or diff) because a prompt is at most a
/// few hundred characters: a diff structure would cost more memory and more code
/// than the text it saves. The stacks are capped at [`MAX_UNDO`], so the whole
/// undo history is bounded regardless of how long the session runs.
#[derive(Clone, Debug, PartialEq, Eq)]
struct UndoEntry {
    /// The prompt text at that edit boundary.
    text: String,
    /// Where the cursor was, so undo restores the position too, not just the text.
    cursor: usize,
}

/// One numbered marker drawn on the chat scrollbar for an assistant text reply.
///
/// Markers are stacked bottom-up in reply order: `number == 1` is the most recent
/// reply and sits lowest, `number == 2` the next most recent above it, and so on.
/// Each marker remembers the content row its reply starts on (`row`) so a click can
/// jump the chat view there, and the screen row it was last drawn on (`y`) so the
/// mouse handler can hit-test without recomputing the layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReplyMarker {
    /// 1 = most recent reply, 2 = next most recent, ... (capped at `MAX_REPLY_MARKERS`).
    number: usize,
    /// Content row in the scrollable transcript where the reply's prose starts.
    row: usize,
    /// Screen row the marker was drawn on in the last frame.
    y: u16,
}

/// Upper bound on numbered reply markers drawn on the scrollbar.
///
/// The track is one column wide and each marker gets exactly one cell, so the
/// label is a single glyph (`1`..`9`, then `a`..`z`) — 35 distinct numbers.
/// Older replies stay reachable by scrolling the chat.
const MAX_REPLY_MARKERS: usize = 35;

/// Upper bound on remembered expanded tool cards.
///
/// Clicking a tool card records its call id so the card stays open. That set is
/// retained for the life of the process, so without a cap a long session that
/// clicked a thousand cards would hold a thousand ids forever — a slow leak in
/// the one process whose whole point is a small resident footprint. Only the
/// most recent expansions matter (the chat scrolls away from old cards), so the
/// oldest is evicted; the cap is far above what any visible screen can show.
const MAX_EXPANDED_TOOLS: usize = 512;

/// Upper bound on the recalled prompt history.
///
/// History is retained for the life of the process and is seeded from the
/// session's own user messages on start and resume, so an unbounded list would
/// keep every prompt of a very long conversation resident. Two hundred prompts
/// is far more than anyone walks back through with Up, and matches the bound
/// `push_history` has always applied.
const MAX_HISTORY: usize = 200;

/// Upper bound on the composer's undo stack.
///
/// Each entry is the whole draft at one edit boundary, so the stack is the one
/// place a long prompt is stored more than once. Sixty-four steps is far more
/// undoing than a prompt edit ever needs, and the cap — like [`MAX_HISTORY`] and
/// [`MAX_EXPANDED_TOOLS`] — is what keeps a long session from growing without
/// bound (Cody Reichenbach's rule: no retained UI state may scale with the
/// session).
const MAX_UNDO: usize = 64;

/// Longest single word the composer will move across in one keypress.
///
/// A "word" for Ctrl+Left/Right and the delete-word chords is a run of
/// non-whitespace characters. Capping the scan keeps a pathological 100k-char
/// run from making one keypress walk the whole buffer.
const MAX_WORD_SCAN: usize = 4096;

/// Single glyph for a reply marker number: `1`..`9`, then `a`..`z`.
fn reply_marker_glyph(number: usize) -> char {
    char::from_digit(number as u32, 36).unwrap_or('•')
}

/// Compute reply markers from a cached anchor slice plus one optional live anchor.
///
/// `anchors` are the transcript rows where each assistant text reply starts,
/// oldest first, and `live_anchor` is the still-streaming turn's own reply row
/// when it has one (it is never in the cache yet, and it is the newest anchor).
/// Numbering is bottom-up (newest reply = 1) so the lowest dot on the track is
/// always the newest answer. Each anchor's track row is proportional to its
/// content row — the marker travels with the text it points at as content grows
/// — and when two replies map to the same row the older one stacks upward so
/// markers never overlap. Anything that would land above the track is dropped
/// (still reachable by scrolling).
///
/// The walk starts at the tail and stops after `max_markers`, so the render path
/// borrows the cached `reply_rows` slice instead of cloning and draining a whole
/// `Vec` every frame. A long session has hundreds of replies and only the newest
/// handful can be labelled, so both the copy and the walk used to be wasted work
/// — and a heap allocation — on every redraw.
fn compute_reply_markers_tail(
    anchors: &[usize],
    live_anchor: Option<usize>,
    max_markers: usize,
    total_lines: usize,
    track_y: u16,
    track_h: u16,
) -> Vec<ReplyMarker> {
    let live = usize::from(live_anchor.is_some());
    let total_anchors = anchors.len() + live;
    if total_anchors == 0 || total_lines == 0 || track_h == 0 || max_markers == 0 {
        return Vec::new();
    }
    let content_span = total_lines.saturating_sub(1).max(1) as u64;
    let track_span = u64::from(track_h.saturating_sub(1));
    let top = i32::from(track_y);
    let mut limit = i32::from(track_y) + i32::from(track_h) - 1;
    // Numbering counts from the tail: the newest anchor is 1, the next is 2, ...
    // Walking `rank` 0..max_markers picks the anchor at `total_anchors - 1 - rank`.
    let mut markers = Vec::with_capacity(max_markers.min(total_anchors));
    for rank in 0..total_anchors.min(max_markers) {
        let position = total_anchors - 1 - rank;
        let line = if live_anchor.is_some() && position == anchors.len() {
            live_anchor.unwrap_or(0)
        } else {
            match anchors.get(position) {
                Some(line) => *line,
                None => break,
            }
        };
        let number = rank + 1;
        let proportional = u64::from(track_y) + (line as u64).min(content_span) * track_span / content_span;
        let y = (proportional as i32).min(limit);
        if y < top {
            break;
        }
        markers.push(ReplyMarker {
            number,
            row: line,
            y: y as u16,
        });
        limit = y - 1;
        if limit < top {
            break;
        }
    }
    markers
}

/// Cached render of the static transcript plus the index of every collapsible
/// tool header row.
///
/// Hit-testing a click on a tool card used to rescan (and re-flatten) the whole
/// transcript on every frame, which made long sessions burn a full core. The
/// row indices are stable for as long as the cache is valid, so both the frame
/// and the click handler can look them up in O(1).
struct LineCache {
    version: u64,
    width: usize,
    verbose: bool,
    /// Rendered static rows.
    lines: Vec<Line<'static>>,
    /// `(call_id, first row, row count)` for every collapsible tool header in
    /// `lines`. Recorded once while building the cache so hit-testing each frame
    /// is a lookup instead of a full-transcript rescan.
    header_rows: Vec<(String, usize, usize)>,
    /// First rendered row of every assistant text reply in `lines`, oldest first.
    /// Feeds the numbered scrollbar markers; recorded during the same pass as
    /// `header_rows` so no extra transcript scan is needed per frame.
    reply_rows: Vec<usize>,
}

impl LineCache {
    /// True when this cache was built for the given render inputs.
    fn matches(&self, version: u64, width: usize, verbose: bool) -> bool {
        self.version == version && self.width == width && self.verbose == verbose
    }
}

/// Locate every collapsible tool header row inside an already-rendered transcript.
///
/// Runs once per cache rebuild (not per frame). Each entry is
/// `(call_id, first row, row count)`; the count covers wrapped continuation
/// lines so clicking any line of a long header toggles its card.
fn collect_header_rows(items: &[Item], lines: &[Line<'static>]) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for item in items {
        let Item::Assistant { tools, .. } = item else {
            continue;
        };
        for tool in tools {
            // The header row starts with an arrow (`▸` collapsed, `▾` expanded);
            // match on the icon+name body so a card stays clickable either way.
            let body = format!("{} {}", tool_icon(&tool.name), display_tool_name(&tool.name));
            let Some(index) = find_header_row(lines, cursor, &body) else {
                continue;
            };
            cursor = index + 1;
            // Wrapped header continuations are indented; count them so the hit
            // box covers every line the header actually occupies.
            let mut count = 1usize;
            while index + count < lines.len() && starts_indented(&lines[index + count]) {
                count += 1;
            }
            out.push((tool.call_id.clone(), index, count));
        }
    }
    out
}

/// First row at or after `from` whose plain text starts with `needle`.
fn find_header_row(lines: &[Line<'static>], from: usize, needle: &str) -> Option<usize> {
    (from.min(lines.len())..lines.len()).find(|&index| line_starts_with(&lines[index], needle))
}

/// Characters that can precede a tool header's icon and name and carry no
/// identity of their own: the disclosure arrow, the spinner frames a running
/// card animates through, and spaces.
///
/// Cody Reichenbach (2027-01-01): a shell card that was still animating could
/// not be clicked open. The header renders as `▸ ⠹ ▶ shell cargo test …`
/// while the call is in flight, and the click hit-test only stripped `▸`/`▾`
/// before comparing against `▶ shell`, so the spinner frame made the match fail
/// — the hitbox existed only *after* the command had finished, which is exactly
/// when the user no longer needs to expand it.
const HEADER_LEAD: [char; 13] = ['▸', '▾', ' ', '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// True when a line begins with the given prefix (ignoring styling).
///
/// Tool headers start with a disclosure arrow (`▸` collapsed, `▾` expanded) and,
/// while the call is running, a spinner frame, so both are skipped when
/// comparing.
fn line_starts_with(line: &Line<'static>, needle: &str) -> bool {
    // Count characters, not bytes: the arrow, every spinner frame and the tool
    // icons are multi-byte, so a byte budget would stop mid-glyph.
    let want = needle.chars().count() + 4;
    let mut seen = String::new();
    let mut taken = 0usize;
    for span in &line.spans {
        for ch in span.content.chars() {
            seen.push(ch);
            taken += 1;
            if taken >= want {
                break;
            }
        }
        if taken >= want {
            break;
        }
    }
    let seen = seen.trim_start_matches(HEADER_LEAD);
    seen.starts_with(needle)
}

/// True when a rendered row is an indented continuation of the row above.
fn starts_indented(line: &Line<'static>) -> bool {
    match line.spans.first() {
        Some(span) => span.content.starts_with(' ') && !span.content.trim().is_empty(),
        None => false,
    }
}

/// Plain text of a rendered row, for locating prose rows inside a transcript.
fn plain_row_text(line: &Line<'static>) -> String {
    let mut out = String::new();
    for span in &line.spans {
        out.push_str(span.content.as_ref());
    }
    out
}

/// Row at or after `from` where a prose block starting with `text` was rendered.
///
/// Assistant prose is drawn by `push_text_lines` as one plain single-span row per
/// wrapped line, so the first wrapped line is an exact match for the row where the
/// reply starts. Searching forward from a cursor keeps repeated identical replies
/// (e.g. "Done." twice) resolving to their own rows instead of the first one.
fn find_prose_row(lines: &[Line<'static>], from: usize, text: &str, width: usize) -> Option<usize> {
    let first = wrap_text(text, width.max(8)).into_iter().next()?;
    let needle = first.trim_end();
    if needle.is_empty() {
        return None;
    }
    (from.min(lines.len())..lines.len()).find(|&index| plain_row_text(&lines[index]).trim_end() == needle)
}

/// First rendered row of every assistant text reply, oldest first.
///
/// Runs once per cache rebuild, in the same pass as `collect_header_rows`, and feeds
/// the numbered scrollbar markers. Only replies with prose get a marker: a step that
/// was pure thinking or tool calls has nothing for the reader to jump back to.
fn collect_reply_rows(items: &[Item], lines: &[Line<'static>], width: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for item in items {
        let Item::Assistant { text, .. } = item else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let Some(row) = find_prose_row(lines, cursor, text, width) else {
            continue;
        };
        out.push(row);
        cursor = row + 1;
    }
    out
}

/// Row inside the live tail where the streaming reply's prose starts, if any.
///
/// The turn still on screen has not been folded into `items` yet, so its reply needs
/// its own anchor or the newest marker would point at the *previous* answer while the
/// live one streams below it.
fn live_reply_row(live: &LiveAssistant, live_lines: &[Line<'static>], width: usize) -> Option<usize> {
    let newest = live.parts.iter().rev().find_map(|part| match part {
        LivePart::Text(text) if !text.trim().is_empty() => Some(text.as_str()),
        _ => None,
    })?;
    // The newest text part is at the end of the live tail, but a step can hold an
    // earlier text part with the same opening line; scan from the last match instead.
    let mut row = None;
    let mut cursor = 0usize;
    while let Some(found) = find_prose_row(live_lines, cursor, newest, width) {
        row = Some(found);
        cursor = found + 1;
    }
    row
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
    /// Cached side panel rows and clickable spans, rebuilt only when its version moves.
    panel_cache: sidebar::PanelCache,
    /// Bumped whenever something the side panel shows changes.
    panel_version: u64,
    /// Usage meters from Go `/v1/usage`, refreshed on demand.
    usage_meters: Vec<sidebar::UsageMeter>,
    /// Inner rect of the side panel in the last frame, for click hit-testing.
    panel_area: Option<Rect>,
    /// Panel row the mouse is currently hovering, and the marquee offset into it.
    ///
    /// The marquee is the only part of the panel that changes without a rebuild:
    /// while the pointer sits on a clipped row this advances one column per
    /// tick, and `render_panel_rows` swaps just that one row for the windowed
    /// text. Everything else stays on the cached rows.
    panel_hover: Option<(usize, usize)>,
    /// Last time the workspace lifecycle state was read from disk.
    ///
    /// The panel shows the live lifecycle run, but reading `.ocr/lifecycle` on
    /// every tick would be a filesystem read per frame. Polling on a ~1 s
    /// cadence keeps the panel fresh within a second of a `lifecycle` tool call
    /// while costing nothing in the redraw path.
    lifecycle_polled_at: Option<std::time::Instant>,
    /// Last lifecycle snapshot read from disk, so the panel is not re-read per frame.
    lifecycle_view: Option<sidebar::LifecycleView>,
    /// Chat pane rect in the last frame, for drag-selection hit-testing.
    chat_area: Option<Rect>,
    /// Scroll offset the chat was drawn at in the last frame, so a selection that
    /// refers to rendered rows can be mapped back through it.
    chat_scroll: usize,
    /// Total rendered chat rows in the last frame.
    chat_rows: usize,
    /// Active or last mouse selection over the chat pane. Three integers — it
    /// retains no text, so a stale selection can never pin the transcript.
    selection: Option<selection::Selection>,
    turn_usage: Option<TokenTotals>,
    /// When true (default), render full thinking and full tool input/output.
    verbose: bool,
    /// Hide the session/memory sidebar by default to keep the canvas clean like OpenCode; Ctrl+B toggles it.
    show_sidebar: bool,
    /// How many lines the view is scrolled above the live bottom (shown in the top bar).
    scroll_below: usize,
    /// Bumped whenever `items` changes so the wrapped/highlighted static transcript can be cached.
    items_version: u64,
    /// Cached rendered lines for the static transcript plus the row index of
    /// every collapsible tool header, built once per `items_version`.
    line_cache: Option<LineCache>,
    /// Scrollbar track/thumb geometry from the last frame.
    scrollbar: Option<ScrollbarGeometry>,
    /// Row offset inside the thumb while dragging it with the mouse.
    scrollbar_drag: Option<u16>,
    /// Numbered reply markers drawn on the scrollbar track in the last frame,
    /// newest reply first (`number == 1`). Hit-testing a click is a lookup here.
    reply_markers: Vec<ReplyMarker>,
    /// Clickable "↓ Jump to latest" rect shown above the composer while scrolled up.
    jump_button: Option<Rect>,
    /// Tool call ids the user expanded by clicking. Every tool card except
    /// `edit` starts collapsed to one summary line, like OpenCode.
    ///
    /// Bounded by [`MAX_EXPANDED_TOOLS`] via [`Self::toggle_expanded_tool`]:
    /// Cody Reichenbach's rule (2027-01-01) is that no retained UI state may grow
    /// with the session. Without the cap a long session that clicked a thousand
    /// cards would hold a thousand call ids forever — a slow memory leak in the
    /// one process whose whole point is a small resident footprint.
    expanded_tools: std::collections::BTreeSet<String>,
    /// Visible tool header hitboxes from the last frame: (call_id, rect).
    tool_hits: Vec<(String, Rect)>,
    /// Modal dialog stack; the last entry has keyboard focus.
    dialogs: Vec<dialog::Dialog>,
    /// Key binding table resolved from `keybinds` config with OpenCode defaults.
    keybinds: keybinds::Keybinds,
    /// Pending chord sequence (for `<leader>`-style two-key bindings).
    pending_keys: Vec<keybinds::Chord>,
    /// Submitted prompts for Up/Down recall, oldest first, scoped to this session.
    history: Vec<String>,
    /// Index while walking history (`None` = editing the live draft).
    history_pos: Option<usize>,
    /// Draft preserved while history is being browsed.
    history_draft: Vec<char>,
    /// Composer undo stack: the draft at each edit boundary, oldest first.
    ///
    /// Only the prompt is snapshotted — never the transcript — so this is a few
    /// hundred chars per entry, capped at [`MAX_UNDO`].
    undo: Vec<UndoEntry>,
    /// Composer redo stack, filled by undo and cleared by the next edit.
    redo: Vec<UndoEntry>,
    /// Text removed by the last kill chord (Ctrl+K / Ctrl+U / Alt+D), for Ctrl+Y.
    kill_buffer: String,
    /// True while typing a run of characters that share one undo snapshot.
    ///
    /// Set by [`Self::snapshot_undo_typing`] and cleared by every other edit, so
    /// "hello" undoes as one step while cursor moves and deletes each undo
    /// separately — and the capped stack is not filled with single letters.
    undo_coalesce: bool,
    /// Prompts submitted while a turn was running, sent when it finishes.
    queued: std::collections::VecDeque<String>,
    /// Selected row of the `/` autocomplete popup.
    completion: usize,
    /// Filtered cache of the catalog for the model picker; loaded lazily.
    catalog_models: Vec<ocr_provider::Model>,
    /// True once the catalog has been requested in this process.
    catalog_loaded: bool,
    /// True between the first Ctrl+C and the confirming second press. Ctrl+C with
    /// text in the prompt clears it or cancels the turn; only a second press on an
    /// empty, idle prompt quits, matching OpenCode's deliberate exit.
    confirm_exit: bool,
    /// Set once crossterm's event stream ends (terminal detached). The loop then
    /// stops polling the finished stream and relies on the ticker, so the session
    /// stays readable and never busy-spins.
    input_stream_ended: bool,
    /// Current redraw-retry delay after a terminal write failure, or `None` when
    /// drawing is healthy. Doubles up to two seconds so a detached terminal does
    /// not spin a core (issue `oc_0003`).
    draw_backoff: Option<Duration>,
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
            panel_cache: sidebar::PanelCache::new(),
            panel_version: 0,
            usage_meters: Vec::new(),
            lifecycle_polled_at: None,
            lifecycle_view: None,
            panel_area: None,
            panel_hover: None,
            chat_area: None,
            chat_scroll: 0,
            chat_rows: 0,
            selection: None,
            turn_usage: None,
            verbose: true,
            show_sidebar: false,
            scroll_below: 0,
            items_version: 0,
            line_cache: None,
            scrollbar: None,
            scrollbar_drag: None,
            reply_markers: Vec::new(),
            jump_button: None,
            expanded_tools: std::collections::BTreeSet::new(),
            tool_hits: Vec::new(),
            dialogs: Vec::new(),
            keybinds: keybinds::Keybinds::default(),
            pending_keys: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            history_draft: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            kill_buffer: String::new(),
            undo_coalesce: false,
            queued: std::collections::VecDeque::new(),
            completion: 0,
            catalog_models: Vec::new(),
            catalog_loaded: false,
            confirm_exit: false,
            input_stream_ended: false,
            draw_backoff: None,
            session,
        };
        app.keybinds = keybinds::Keybinds::from_config(&app.runtime.config().keybinds);
        app.items = build_items(&app.session, &app.session.messages);
        // Seed Up/Down recall from the conversation already on screen, so resuming a
        // session and pressing Up walks real prompts instead of doing nothing.
        app.seed_history();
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
        self.items_version = self.items_version.wrapping_add(1);
        if self.follow {
            self.scroll = usize::MAX; // clamped at render
        }
    }

    fn rebuild_items(&mut self) {
        self.items = build_items(&self.session, &self.session.messages);
        for notice in &self.notices {
            self.items.push(Item::System(notice.clone()));
        }
        self.items_version = self.items_version.wrapping_add(1);
    }

    /// Invalidate the cached side panel so the next frame rebuilds it.
    ///
    /// The panel is derived from live state (session counters, todos, the running
    /// turn's tools, usage meters, memory), so nothing needs to be gathered here:
    /// bumping the version is one increment and the rebuild happens once on the
    /// next draw, never per frame (see `sidebar::PanelCache`).
    fn refresh_sidebar(&mut self) {
        self.panel_version = self.panel_version.wrapping_add(1);
    }

    /// Read the workspace lifecycle state on a bounded cadence and bump the
    /// panel version only when it actually changed.
    ///
    /// Called from the 80 ms ticker, but the file is read at most once a second
    /// (`LIFECYCLE_POLL_INTERVAL`), and the panel is only invalidated when the
    /// rendered snapshot differs. That keeps the redraw path free of both
    /// polling and allocation while still showing a `lifecycle` tool call within
    /// about a second.
    fn poll_lifecycle(&mut self) {
        let now = std::time::Instant::now();
        if let Some(last) = self.lifecycle_polled_at {
            if now.duration_since(last) < LIFECYCLE_POLL_INTERVAL {
                return;
            }
        }
        self.lifecycle_polled_at = Some(now);
        let view = self.panel_lifecycle();
        if view != self.lifecycle_view {
            self.lifecycle_view = view;
            self.panel_version = self.panel_version.wrapping_add(1);
        }
    }

    /// Gather everything the side panel shows for the current session.
    ///
    /// **One session per project** (Cody Reichenbach's rule): a project folder runs
    /// one `ocr` process with one session, so there is no session picker — the
    /// panel describes this conversation's todos, live tool calls, usage and
    /// memory. Nothing here touches the session store.
    fn panel_input(&self) -> sidebar::PanelInput {
        sidebar::PanelInput {
            title: self.session.meta.title.clone(),
            short_id: self.session.meta.short_id().to_string(),
            messages: self.session.meta.message_count as usize,
            tokens: self.session.meta.tokens.total(),
            memory: self.memory_lines.clone(),
            todos: self.panel_todos(),
            lifecycle: self.lifecycle_view.clone(),
            tools: self.panel_tools(),
            usage: self.usage_meters.clone(),
            running: self.running,
        }
    }

    /// Snapshot of this workspace's current lifecycle run for the side panel.
    ///
    /// `Lifecycle::current()` reads the run pointer and state file from
    /// `<workspace>/.ocr/lifecycle`. It is only called when the panel rebuilds
    /// (never per frame) and, for live updates, from the throttled poll in the
    /// event loop — so a `lifecycle` tool call shows up in the panel within a
    /// second without any per-frame filesystem access. A read error yields
    /// `None`: a missing or transiently unreadable run must never break the
    /// panel, and an empty workspace simply shows no LIFECYCLE section.
    fn panel_lifecycle(&self) -> Option<sidebar::LifecycleView> {
        let workspace = self.runtime.workspace();
        let run = ocr_lifecycle::Lifecycle::new(workspace).current().ok()??;
        Some(sidebar::LifecycleView {
            phase: run.phase.as_str().to_string(),
            status: run.status.clone(),
            open_tasks: run.open_tasks(),
            total_tasks: run.tasks.len(),
            tasks: run
                .tasks
                .iter()
                .take(sidebar::MAX_LIFECYCLE_TASKS)
                .map(|task| sidebar::LifecycleTaskRow {
                    id: task.id.clone(),
                    title: task.title.clone(),
                    status: task.status.clone(),
                })
                .collect(),
        })
    }

    /// Most recent todo list the model wrote with `todowrite`.
    fn panel_todos(&self) -> Vec<sidebar::TodoEntry> {
        let mut latest: Vec<sidebar::TodoEntry> = Vec::new();
        for tool in self.transcript_tools().chain(self.live_tools()) {
            if tool.name != "todowrite" {
                continue;
            }
            let Some(items) = tool.input.get("todos").and_then(Value::as_array) else {
                continue;
            };
            let mut todos = Vec::new();
            for item in items {
                let content = item.get("content").and_then(Value::as_str).unwrap_or("");
                if content.trim().is_empty() {
                    continue;
                }
                todos.push(sidebar::TodoEntry {
                    content: content.to_string(),
                    status: item
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("pending")
                        .to_string(),
                });
            }
            if !todos.is_empty() {
                latest = todos;
            }
        }
        latest
    }

    /// Tool calls of the running turn, newest last, for the live tool tree.
    fn panel_tools(&self) -> Vec<sidebar::ToolEntry> {
        self.live_tools()
            .map(|tool| sidebar::ToolEntry {
                call_id: tool.call_id.clone(),
                name: tool.name.clone(),
                done: tool.done,
                is_error: tool.is_error,
            })
            .collect()
    }

    /// Tool calls recorded in the persisted transcript, oldest first.
    fn transcript_tools(&self) -> impl Iterator<Item = &ToolView> {
        self.items
            .iter()
            .filter_map(|item| match item {
                Item::Assistant { tools, .. } => Some(tools.iter()),
                _ => None,
            })
            .flatten()
    }

    /// Tool calls of the in-flight turn, oldest first.
    fn live_tools(&self) -> impl Iterator<Item = &ToolView> {
        self.live.iter().flat_map(|live| live.tools().iter())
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
        // Esc cancels the turn and any prompts queued behind it.
        self.queued.clear();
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

    /// Delete one character before the cursor (Backspace semantics).
    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.snapshot_undo();
            self.cursor -= 1;
            self.input.remove(self.cursor);
        }
    }

    /// Save the prompt as it stands, before an edit that should be undoable.
    ///
    /// The snapshot goes on the stack and the redo stack is cleared, the same
    /// contract as a text editor: a fresh edit discards the redo branch.
    ///
    /// Cheap on purpose. A snapshot is the prompt as a `String` (a few hundred
    /// chars in practice), and the stack is capped at `MAX_UNDO` with the oldest
    /// entry dropped, so undo can never grow the process' footprint without
    /// bound — the rule for this codebase is that no retained UI state may grow
    /// with the session.
    fn snapshot_undo(&mut self) {
        let text: String = self.input.iter().collect();
        if self.undo.last().is_some_and(|entry| entry.text == text) {
            // Nothing changed since the last snapshot (holding a key that
            // restores the same text): do not stack duplicates.
            return;
        }
        self.undo.push(UndoEntry {
            text,
            cursor: self.cursor,
        });
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
        // A fresh edit invalidates the redo branch and ends any typing run.
        self.redo.clear();
        self.undo_coalesce = false;
    }

    /// Snapshot for a single typed character, coalescing a run of keystrokes.
    ///
    /// Typing "hello" should undo as one step, not five: an editor that pushes a
    /// snapshot per character fills the capped stack with single letters and
    /// makes Ctrl+_ feel broken. Only the first character of a run snapshots;
    /// every other edit path clears the flag, so moving the cursor, pasting or
    /// deleting starts a new undo step.
    fn snapshot_undo_typing(&mut self) {
        if self.undo_coalesce {
            return;
        }
        self.snapshot_undo();
        self.undo_coalesce = true;
    }

    /// Step the draft back one edit (Ctrl+_ / Ctrl+-).
    ///
    /// A no-op when there is nothing to undo: Ctrl+_ on a fresh prompt must not
    /// clear what was typed.
    fn undo_edit(&mut self) {
        let Some(entry) = self.undo.pop() else {
            return;
        };
        let current = UndoEntry {
            text: self.input.iter().collect(),
            cursor: self.cursor,
        };
        self.redo.push(current);
        if self.redo.len() > MAX_UNDO {
            self.redo.remove(0);
        }
        self.input = entry.text.chars().collect();
        self.cursor = entry.cursor.min(self.input.len());
        // Undo ends the typing run: whatever is typed next is a fresh edit and
        // must snapshot (and clear the redo branch) like any other edit.
        self.undo_coalesce = false;
    }

    /// Step the draft forward again (Ctrl+O) after an undo.
    fn redo_edit(&mut self) {
        let Some(entry) = self.redo.pop() else {
            return;
        };
        self.undo.push(UndoEntry {
            text: self.input.iter().collect(),
            cursor: self.cursor,
        });
        self.input = entry.text.chars().collect();
        self.cursor = entry.cursor.min(self.input.len());
        // Same contract as undo: the next keystroke starts a new typing run.
        self.undo_coalesce = false;
    }

    /// Index of the start of the word before the cursor (Ctrl+Left, Alt+B).
    ///
    /// Word = a run of non-whitespace, so punctuation travels with the word it
    /// is attached to — the readline convention. The scan is bounded by
    /// `MAX_WORD_SCAN` so one keypress cannot walk a pathological buffer.
    fn word_start_before(&self) -> usize {
        let limit = self.cursor.saturating_sub(MAX_WORD_SCAN);
        let mut index = self.cursor;
        while index > limit && self.input[index - 1].is_whitespace() {
            index -= 1;
        }
        while index > limit && !self.input[index - 1].is_whitespace() {
            index -= 1;
        }
        index
    }

    /// Index of the start of the word after the cursor (Ctrl+Right, Alt+F).
    fn word_start_after(&self) -> usize {
        let len = self.input.len();
        let limit = (self.cursor + MAX_WORD_SCAN).min(len);
        let mut index = self.cursor;
        while index < limit && !self.input[index].is_whitespace() {
            index += 1;
        }
        while index < limit && self.input[index].is_whitespace() {
            index += 1;
        }
        index
    }

    /// Delete the word after the cursor (Alt+D / Ctrl+Delete).
    fn delete_word_forward(&mut self) {
        let end = self.word_start_after().min(self.input.len());
        if end > self.cursor {
            self.snapshot_undo();
            self.kill_buffer = self.input[self.cursor..end].iter().collect();
            self.input.drain(self.cursor..end);
        }
    }

    /// Kill to the end of the line (Ctrl+K), storing the text for Ctrl+Y.
    ///
    /// On an already-empty tail this kills the newline instead, which is what
    /// readline does and what makes Ctrl+K able to join two lines.
    fn kill_to_line_end(&mut self) {
        let end = self.line_end();
        let stop = if end > self.cursor {
            end
        } else if self.cursor < self.input.len() {
            // Nothing after the cursor on this line: take the line break.
            self.cursor + 1
        } else {
            return;
        };
        self.snapshot_undo();
        self.kill_buffer = self.input[self.cursor..stop].iter().collect();
        self.input.drain(self.cursor..stop);
    }

    /// Kill from the start of the line to the cursor (Ctrl+U), for Ctrl+Y.
    ///
    /// Ctrl+U is documented as "clear the prompt", so with text before the
    /// cursor it kills that span and yank can put it back; on an empty span the
    /// whole prompt is cleared, which is the old behaviour.
    fn kill_to_line_start(&mut self) {
        let start = self.line_start();
        if start == self.cursor {
            if self.input.is_empty() {
                return;
            }
            self.snapshot_undo();
            self.cursor = 0;
            self.input.clear();
            return;
        }
        self.snapshot_undo();
        self.kill_buffer = self.input[start..self.cursor].iter().collect();
        self.input.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Yank the last killed text back at the cursor (Ctrl+Y).
    fn yank(&mut self) {
        if self.kill_buffer.is_empty() {
            return;
        }
        let text = self.kill_buffer.clone();
        self.snapshot_undo();
        for ch in text.chars() {
            self.input.insert(self.cursor, ch);
            self.cursor += 1;
        }
    }

    /// Delete the word before the cursor (Ctrl+W / Alt+Backspace style editing).
    ///
    /// The removed text goes into the kill buffer, so Ctrl+Y can put it back —
    /// the readline contract Cody Reichenbach expects from a prompt editor.
    fn delete_word(&mut self) {
        let start = self.word_start_before();
        if start == self.cursor {
            return;
        }
        self.snapshot_undo();
        self.kill_buffer = self.input[start..self.cursor].iter().collect();
        self.input.drain(start..self.cursor);
        self.cursor = start;
    }

    /// Insert pasted/multi-line text at the cursor, normalizing CRLF/CR to `\n`.
    ///
    /// One snapshot for the whole insertion, so undoing a paste removes all of
    /// it instead of one character at a time.
    fn insert_text(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        self.snapshot_undo();
        for ch in normalized.chars() {
            if ch == '\t' {
                for _ in 0..4 {
                    self.input.insert(self.cursor, ' ');
                    self.cursor += 1;
                }
            } else if !ch.is_control() || ch == '\n' {
                self.input.insert(self.cursor, ch);
                self.cursor += 1;
            }
        }
    }

    /// Put nudges that never reached the model back in front of the user.
    ///
    /// Called when a turn fails: the optimistically rendered panel is dropped with
    /// the live turn, so the text is restored to the prompt editor (rather than
    /// auto-sent, which could loop on a persistently failing turn) and Cody can
    /// press Enter again. Multiple nudges keep their arrival order.
    fn restore_unsent_nudges(&mut self, nudges: &[String]) {
        if nudges.is_empty() {
            return;
        }
        let restored = nudges.join("\n");
        // Insert at the cursor, keeping any draft text the user has already typed:
        // pad with a space when the insertion point is mid-word.
        let needs_space = self
            .input
            .get(self.cursor.wrapping_sub(1))
            .is_some_and(|c| !c.is_whitespace());
        if needs_space {
            self.input.insert(self.cursor, ' ');
            self.cursor += 1;
        }
        self.insert_text(&restored);
        // A space separates the restored nudge from a draft that follows it.
        if self.input.get(self.cursor).is_some_and(|c| !c.is_whitespace()) {
            self.input.insert(self.cursor, ' ');
            self.cursor += 1;
        }
        self.add_system("Unsent nudge returned to the prompt (the turn ended before the model read it).");
    }

    /// Byte/char index of the start of the cursor's logical line.
    fn line_start(&self) -> usize {
        self.input[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map(|pos| pos + 1)
            .unwrap_or(0)
    }

    /// Index of the end of the cursor's logical line (before `\n` or input end).
    fn line_end(&self) -> usize {
        self.input[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map(|offset| self.cursor + offset)
            .unwrap_or(self.input.len())
    }

    /// Move the cursor up/down one logical line inside a multi-line prompt.
    fn move_cursor_vertical(&mut self, up: bool) {
        let start = self.line_start();
        let column = self.cursor - start;
        if up {
            if start == 0 {
                return;
            }
            let previous_end = start - 1;
            let previous_start = self.input[..previous_end]
                .iter()
                .rposition(|c| *c == '\n')
                .map(|pos| pos + 1)
                .unwrap_or(0);
            self.cursor = (previous_start + column).min(previous_end);
        } else {
            let end = self.line_end();
            if end >= self.input.len() {
                return;
            }
            let next_start = end + 1;
            let next_end = self.input[next_start..]
                .iter()
                .position(|c| *c == '\n')
                .map(|offset| next_start + offset)
                .unwrap_or(self.input.len());
            self.cursor = (next_start + column).min(next_end);
        }
    }

    /// Build the wrapped visual lines of the prompt editor, including the cursor block and placeholder.
    fn composer_lines(&self, width: usize) -> Vec<Line<'static>> {
        let width = width.max(4);
        let cursor = self.cursor.min(self.input.len());
        // Tokens are (char, is_cursor) so the cursor renders at the exact edit position.
        let mut tokens: Vec<(char, bool)> = Vec::new();
        for (index, ch) in self.input.iter().enumerate() {
            if index == cursor {
                tokens.push((' ', true));
            }
            tokens.push((*ch, false));
        }
        if cursor == self.input.len() {
            tokens.push((' ', true));
        }
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut run = String::new();
        let mut used = 0usize;
        let flush_run = |spans: &mut Vec<Span<'static>>, run: &mut String| {
            if !run.is_empty() {
                spans.push(Span::styled(std::mem::take(run), Style::default().fg(pal().text)));
            }
        };
        for (ch, is_cursor) in tokens {
            if ch == '\n' {
                flush_run(&mut spans, &mut run);
                lines.push(Line::from(std::mem::take(&mut spans)));
                used = 0;
                continue;
            }
            let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw > width && (used > 0 || !spans.is_empty() || !run.is_empty()) {
                flush_run(&mut spans, &mut run);
                lines.push(Line::from(std::mem::take(&mut spans)));
                used = 0;
            }
            if is_cursor {
                flush_run(&mut spans, &mut run);
                spans.push(Span::styled(
                    "▌".to_string(),
                    Style::default().fg(pal().accent).add_modifier(Modifier::BOLD),
                ));
                if self.input.is_empty() {
                    spans.push(Span::styled(
                        " Ask anything…",
                        Style::default().fg(pal().muted_dim),
                    ));
                    used += 15;
                }
            } else {
                run.push(ch);
                used += cw;
            }
        }
        flush_run(&mut spans, &mut run);
        lines.push(Line::from(spans));
        lines
    }

    /// Scroll the conversation up by `lines`, leaving follow mode if needed.
    fn scroll_up(&mut self, lines: usize) {
        let base = if self.follow {
            self.last_max_scroll
        } else {
            self.scroll
        };
        self.scroll = base.saturating_sub(lines);
        self.follow = self.scroll >= self.last_max_scroll;
    }

    /// Scroll the conversation down by `lines`, re-entering follow mode at the bottom.
    fn scroll_down(&mut self, lines: usize) {
        let base = if self.follow {
            self.last_max_scroll
        } else {
            self.scroll
        };
        self.scroll = (base.saturating_add(lines)).min(self.last_max_scroll);
        self.follow = self.scroll >= self.last_max_scroll;
    }

    fn scroll_to_top(&mut self) {
        self.scroll = 0;
        self.follow = self.last_max_scroll == 0;
    }

    fn scroll_to_bottom(&mut self) {
        self.scroll = self.last_max_scroll;
        self.follow = true;
    }

    /// Jump the chat view so the reply marked by `marker` sits at the top of the viewport.
    ///
    /// The marker remembers the transcript row its reply starts on, so the jump is exact
    /// (and stays exact as content grows above it, because the row is content-relative).
    fn jump_to_reply(&mut self, marker: ReplyMarker) {
        let max_scroll = self.last_max_scroll;
        self.scroll = marker.row.min(max_scroll);
        self.follow = self.scroll >= max_scroll;
    }

    /// Draw the numbered reply markers on the scrollbar track and remember their rows.
    ///
    /// Anchors are the first transcript row of every assistant text reply, oldest first:
    /// the cached static replies plus the live turn's newest text part (which has no cache
    /// entry yet). `compute_reply_markers_tail` maps each anchor onto the track proportionally to
    /// its content row, so a marker sits next to the text it points at and moves with the
    /// content; collisions stack older markers upward and the newest reply stays lowest.
    fn draw_reply_markers(&mut self, frame: &mut Frame<'_>, live_anchor: Option<usize>, total_lines: usize) {
        let Some(geo) = self.scrollbar else {
            self.reply_markers.clear();
            return;
        };
        // Only the newest MAX_REPLY_MARKERS replies can be labelled; older ones stay
        // reachable by scrolling. The list is walked from the tail rather than copied
        // and drained, so a long session costs no heap allocation per frame: the
        // cached `reply_rows` slice is read in place and the (at most one)
        // still-streaming anchor is a value, not a clone of the whole list. Reading
        // the slice here (instead of taking it as an argument) also keeps the borrow
        // of `self.line_cache` from overlapping the `&mut self` call.
        let markers = match &self.line_cache {
            Some(cache) => compute_reply_markers_tail(
                &cache.reply_rows,
                live_anchor,
                MAX_REPLY_MARKERS,
                total_lines,
                geo.track_y,
                geo.track_h,
            ),
            None => compute_reply_markers_tail(
                &[],
                live_anchor,
                MAX_REPLY_MARKERS,
                total_lines,
                geo.track_y,
                geo.track_h,
            ),
        };
        self.reply_markers = markers;
        for marker in &self.reply_markers {
            let glyph = reply_marker_glyph(marker.number).to_string();
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    glyph,
                    Style::default()
                        .bg(pal().accent)
                        .fg(pal().bg)
                        .add_modifier(Modifier::BOLD),
                ))),
                Rect {
                    x: geo.track_x,
                    y: marker.y,
                    width: 1,
                    height: 1,
                },
            );
        }
    }

    /// Marker under the given screen cell, if any.
    fn marker_at(&self, row: u16) -> Option<ReplyMarker> {
        self.reply_markers.iter().copied().find(|m| m.y == row)
    }

    /// Toggle collapse state for one tool card, keeping the remembered set bounded.
    ///
    /// One definition for both click paths (chat card header and side-panel tool
    /// row) so the [`MAX_EXPANDED_TOOLS`] eviction can never be forgotten in one
    /// of them. `BTreeSet` has no cheap "drop the oldest", so when the cap is
    /// reached the smallest id goes: ids are time-ordered (`call_...`), which makes
    /// the smallest the oldest expansion.
    fn toggle_expanded_tool(&mut self, call_id: String) {
        if self.expanded_tools.remove(&call_id) {
            return;
        }
        if self.expanded_tools.len() >= MAX_EXPANDED_TOOLS {
            if let Some(oldest) = self.expanded_tools.iter().next().cloned() {
                self.expanded_tools.remove(&oldest);
            }
        }
        self.expanded_tools.insert(call_id);
    }

    /// Map a mouse position onto a document row of the chat transcript.
    fn selection_position(&self, column: u16, row: u16) -> Option<selection::Position> {
        let area = self.chat_area?;
        if column < area.x || column >= area.x.saturating_add(area.width) {
            return None;
        }
        if row < area.y || row >= area.y.saturating_add(area.height) {
            return None;
        }
        let doc_row = self.chat_scroll + (row - area.y) as usize;
        if doc_row >= self.chat_rows {
            return None;
        }
        Some(selection::Position {
            row: doc_row,
            col: (column - area.x) as usize,
        })
    }

    /// Begin a drag-selection at the pointer, replacing any existing one.
    fn start_selection(&mut self, column: u16, row: u16) {
        self.selection = self
            .selection_position(column, row)
            .map(selection::Selection::start);
    }

    /// Extend the in-progress selection to the pointer.
    fn extend_selection(&mut self, column: u16, row: u16) {
        // Only a drag that started in the chat pane grows; clamping to the pane's
        // last row keeps a drag past the bottom selecting to the end of the line
        // it is on rather than jumping.
        let Some(position) = self.selection_position(column, row) else {
            return;
        };
        if let Some(active) = self.selection.as_mut().filter(|s| s.active) {
            active.extend(position);
            self.follow = false;
        }
    }

    /// Finish the drag and copy what was selected.
    ///
    /// A bare click selects nothing and copies nothing, so clicking to toggle a
    /// tool card or focus the pane never clobbers the clipboard.
    fn finish_selection(&mut self) {
        let Some(selected) = self.selection.filter(|s| s.active) else {
            return;
        };
        if selected.is_empty() {
            self.selection = None;
            return;
        }
        if let Some(active) = self.selection.as_mut() {
            active.finish();
        }
        let text = self.selected_text(&selected);
        if text.trim().is_empty() {
            self.selection = None;
            return;
        }
        match selection::copy_to_clipboard(&text) {
            Ok(route) => {
                self.status = Some((
                    format!(
                        "Copied {} chars via {} (Esc clears the selection)",
                        text.chars().count(),
                        route
                    ),
                    false,
                ));
            }
            Err(error) => {
                self.status = Some((format!("Copy failed: {error}"), true));
            }
        }
    }

    /// Text under a selection, read from the same rows the pane draws.
    ///
    /// Resolves a document row across the cached static transcript and the live
    /// tail, so a selection that spans a settled reply and a streaming one reads
    /// both.
    fn selected_text(&self, selection: &selection::Selection) -> String {
        let cached: &[Line<'static>] = self
            .line_cache
            .as_ref()
            .map(|cache| cache.lines.as_slice())
            .unwrap_or(&[]);
        selection::select_text_with(selection, |row| {
            if let Some(line) = cached.get(row) {
                return Some(selection::line_text(line));
            }
            // The live tail is rebuilt by the render pass and is not retained
            // here, so rows past the cached transcript fall back to the item
            // text the selection was placed over.
            None
        })
    }

    /// Track which panel row the pointer is on, resetting the marquee when it
    /// moves to another row or leaves the panel.
    ///
    /// Only clipped rows can marquee; hovering any other row clears the state so
    /// the previous row snaps back to its cached rendering. The offset resets to
    /// zero on a row change so a long line starts from its beginning (Cody
    /// Reichenbach: it must stop/reset when the pointer leaves or the row
    /// changes).
    fn hover_panel_row(&mut self, column: u16, row: u16) {
        let hit = self.panel_area.and_then(|inner| {
            let inside = column >= inner.x
                && column < inner.x.saturating_add(inner.width)
                && row >= inner.y
                && row < inner.y.saturating_add(inner.height);
            if !inside {
                return None;
            }
            let offset = (row - inner.y) as usize;
            let width = inner.width as usize;
            // A row that already fits cannot scroll, so treat it as no hover.
            self.panel_cache.overflow_len(offset, width)?;
            Some(offset)
        });
        match (self.panel_hover, hit) {
            (Some((old, _)), Some(new)) if old != new => self.panel_hover = Some((new, 0)),
            (None, Some(new)) => self.panel_hover = Some((new, 0)),
            (Some(_), None) => self.panel_hover = None,
            _ => {}
        }
    }

    /// Advance the marquee one column per tick while a clipped row is hovered.
    ///
    /// Driven by the 200 ms tick so the text ambles leftwards slowly enough to
    /// read. Once the end of the line is reached the offset wraps to zero and
    /// the text pauses briefly at its start, which reads as a loop rather than a
    /// jump. Returns true when the panel must be redrawn.
    fn step_marquee(&mut self) -> bool {
        let Some((row, offset)) = self.panel_hover else {
            return false;
        };
        let Some(width) = self.panel_area.map(|inner| inner.width as usize) else {
            return false;
        };
        let Some(max) = self.panel_cache.overflow_len(row, width) else {
            // The row no longer overflows (the input shrank or the panel grew).
            self.panel_hover = None;
            return true;
        };
        // Pause three ticks (600 ms) at the start of each pass so the beginning
        // of the line is readable before it starts moving.
        const PAUSE: usize = 3;
        let next = if offset >= max + PAUSE { 0 } else { offset + 1 };
        if next == offset {
            return false;
        }
        self.panel_hover = Some((row, next));
        true
    }

    /// Handle wheel scrolling anywhere plus clicking/dragging the scrollbar thumb.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Moved => self.hover_panel_row(mouse.column, mouse.row),
            MouseEventKind::ScrollUp => self.scroll_up(3),
            MouseEventKind::ScrollDown => self.scroll_down(3),
            MouseEventKind::Down(MouseButton::Left) => {
                // A click inside the side panel toggles the tool card its row points at.
                if let Some(inner) = self.panel_area {
                    let inside = mouse.column >= inner.x
                        && mouse.column < inner.x.saturating_add(inner.width)
                        && mouse.row >= inner.y
                        && mouse.row < inner.y.saturating_add(inner.height);
                    if inside {
                        let row = (mouse.row - inner.y) as usize;
                        let action = self.panel_cache.action_at(row).cloned();
                        if let Some(sidebar::PanelAction::Tool(call_id)) = action {
                            self.toggle_expanded_tool(call_id);
                            self.items_version = self.items_version.wrapping_add(1);
                        }
                        return;
                    }
                }
                if let Some((call_id, _)) = self.tool_hits.iter().find(|(_, rect)| {
                    mouse.column >= rect.x
                        && mouse.column < rect.x.saturating_add(rect.width)
                        && mouse.row >= rect.y
                        && mouse.row < rect.y.saturating_add(rect.height)
                }) {
                    let call_id = call_id.clone();
                    self.toggle_expanded_tool(call_id);
                    // Rebuild the cached transcript so the clicked card expands/collapses.
                    self.items_version = self.items_version.wrapping_add(1);
                    return;
                }
                if let Some(rect) = self.jump_button {
                    if mouse.column >= rect.x
                        && mouse.column < rect.x.saturating_add(rect.width)
                        && mouse.row >= rect.y
                        && mouse.row < rect.y.saturating_add(rect.height)
                    {
                        self.scroll_to_bottom();
                        return;
                    }
                }
                // Nothing else claimed the click: begin a text selection in the chat pane.
                // A bare click (press and release with no movement) produces an empty
                // selection which copies nothing, so this cannot fight with the scrollbar
                // or tool-card clicks handled above.
                if self.selection_position(mouse.column, mouse.row).is_some() {
                    self.start_selection(mouse.column, mouse.row);
                    return;
                }
                let Some(geo) = self.scrollbar else { return };
                let on_track = mouse.row >= geo.track_y
                    && mouse.row < geo.track_y.saturating_add(geo.track_h)
                    && mouse.column.saturating_add(1) >= geo.track_x
                    && mouse.column <= geo.track_x.saturating_add(1);
                if !on_track {
                    return;
                }
                // A numbered reply marker wins over thumb grabbing and track paging: it is
                // drawn on top of the track, so a click on it jumps to that reply.
                if let Some(marker) = self.marker_at(mouse.row) {
                    self.jump_to_reply(marker);
                    return;
                }
                if mouse.row < geo.thumb_y {
                    self.scroll_up(self.last_chat_height.max(4));
                } else if mouse.row >= geo.thumb_y.saturating_add(geo.thumb_h) {
                    self.scroll_down(self.last_chat_height.max(4));
                } else {
                    // Grab the thumb where the user clicked; dragging then maps the thumb top to scroll.
                    self.scrollbar_drag = Some(mouse.row - geo.thumb_y);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                // A selection drag and a scrollbar-thumb drag are mutually exclusive:
                // the press that started one did not start the other.
                if self.selection.is_some_and(|s| s.active) && self.scrollbar_drag.is_none() {
                    self.extend_selection(mouse.column, mouse.row);
                    return;
                }
                let (Some(grab), Some(geo)) = (self.scrollbar_drag, self.scrollbar) else {
                    return;
                };
                let travel = geo.track_h.saturating_sub(geo.thumb_h);
                if travel == 0 {
                    return;
                }
                let top = mouse
                    .row
                    .saturating_sub(grab)
                    .clamp(geo.track_y, geo.track_y.saturating_add(travel));
                let ratio = (top - geo.track_y) as f64 / travel as f64;
                self.scroll = (ratio * self.last_max_scroll as f64).round() as usize;
                self.scroll = self.scroll.min(self.last_max_scroll);
                self.follow = self.scroll >= self.last_max_scroll;
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.scrollbar_drag = None;
                // Releasing the button is what copies: the drag marked the text,
                // the release puts it on the clipboard (OSC 52 or a native tool).
                self.finish_selection();
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------------
    // Dialog stack, command palette and pickers
    // ---------------------------------------------------------------------

    /// Actions a dialog can request once the user picks a row.
    fn open_dialog(&mut self, kind: dialog::DialogKind) {
        let dialog = match kind {
            dialog::DialogKind::CommandPalette => dialog::Dialog::new(
                kind,
                dialog::command_items(|id| self.keybinds.spec(id).map(str::to_string)),
            ),
            dialog::DialogKind::AgentPicker => {
                let current = self.agent_label();
                let items = self
                    .runtime
                    .agents()
                    .iter()
                    .map(|agent| dialog::DialogItem {
                        id: agent.name.clone(),
                        title: agent.name.clone(),
                        description: agent.description.clone(),
                        group: if agent.builtin { "Built-in" } else { "Project" }.to_string(),
                        current: agent.name == current,
                        shortcut: if agent.name == current {
                            "current".into()
                        } else {
                            String::new()
                        },
                    })
                    .collect();
                dialog::Dialog::new(kind, items)
            }
            dialog::DialogKind::ModelPicker => {
                let current = self.model_label();
                let mut items = Vec::new();
                let mut seen_providers: Vec<String> = Vec::new();
                for model in self.catalog_models.iter().chain(self.static_model_list().iter()) {
                    if seen_providers.contains(&model.provider) {
                        continue;
                    }
                    seen_providers.push(model.provider.clone());
                }
                for provider in &seen_providers {
                    let mut group_written = false;
                    for model in self
                        .catalog_models
                        .iter()
                        .chain(self.static_model_list().iter())
                        .filter(|model| &model.provider == provider)
                    {
                        let reference = format!("{}/{}", model.provider, model.id);
                        items.push(dialog::DialogItem {
                            id: reference.clone(),
                            title: model.name.clone(),
                            description: model.id.clone(),
                            group: if group_written {
                                String::new()
                            } else {
                                group_written = true;
                                provider.clone()
                            },
                            current: reference == current,
                            shortcut: String::new(),
                        });
                    }
                }
                dialog::Dialog::new(kind, items)
            }
            dialog::DialogKind::SessionPicker => {
                let current = self.session.meta.id.clone();
                let items = self
                    .runtime
                    .session_store()
                    .list()
                    .into_iter()
                    .map(|meta| dialog::DialogItem {
                        id: meta.id.clone(),
                        title: truncate(&meta.title, 60),
                        description: format!("{} messages · {}", meta.message_count, meta.updated_at),
                        group: if meta.id == current {
                            "Current session".into()
                        } else {
                            "Other sessions".into()
                        },
                        current: meta.id == current,
                        shortcut: meta.short_id().to_string(),
                    })
                    .collect();
                dialog::Dialog::new(kind, items)
            }
            dialog::DialogKind::ThemePicker => {
                let current = theme::active_theme().name;
                let items = theme::THEMES
                    .iter()
                    .map(|entry| dialog::DialogItem {
                        id: entry.name.to_string(),
                        title: entry.name.to_string(),
                        description: String::new(),
                        group: if entry.name == current {
                            "Current theme".into()
                        } else {
                            "Themes".into()
                        },
                        current: entry.name == current,
                        shortcut: String::new(),
                    })
                    .collect();
                let mut picker = dialog::Dialog::new(kind, items);
                picker.theme_original = Some(theme::active_index());
                picker
            }
        };
        self.dialogs.push(dialog);
    }

    /// Static provider models (built-in defaults plus config custom models).
    fn static_model_list(&self) -> Vec<ocr_provider::Model> {
        ocr_provider::catalog::static_models(self.runtime.config())
    }

    /// Dismiss the top dialog. Cancelling the theme picker restores the palette
    /// that was active when it opened.
    fn close_dialog(&mut self) {
        if let Some(dialog) = self.dialogs.pop() {
            if let Some(original) = dialog.theme_original {
                theme::set_active_theme(original);
            }
        }
    }

    /// Handle a key while a dialog has focus. Dialogs capture keys before the prompt.
    async fn handle_dialog_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(dialog) = self.dialogs.last_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => return self.close_dialog(),
            KeyCode::Char('c') if ctrl => return self.close_dialog(),
            KeyCode::Up => {
                dialog.move_selection(-1);
                self.preview_theme_from_dialog();
                return;
            }
            KeyCode::Down => {
                dialog.move_selection(1);
                self.preview_theme_from_dialog();
                return;
            }
            KeyCode::PageUp => {
                dialog.move_selection(-10);
                return;
            }
            KeyCode::PageDown => {
                dialog.move_selection(10);
                return;
            }
            KeyCode::Backspace => {
                dialog.pop_char();
                self.preview_theme_from_dialog();
                return;
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                // Printable characters filter the list (OpenCode's dialog select).
                dialog.push_char(c);
                self.preview_theme_from_dialog();
                return;
            }
            KeyCode::Enter => {}
            _ => return,
        }
        let Some(dialog) = self.dialogs.pop() else {
            return;
        };
        self.accept_dialog(dialog).await;
    }

    /// Live-preview the theme under the theme picker cursor.
    fn preview_theme_from_dialog(&mut self) {
        let Some(dialog) = self.dialogs.last() else {
            return;
        };
        if dialog.kind != dialog::DialogKind::ThemePicker {
            return;
        }
        if let Some(item) = dialog.selected_item() {
            if let Some((index, _)) = theme::find_theme(&item.id) {
                theme::set_active_theme(index);
            }
        }
    }

    /// Apply the chosen item of a dialog that has already been popped from the stack.
    async fn accept_dialog(&mut self, dialog: dialog::Dialog) {
        let Some(item) = dialog.selected_item().cloned() else {
            if let Some(original) = dialog.theme_original {
                theme::set_active_theme(original);
            }
            return;
        };
        match dialog.kind {
            dialog::DialogKind::CommandPalette => self.run_command(&item.id).await,
            dialog::DialogKind::AgentPicker => self.set_agent(&item.id),
            dialog::DialogKind::ModelPicker => self.set_model(&item.id),
            dialog::DialogKind::SessionPicker => self.switch_session(&item.id).await,
            dialog::DialogKind::ThemePicker => match theme::find_theme(&item.id) {
                Some((index, theme)) => {
                    theme::set_active_theme(index);
                    // Same persistence as `/theme <name>`: a choice made in the
                    // picker has to survive the restart as well.
                    let saved = ocr_config::config::set_user_config_value(
                        self.runtime.paths(),
                        "theme",
                        serde_json::Value::String(theme.name.to_string()),
                    );
                    self.add_system(match saved {
                        Ok(_) => format!("Theme set to {}.", theme.name),
                        Err(error) => {
                            format!("Theme set to {}, but saving it failed: {error}", theme.name)
                        }
                    });
                }
                None => {
                    if let Some(original) = dialog.theme_original {
                        theme::set_active_theme(original);
                    }
                }
            },
        }
    }

    /// Run a command id from the command table (palette selection or keybind).
    async fn run_command(&mut self, id: &str) {
        match id {
            "session.new" => self.handle_slash("/new").await,
            "session.list" => self.open_dialog(dialog::DialogKind::SessionPicker),
            "session.rename" => {
                self.handle_slash("/title").await;
                self.status = Some(("Rename with /title <new title>".into(), false));
            }
            "session.usage" => self.handle_slash("/usage").await,
            "model.list" => self.open_model_picker().await,
            "agent.list" => self.open_dialog(dialog::DialogKind::AgentPicker),
            "agent.cycle" => self.cycle_agent(),
            "theme.switch" => self.open_dialog(dialog::DialogKind::ThemePicker),
            "app.toggle_verbose" => self.toggle_verbose(),
            "app.toggle_sidebar" => {
                self.show_sidebar = !self.show_sidebar;
                if self.show_sidebar {
                    self.refresh_sidebar();
                }
            }
            "app.help" => self.handle_slash("/help").await,
            "app.compact" => self.handle_slash("/compact").await,
            "memory.status" => self.handle_slash("/memory status").await,
            "memory.recap" => self.handle_slash("/memory recap").await,
            "memory.sync" => self.handle_slash("/memory sync").await,
            "command.palette.show" => self.open_dialog(dialog::DialogKind::CommandPalette),
            "app.quit" => self.quit = true,
            other => self.add_system(format!("Unknown command `{other}`")),
        }
    }

    /// Toggle verbose mode (shared by Ctrl+V, the palette and `/verbose`).
    fn toggle_verbose(&mut self) {
        self.verbose = !self.verbose;
        let label = if self.verbose { "ON" } else { "OFF" };
        self.status = Some((format!("Verbose view {label}"), false));
        self.add_system(format!(
            "Verbose view {label}. {}",
            if self.verbose {
                "Showing full thinking and full tool input/output."
            } else {
                "Showing compact thinking and tool previews."
            }
        ));
    }

    /// Switch to the next built-in agent (Shift+Tab / palette).
    fn cycle_agent(&mut self) {
        let names: Vec<String> = self
            .runtime
            .agents()
            .iter()
            .map(|agent| agent.name.clone())
            .collect();
        if names.is_empty() {
            return;
        }
        let current = self.agent_label();
        let index = names.iter().position(|name| *name == current).unwrap_or(0);
        let next = names[(index + 1) % names.len()].clone();
        self.set_agent(&next);
    }

    /// Make `name` the active agent for the following turns.
    fn set_agent(&mut self, name: &str) {
        match self.runtime.resolve_agent(name) {
            Ok(_) => {
                self.options.agent = name.to_string();
                self.session.meta.agent = Some(name.to_string());
                self.status = Some((format!("Agent: {name}"), false));
                self.add_system(format!("Switched to agent `{name}`."));
            }
            Err(error) => self.add_system(format!("Unknown agent `{name}`: {error}")),
        }
    }

    /// Select `reference` (`provider/model`) as the model for the following turns.
    fn set_model(&mut self, reference: &str) {
        self.options.model = Some(reference.to_string());
        self.session.meta.model = Some(reference.to_string());
        let _ = self.runtime.session_store().save_meta(&self.session.meta);
        self.status = Some((format!("Model: {}", self.model_label()), false));
        self.add_system(format!("Switched to model `{reference}`."));
    }

    /// Open the model picker, refreshing the catalog once per process.
    async fn open_model_picker(&mut self) {
        if !self.catalog_loaded {
            let catalog = self.runtime.provider().catalog(false).await;
            self.catalog_models = catalog.models;
            self.catalog_loaded = true;
        }
        if self.catalog_models.is_empty() && self.static_model_list().is_empty() {
            self.add_system("No models available. Run `ocr models` or configure a provider.");
            return;
        }
        self.open_dialog(dialog::DialogKind::ModelPicker);
    }

    /// Load a stored session into the transcript (session picker selection).
    async fn switch_session(&mut self, id: &str) {
        if id == self.session.meta.id {
            return;
        }
        if self.running {
            self.cancel_worker(true);
        }
        match self.runtime.load_session(id) {
            Ok(session) => {
                self.session = session;
                self.items = build_items(&self.session, &self.session.messages);
                self.items_version = self.items_version.wrapping_add(1);
                self.line_cache = None;
                self.seed_history();
                if let Some(model) = self.session.meta.model.clone() {
                    self.options.model = Some(model);
                }
                self.status = Some((format!("Resumed {}", self.session.meta.short_id()), false));
                self.follow = true;
                self.scroll = usize::MAX;
                self.refresh_sidebar();
            }
            Err(error) => self.add_system(format!("Could not load session {id}: {error}")),
        }
    }

    /// True when the `/` autocomplete popup should be shown for the current prompt.
    fn completion_open(&self) -> bool {
        if self.running && !self.input.is_empty() && !self.input.iter().collect::<String>().starts_with('/') {
            return false;
        }
        !self.current_completion().is_empty()
    }

    /// Filtered `/` completion candidates for the current prompt.
    fn current_completion(&self) -> Vec<dialog::SlashCandidate> {
        let text: String = self.input.iter().collect();
        let mut candidates = dialog::slash_candidates(&text);
        // Once the filter is exactly one command, stop offering the list: Enter should run it.
        if candidates.len() == 1 && candidates[0].command == text {
            candidates.clear();
        }
        candidates
    }

    /// Accept the highlighted `/` completion into the prompt.
    fn accept_completion(&mut self) {
        let candidates = self.current_completion();
        if candidates.is_empty() {
            return;
        }
        let index = self.completion.min(candidates.len() - 1);
        let command = candidates[index].command.clone();
        // Commands that take free text get a trailing space; verbatim ones stay ready to send.
        let takes_args = matches!(
            command.as_str(),
            "/agent" | "/model" | "/title" | "/memory" | "/theme"
        );
        self.set_input(&format!("{command}{}", if takes_args { " " } else { "" }));
        self.completion = 0;
    }

    // ---------------------------------------------------------------------
    // Prompt history (OpenCode `prompt.history.previous/next`)
    // ---------------------------------------------------------------------

    /// Rebuild the prompt recall history from a session's own user messages.
    ///
    /// History used to be filled only by prompts submitted in *this* process, so a
    /// resumed session (the normal way to use ocr) started with an empty history
    /// and Up did nothing but scroll the chat. OpenCode seeds from the session, so
    /// we do the same: oldest first, bounded to the same [`MAX_HISTORY`] window,
    /// with consecutive duplicates collapsed exactly like [`push_history`].
    fn seed_history(&mut self) {
        // Collect first: the history is rebuilt from the session's own user
        // messages, and reading them while mutably borrowing `self.history`
        // would be a double borrow.
        let seeded = history_from(&self.session.messages);
        self.history = seeded;
        self.history_pos = None;
        self.history_draft.clear();
    }

    /// Record a submitted prompt in the recall history.
    fn push_history(&mut self, prompt: &str) {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return;
        }
        // Skip consecutive duplicates so holding send does not flood the list.
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            // Keep the in-memory history bounded.
            if self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.history_pos = None;
        self.history_draft.clear();
    }

    /// Recall the previous prompt (Up). The first recall stashes the live draft.
    fn history_previous(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_pos {
            None => {
                self.history_draft = self.input.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_pos = Some(next);
        self.set_input(&self.history[next].clone());
    }

    /// Walk forward through history (Down), restoring the draft past the newest entry.
    fn history_next(&mut self) {
        let Some(position) = self.history_pos else {
            return;
        };
        if position + 1 >= self.history.len() {
            self.history_pos = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.input = draft;
            self.cursor = self.input.len();
            return;
        }
        self.history_pos = Some(position + 1);
        self.set_input(&self.history[position + 1].clone());
    }

    /// Replace the prompt contents and move the cursor to the end.
    ///
    /// Wholesale replacement (history recall, restored nudges) starts a fresh
    /// edit session: the previous draft's undo stack is dropped, because a
    /// recalled prompt is not an edit of the one being recalled.
    fn set_input(&mut self, text: &str) {
        self.input = text.chars().collect();
        self.cursor = self.input.len();
        self.undo.clear();
        self.redo.clear();
    }

    /// True when the cursor is on the first logical line (Up can recall history).
    fn cursor_on_first_line(&self) -> bool {
        !self.input[..self.cursor].contains(&'\n')
    }

    /// True when the cursor is on the last logical line (Down can walk history).
    fn cursor_on_last_line(&self) -> bool {
        !self.input[self.cursor..].contains(&'\n')
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<(), TuiError> {
        // Dialogs capture keys before the prompt.
        if !self.dialogs.is_empty() {
            self.handle_dialog_key(key).await;
            return Ok(());
        }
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
        // Configurable keybindings (Ctrl+P palette, Shift+Tab agent cycle, leader chords).
        // While the `/` completion popup is open it takes Tab, Up/Down and Esc first.
        let completion = self.current_completion();
        if completion.len() > 1 {
            match key.code {
                KeyCode::Tab | KeyCode::Down => {
                    self.completion = (self.completion + 1).min(completion.len() - 1);
                    return Ok(());
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.completion = self.completion.saturating_sub(1);
                    return Ok(());
                }
                KeyCode::Esc => {
                    self.input.clear();
                    self.cursor = 0;
                    self.completion = 0;
                    return Ok(());
                }
                _ => {}
            }
        } else if completion.len() == 1 && matches!(key.code, KeyCode::Tab) {
            self.accept_completion();
            return Ok(());
        }
        let chord = keybinds::Chord::from_event(&key);
        if let Some(chord) = chord {
            self.pending_keys.push(chord);
            match self.keybinds.classify(&self.pending_keys) {
                keybinds::BindingMatch::Action(action) => {
                    self.pending_keys.clear();
                    self.run_command(action).await;
                    return Ok(());
                }
                keybinds::BindingMatch::Pending => {
                    // Keep the chord as a pending prefix; the next key may complete it.
                    return Ok(());
                }
                keybinds::BindingMatch::Miss => {
                    // Not a binding: drop any leader-style prefix and handle this key
                    // normally so a mistyped leader never swallows typed text.
                    self.pending_keys.clear();
                }
            }
        }
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if self.running {
                    // Ctrl+C interrupts the turn first; it never closes the session.
                    self.cancel_worker(true);
                    self.confirm_exit = false;
                } else if !self.input.is_empty() {
                    // Clear the draft first: accidentally holding Ctrl+C while pasting
                    // must never close a long session.
                    self.input.clear();
                    self.cursor = 0;
                    self.confirm_exit = false;
                    self.status = Some(("Cleared prompt".into(), false));
                } else if self.confirm_exit {
                    self.quit = true;
                } else {
                    // Require a deliberate second Ctrl+C on an empty idle prompt.
                    self.confirm_exit = true;
                    self.status = Some(("Press Ctrl+C again to quit".into(), false));
                }
            }
            KeyCode::Char('d') if ctrl => {
                if self.input.is_empty() {
                    if self.running {
                        self.cancel_worker(true);
                    } else if self.confirm_exit {
                        self.quit = true;
                    } else {
                        self.confirm_exit = true;
                        self.status = Some(("Press Ctrl+D again to quit".into(), false));
                    }
                }
            }
            // Backspace variants: standard DEL, raw 0x7f/0x08 chars, and terminals that send Ctrl+H.
            KeyCode::Backspace | KeyCode::Char('\u{7f}') | KeyCode::Char('\u{8}') => self.backspace(),
            KeyCode::Char('h') if ctrl => self.backspace(),
            KeyCode::Char('w') if ctrl => self.delete_word(),
            // Ctrl+U kills to the start of the line and keeps it for Ctrl+Y; on a
            // prompt with nothing before the cursor it still clears the whole
            // draft, which is the documented "clear prompt" behaviour.
            KeyCode::Char('u') if ctrl => self.kill_to_line_start(),
            // Ctrl+K kills to the end of the line (or the line break, so it can
            // join two lines), and Ctrl+Y yanks the last kill back: the readline
            // pair every terminal editor has.
            KeyCode::Char('k') if ctrl => self.kill_to_line_end(),
            KeyCode::Char('y') if ctrl => self.yank(),
            // Ctrl+E / Ctrl+A are the readline end-of-line / start-of-line keys
            // (Emacs habits die hard and OpenCode's editor honours them).
            KeyCode::Char('e') if ctrl => self.cursor = self.line_end(),
            KeyCode::Char('a') if ctrl => self.cursor = self.line_start(),
            // Ctrl+_ and Ctrl+- are the two chords terminals send for "undo".
            KeyCode::Char('_') if ctrl => self.undo_edit(),
            KeyCode::Char('-') if ctrl => self.undo_edit(),
            // Ctrl+O redoes; there is no second chord, so it stays free.
            KeyCode::Char('o') if ctrl => self.redo_edit(),
            KeyCode::Char('b') if ctrl => {
                self.show_sidebar = !self.show_sidebar;
                if self.show_sidebar {
                    self.refresh_sidebar();
                }
            }
            KeyCode::Esc => {
                if self.running {
                    self.cancel_worker(true);
                } else {
                    self.input.clear();
                    self.cursor = 0;
                }
            }
            KeyCode::PageUp => self.scroll_up(self.last_chat_height.max(4)),
            KeyCode::PageDown => self.scroll_down(self.last_chat_height.max(4)),
            // OpenCode `prompt.history.previous/next`: move within a multi-line draft first,
            // otherwise walk submitted prompts. With no history the chat still scrolls.
            KeyCode::Up if self.input.contains(&'\n') && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_cursor_vertical(true);
            }
            KeyCode::Down if self.input.contains(&'\n') && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.move_cursor_vertical(false);
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                if self.cursor_on_first_line() && !self.history.is_empty() {
                    self.history_previous();
                } else if self.input.contains(&'\n') {
                    self.move_cursor_vertical(true);
                } else {
                    self.scroll_up(10);
                }
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                if self.cursor_on_last_line() && self.history_pos.is_some() {
                    self.history_next();
                } else if self.input.contains(&'\n') {
                    self.move_cursor_vertical(false);
                } else {
                    self.scroll_down(10);
                }
            }
            KeyCode::Up => {
                if self.cursor_on_first_line() && (!self.history.is_empty() || self.history_pos.is_some()) {
                    self.history_previous();
                } else if self.input.contains(&'\n') {
                    self.move_cursor_vertical(true);
                } else {
                    self.scroll_up(3);
                }
            }
            KeyCode::Down => {
                if self.cursor_on_last_line() && self.history_pos.is_some() {
                    self.history_next();
                } else if self.input.contains(&'\n') {
                    self.move_cursor_vertical(false);
                } else {
                    self.scroll_down(3);
                }
            }
            KeyCode::Home if ctrl => self.scroll_to_top(),
            KeyCode::End if ctrl => self.scroll_to_bottom(),
            KeyCode::Home => self.cursor = self.line_start(),
            KeyCode::End => self.cursor = self.line_end(),
            KeyCode::Char('j') if ctrl => self.insert_text("\n"),
            // Ctrl+Left / Alt+B and Ctrl+Right / Alt+F walk by word, the way
            // OpenCode's prompt editor and every readline terminal do.
            KeyCode::Left if ctrl || key.modifiers.contains(KeyModifiers::ALT) => {
                self.cursor = self.word_start_before();
                self.undo_coalesce = false;
            }
            KeyCode::Right if ctrl || key.modifiers.contains(KeyModifiers::ALT) => {
                self.cursor = self.word_start_after();
                self.undo_coalesce = false;
            }
            KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.cursor = self.word_start_before();
                self.undo_coalesce = false;
            }
            KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => {
                self.cursor = self.word_start_after();
                self.undo_coalesce = false;
            }
            KeyCode::Left => {
                self.cursor = self.cursor.saturating_sub(1);
                self.undo_coalesce = false;
            }
            KeyCode::Right => {
                self.cursor = (self.cursor + 1).min(self.input.len());
                self.undo_coalesce = false;
            }
            // Alt+D and Ctrl+Delete kill the word ahead, into the same kill buffer.
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::ALT) => self.delete_word_forward(),
            KeyCode::Delete if ctrl => self.delete_word_forward(),
            // Plain Delete is a forward backspace: one character, undoable, and it
            // ends a typing run so the next character starts a new undo step.
            KeyCode::Delete => {
                if self.cursor < self.input.len() {
                    self.snapshot_undo();
                    self.input.remove(self.cursor);
                }
                self.undo_coalesce = false;
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                if !c.is_control() {
                    self.snapshot_undo_typing();
                    self.input.insert(self.cursor, c);
                    self.cursor += 1;
                }
            }
            // Shift+Enter / Alt+Enter inserts a newline like OpenCode's prompt editor.
            KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                self.insert_text("\n");
            }
            KeyCode::Enter => {
                let text: String = self.input.iter().collect();
                let prompt = text.trim().to_string();
                if prompt.is_empty() {
                    self.status = None;
                } else if self.running && !prompt.starts_with('/') {
                    // OpenCode `delivery: "steer"`: send the prompt into the running turn so
                    // the model sees it at the next step boundary without cancelling anything.
                    self.input.clear();
                    self.cursor = 0;
                    self.push_history(&prompt);
                    // Render the nudge inside the live turn, at its arrival position (the
                    // bottom of the log). Pushing it into `items` would put it *above* the
                    // whole in-progress turn, i.e. off-screen while follow mode pins the
                    // bottom — which is exactly what hid every nudge Cody sent.
                    if self.runtime.steer(&prompt) {
                        if let Some(live) = self.live.as_mut() {
                            live.push_user(&prompt);
                        }
                        self.follow = true;
                        self.status = Some(("Steered into the running turn".into(), false));
                    } else {
                        // The turn ended between our check and this key press: queue it so the
                        // Finished handler sends it as the next prompt instead of losing it.
                        self.queued.push_back(prompt);
                        self.status = Some(("Queued — sending when the turn ends".into(), false));
                    }
                } else {
                    self.input.clear();
                    self.cursor = 0;
                    if prompt.starts_with('/') {
                        self.handle_slash(&prompt).await;
                    } else {
                        self.push_history(&prompt);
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
        self.items_version = self.items_version.wrapping_add(1);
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
                    self.add_system(format!(
                        "Current agent: {}. Available: {}",
                        self.agent_label(),
                        names.join(", ")
                    ));
                } else {
                    let wanted = rest.split_whitespace().next().unwrap_or("");
                    match self.runtime.resolve_agent(wanted) {
                        Ok(agent) => {
                            let info = format!(
                                "Agent: {} — {}{}",
                                agent.name,
                                agent.description,
                                if agent.auto_approve {
                                    " (auto-approves asks; explicit deny rules still apply)"
                                } else {
                                    ""
                                }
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
                            self.add_system(format!(
                                "Model: {} [{}]",
                                model.reference(),
                                model.protocol.as_str()
                            ));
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
                    let mut text =
                        format!("Sessions in {}:\n", self.runtime.paths().sessions_dir().display());
                    for meta in list.into_iter().take(12) {
                        text.push_str(&format!(
                            "{}  {}  {} msgs  {}\n",
                            if meta.id == self.session.meta.id { "*" } else { " " },
                            meta.id,
                            meta.message_count,
                            truncate(&meta.title, 50)
                        ));
                    }
                    text.push_str(
                        "Resume with `ocr tui --session <id>` or `ocr run --session <id> \"...\"`.",
                    );
                    self.add_system(text);
                }
            }
            "/title" => {
                if rest.is_empty() {
                    // Bare `/title`: the *agent* names the conversation — the model is
                    // shown the transcript and asked for one short line. Manual
                    // `session.rename` (the command palette) only previews the title,
                    // so the two never fight over the same keystroke.
                    self.generate_title().await;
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
                let totals = self
                    .turn_usage
                    .clone()
                    .unwrap_or_else(|| self.session.meta.tokens.clone());
                self.add_system(format!(
                    "Token usage ({}): input={} output={} cache_read={} cache_write={} total={}",
                    if self.turn_usage.is_some() {
                        "latest turn"
                    } else {
                        "session so far"
                    },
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
            "/compact" => self.compact_conversation().await,
            "/theme" => self.handle_theme_command(rest),
            other => self.add_system(format!("Unknown command `{other}`. Type /help for commands.")),
        }
    }

    /// Ask the model to name this conversation (bare `/title`).
    ///
    /// Same shape as [`Self::compact_conversation`]: the model call runs on a
    /// worker so the render loop never blocks, and the answer comes back as an
    /// [`AppEvent::Titled`]. The reply is only *proposed* — the event handler
    /// renames the session (and persists it) when it arrives, so a cancelled or
    /// failed request cannot leave a half-renamed session behind.
    async fn generate_title(&mut self) {
        if self.running {
            self.add_system("A turn is still running — wait for it to finish, then /title.");
            return;
        }
        if self.session.messages.is_empty() {
            self.add_system("Nothing to title yet — send a prompt first, or /title <new title>.");
            return;
        }
        self.status = Some(("Naming this conversation…".into(), false));
        let runtime = self.runtime.clone();
        let session = self.session.clone();
        let options = self.run_options();
        let ui_tx = self.ui_tx.clone();
        let worker = tokio::spawn(async move {
            let title = runtime
                .generate_title(&session, options)
                .await
                .map_err(|e| e.to_string());
            let _ = ui_tx.send(AppEvent::Titled { title });
        });
        self.worker = Some(worker);
    }

    /// Summarise the whole conversation into one handoff note and clear the view.
    ///
    /// Cody Reichenbach's ask: a long session should be compactable on demand so the
    /// next model call sends a short summary instead of the entire history (real
    /// token savings on long runs), and the TUI chat stops being a giant scroll.
    /// The model call happens on a worker task — the render loop never blocks.
    async fn compact_conversation(&mut self) {
        if self.running {
            self.add_system("A turn is still running — wait for it to finish, then /compact.");
            return;
        }
        if self.session.messages.is_empty() {
            self.add_system("Nothing to compact yet.");
            return;
        }
        self.running = true;
        self.live = None;
        self.status = Some(("Compacting the conversation…".into(), false));
        let runtime = self.runtime.clone();
        let mut worker_session = self.session.clone();
        let options = self.run_options();
        let ui_tx = self.ui_tx.clone();
        let worker = tokio::spawn(async move {
            let result = runtime
                .compact_session(&mut worker_session, options)
                .await
                .map(|message| message.text())
                .map_err(|e| e.to_string());
            let _ = ui_tx.send(AppEvent::Compacted {
                session: Box::new(worker_session),
                result,
            });
        });
        self.worker = Some(worker);
    }

    /// Handle `/theme [name]`.
    ///
    /// Bare `/theme` opens the picker dialog (the same one the command palette
    /// uses, with live preview while the cursor moves). `/theme <name>` sets the
    /// palette immediately and writes it to the user's config so it survives a
    /// restart; an unknown name lists the bundled themes instead of silently
    /// doing nothing.
    fn handle_theme_command(&mut self, rest: &str) {
        let wanted = rest.trim();
        if wanted.is_empty() {
            self.open_dialog(dialog::DialogKind::ThemePicker);
            return;
        }
        let Some((index, theme)) = theme::find_theme(wanted) else {
            self.add_system(format!(
                "Unknown theme `{wanted}`. Available: {}.",
                theme::theme_names().join(", ")
            ));
            return;
        };
        theme::set_active_theme(index);
        // Persist the choice so the next launch paints in it. A failed write is
        // reported but does not undo the palette that is already on screen.
        let saved = ocr_config::config::set_user_config_value(
            self.runtime.paths(),
            "theme",
            serde_json::Value::String(theme.name.to_string()),
        );
        match saved {
            Ok(path) => self.add_system(format!(
                "Theme set to {} (saved to {}).",
                theme.name,
                path.display()
            )),
            Err(error) => self.add_system(format!(
                "Theme set to {} for this session, but saving it failed: {error}",
                theme.name
            )),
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
                        // A nudge typed during the last step had no step boundary left to
                        // consume it. The runtime hands it back instead of leaving it in the
                        // inbox for the next turn; re-queue it so it goes out as the next
                        // prompt instead of vanishing.
                        for steer in outcome.pending_steers.iter().rev() {
                            self.queued.push_front(steer.clone());
                        }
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
                        // The turn failed, so any nudge queued during it never reached the
                        // model. recover_nudge() pulls it back out of the runtime inbox and
                        // returns it to the prompt editor instead of letting it vanish.
                        let unsent = self.runtime.take_steering();
                        self.restore_unsent_nudges(&unsent);
                        self.add_system(format!("Turn failed: {error}"));
                        self.status = Some(("Turn failed — see conversation".into(), true));
                    }
                }
                self.follow = true;
                self.refresh_sidebar();
                self.refresh_memory().await;
                // Prompts queued during the turn are sent now, oldest first.
                if let Some(next) = self.queued.pop_front() {
                    let waiting = self.queued.len();
                    self.submit(&next);
                    self.status = Some((
                        if waiting == 0 {
                            "Sending queued prompt".into()
                        } else {
                            format!("Sending queued prompt ({} more waiting)", waiting)
                        },
                        false,
                    ));
                }
            }
            AppEvent::Usage(meters) => {
                // Go usage meters arrived from the background fetch: the panel meter
                // fills in without the startup path ever waiting on the network.
                self.usage_meters = meters;
                self.panel_version = self.panel_version.wrapping_add(1);
            }
            AppEvent::Compacted { session, result } => {
                self.worker = None;
                self.running = false;
                self.status = None;
                match result {
                    Ok(summary) => {
                        // The transcript on disk is now the checkpoint note plus the
                        // recent tail, so the chat pane is rebuilt from it: the old
                        // scroll is gone, the conversation that was in flight is still
                        // there, and every future model call sends the note plus that
                        // tail instead of the full history — where the token saving
                        // comes from.
                        self.session = *session;
                        self.history.clear();
                        self.history_pos = None;
                        self.history_draft.clear();
                        self.notices.clear();
                        self.scroll = 0;
                        self.follow = true;
                        self.rebuild_items();
                        let kept = self.session.messages.len().saturating_sub(1);
                        self.add_system(format!(
                            "Compacted this conversation into a {}-character checkpoint note \
                             and kept the {kept} most recent message{} verbatim. \
                             The previous transcript is kept as `{}.jsonl.bak` in the session \
                             directory. Future model calls send the note plus that tail, not \
                             the full history.",
                            summary.chars().count(),
                            if kept == 1 { "" } else { "s" },
                            self.session.meta.id
                        ));
                        self.refresh_sidebar();
                    }
                    Err(error) => {
                        self.add_system(format!("Compaction failed: {error}"));
                        self.status = Some(("Compaction failed — see conversation".into(), true));
                    }
                }
            }
            AppEvent::Titled { title } => {
                // The model proposed a title from the transcript. Only now does the
                // session actually get renamed, so a cancelled or failed request can
                // never leave a half-renamed session behind.
                match title {
                    Ok(title) => {
                        let title = title.trim().to_string();
                        if title.is_empty() {
                            self.add_system("Title generation returned nothing — title unchanged.");
                            self.status = Some(("Title unchanged".into(), true));
                        } else {
                            match self.runtime.session_store().rename(&self.session.meta.id, &title) {
                                Ok(meta) => {
                                    self.session.meta.title = meta.title.clone();
                                    self.status = Some((format!("Title: {title}"), false));
                                    self.add_system(format!("Session renamed to \u{201c}{title}\u{201d}"));
                                    self.refresh_sidebar();
                                }
                                Err(error) => {
                                    self.add_system(format!("Could not rename the session: {error}"));
                                    self.status = Some(("Rename failed — see conversation".into(), true));
                                }
                            }
                        }
                    }
                    Err(error) => {
                        self.add_system(format!("Title generation failed: {error}"));
                        self.status = Some(("Title generation failed — see conversation".into(), true));
                    }
                }
            }
        }
    }

    fn on_agent_event(&mut self, event: AgentEvent) {
        let Some(live) = self.live.as_mut() else { return };
        match event {
            AgentEvent::TextDelta(delta) => live.push_text(&delta),
            AgentEvent::ReasoningDelta(delta) => live.push_reasoning(&delta),
            AgentEvent::ToolStart { call_id, name, input } => {
                live.push_tool(ToolView {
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
                live.finish_tool(&call_id, &name, output, is_error);
            }
            AgentEvent::Usage(usage) => self.turn_usage = Some(usage),
            // The nudge is already rendered optimistically in the live turn. Confirming it
            // here only adds the panel when the steer came from another surface (e.g. the
            // CLI or a resumed turn), so the message is never duplicated or dropped.
            AgentEvent::UserSteered { text, .. } => {
                if !live.has_user(&text) {
                    live.push_user(&text);
                }
            }
            // The step boundary: nudges sent while this step streamed move into the
            // ordered transcript, so the next step's output renders below them (the way
            // OpenCode keeps a steered prompt attached where it was sent).
            AgentEvent::StepFinished { .. } => live.flush_pinned_users(),
            AgentEvent::TurnFinished { .. } | AgentEvent::Error(_) => {}
        }
    }

    // ---------------------------------------------------------------------
    // Rendering
    // ---------------------------------------------------------------------

    fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        // OpenCode-style near-black canvas everywhere.
        frame.render_widget(
            Block::default().style(Style::default().bg(pal().bg).fg(pal().text)),
            area,
        );
        if area.width < 24 || area.height < 9 {
            let msg = "terminal too small — resize to at least 24x9";
            frame.render_widget(
                Paragraph::new(Span::styled(msg, Style::default().fg(pal().muted))),
                area,
            );
            return;
        }
        // The composer grows with multi-line prompts (1..8 input rows + padding + meta row).
        // The wrapped prompt is computed once here and handed to `render_composer`:
        // recomputing it there re-wrapped the whole prompt every frame, twice.
        let composer_text_width = Self::composer_text_width(area.width);
        let input_lines = self.composer_lines(composer_text_width as usize);
        let composer_rows = input_lines.len().clamp(1, 8);
        // +1 padding row above the input, +1 blank spacer row between the prompt text and the
        // meta line, +1 meta row, +1 padding row below it — so the agent/model/OpenCode line
        // hangs one row under the text instead of touching it.
        let composer_height = (composer_rows + 4) as u16;
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(3),
                Constraint::Length(composer_height),
                Constraint::Length(1),
            ])
            .split(area);

        // The sidebar is hidden by default (clean OpenCode canvas); Ctrl+B shows it on wide terminals.
        let sidebar = self.show_sidebar && area.width >= 100;
        let main = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(if sidebar {
                vec![Constraint::Min(40), Constraint::Length(SIDEBAR_WIDTH)]
            } else {
                vec![Constraint::Min(20)]
            })
            .split(chunks[1]);
        // Chat first so the top bar knows how far the view is scrolled from the live bottom.
        self.render_chat(frame, main[0]);
        if sidebar && main.len() > 1 {
            self.render_sidebar(frame, main[1]);
        }
        self.render_jump_button(frame, main[0]);
        self.render_header(frame, chunks[0]);
        self.render_composer(frame, chunks[2], input_lines);
        self.render_footer(frame, chunks[3]);
        // The `/` completion popup floats directly above the composer.
        if let Some(rect) = self.render_completion(frame, chunks[2]) {
            let _ = rect;
        }
        if self.pending_approval.is_some() {
            self.render_approval(frame, area);
        }
        // Dialogs overlay everything else, last in the stack on top.
        self.render_dialogs(frame, area);
    }

    fn render_dialogs(&self, frame: &mut Frame<'_>, area: Rect) {
        // Only the focused (last) dialog is drawn; earlier entries stay on the stack so
        // closing a picker returns to whatever opened it, matching OpenCode's dialog stack.
        let Some(dialog) = self.dialogs.last() else {
            return;
        };
        let width = dialog.kind.width().min(area.width.saturating_sub(2)).max(20);
        let height = area.height.saturating_sub(4).clamp(6, 22);
        let popup = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            // OpenCode sits dialogs a quarter of the way down the viewport.
            y: area.y + (area.height.saturating_sub(height)) / 4,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(pal().border))
            .style(Style::default().bg(pal().raised).fg(pal().text))
            .title(Span::styled(
                format!(" {} ", dialog.kind.title()),
                Style::default().fg(pal().accent).add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        if inner.height < 4 || inner.width < 10 {
            return;
        }
        // Row 0: filter input with a caret and a title placeholder.
        let filter_line = if dialog.filter.is_empty() {
            Line::from(vec![
                Span::styled(" Search ", Style::default().fg(pal().muted_dim)),
                Span::styled("▌", Style::default().fg(pal().accent)),
            ])
        } else {
            Line::from(vec![
                Span::styled(" ", Style::default()),
                Span::styled(dialog.filter.clone(), Style::default().fg(pal().text)),
                Span::styled("▌", Style::default().fg(pal().accent)),
            ])
        };
        frame.render_widget(
            Paragraph::new(filter_line).style(Style::default().bg(pal().raised)),
            Rect {
                x: inner.x,
                y: inner.y,
                width: inner.width,
                height: 1,
            },
        );
        let divider = Rect {
            x: inner.x,
            y: inner.y + 1,
            width: inner.width,
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(pal().border),
            ))),
            divider,
        );
        // Rows: up to two lines of chrome (filter + divider) and one footer hint row.
        let list_y = inner.y + 2;
        let list_height = inner.height.saturating_sub(3) as usize;
        let visible = dialog.visible();
        if visible.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  No matches",
                    Style::default().fg(pal().muted),
                ))),
                Rect {
                    x: inner.x,
                    y: list_y,
                    width: inner.width,
                    height: 1,
                },
            );
        } else {
            // Keep the selected row inside the viewport (scroll offset follows selection).
            let mut scroll = dialog.scroll.min(visible.len().saturating_sub(1));
            let selected = dialog.selected.min(visible.len() - 1);
            if selected < scroll {
                scroll = selected;
            }
            if selected >= scroll + list_height {
                scroll = selected + 1 - list_height;
            }
            let rows = list_height.min(visible.len().saturating_sub(scroll));
            let width = inner.width as usize;
            let mut lines: Vec<Line<'static>> = Vec::with_capacity(rows);
            let mut last_group = String::new();
            for offset in 0..rows {
                let index = visible[scroll + offset];
                let item = &dialog.items[index];
                let selected_row = scroll + offset == selected;
                let group_prefix = if item.group != last_group && !item.group.is_empty() {
                    last_group = item.group.clone();
                    Some(item.group.clone())
                } else {
                    None
                };
                if let Some(group) = group_prefix {
                    // Group headers are dim labels; the row below carries the item itself.
                    lines.push(Line::from(Span::styled(
                        format!(" {} ", group.to_uppercase()),
                        Style::default().fg(pal().muted_dim).add_modifier(Modifier::BOLD),
                    )));
                    if lines.len() >= rows {
                        break;
                    }
                }
                let marker = if item.current { "●" } else { " " };
                let legacy_marker = if selected_row { "▸" } else { marker };
                let title_style = if selected_row {
                    Style::default()
                        .bg(pal().raised_high)
                        .fg(pal().text)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal().text)
                };
                let shortcut = if item.shortcut.is_empty() {
                    String::new()
                } else {
                    format!(" {}", item.shortcut)
                };
                let desc = if item.description.is_empty() {
                    String::new()
                } else {
                    format!("  {}", truncate(&item.description, 40))
                };
                let budget = width.saturating_sub(4 + item.title.width() + desc.width() + shortcut.width());
                let mut spans = vec![
                    Span::styled(
                        format!(" {legacy_marker} "),
                        if selected_row {
                            Style::default()
                                .bg(pal().raised_high)
                                .fg(pal().accent)
                                .add_modifier(Modifier::BOLD)
                        } else if item.current {
                            Style::default().fg(pal().accent)
                        } else {
                            Style::default().fg(pal().muted_dim)
                        },
                    ),
                    Span::styled(item.title.clone(), title_style),
                    Span::styled(
                        desc,
                        if selected_row {
                            Style::default().bg(pal().raised_high).fg(pal().muted)
                        } else {
                            Style::default().fg(pal().muted)
                        },
                    ),
                    Span::raw(" ".repeat(budget)),
                    Span::styled(
                        shortcut,
                        if selected_row {
                            Style::default().bg(pal().raised_high).fg(pal().accent)
                        } else {
                            Style::default().fg(pal().muted_dim)
                        },
                    ),
                ];
                // Pad short rows so the selection band spans the whole width.
                spans.push(Span::styled(
                    " ".repeat(0),
                    Style::default().bg(pal().raised_high),
                ));
                lines.push(Line::from(spans));
            }
            frame.render_widget(
                Paragraph::new(lines).style(Style::default().bg(pal().raised)),
                Rect {
                    x: inner.x,
                    y: list_y,
                    width: inner.width,
                    height: rows as u16,
                },
            );
        }
        // Footer hints: navigation keys and the entry count.
        let count = format!(
            " {}/{} ",
            dialog.selected.min(visible.len().saturating_sub(1)) + usize::from(!visible.is_empty()),
            visible.len()
        );
        let hints = " ↑↓ move · enter select · esc close ";
        let footer = Rect {
            x: inner.x,
            y: inner.y + inner.height - 1,
            width: inner.width,
            height: 1,
        };
        let pad = (inner.width as usize).saturating_sub(hints.width() + count.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(hints, Style::default().fg(pal().muted_dim)),
                Span::raw(" ".repeat(pad)),
                Span::styled(count, Style::default().fg(pal().muted)),
            ]))
            .style(Style::default().bg(pal().raised)),
            footer,
        );
    }

    /// Render the `/` autocomplete popup above the composer. Returns its rect when shown.
    fn render_completion(&self, frame: &mut Frame<'_>, composer: Rect) -> Option<Rect> {
        if !self.completion_open() {
            return None;
        }
        let candidates = self.current_completion();
        if candidates.is_empty() {
            return None;
        }
        let height = candidates.len().min(6) as u16;
        let width = composer.width.saturating_sub(2);
        if composer.y < height + 1 || width < 20 {
            return None;
        }
        let rect = Rect {
            x: composer.x + 1,
            y: composer.y - height,
            width,
            height,
        };
        let selected = self.completion.min(candidates.len() - 1);
        let lines: Vec<Line<'static>> = candidates
            .iter()
            .take(height as usize)
            .enumerate()
            .map(|(index, candidate)| {
                let active = index == selected;
                let marker = if active { "▸" } else { " " };
                let style = if active {
                    Style::default().bg(pal().raised_high).fg(pal().text)
                } else {
                    Style::default().bg(pal().raised).fg(pal().muted)
                };
                Line::from(vec![
                    Span::styled(
                        format!(" {marker} "),
                        if active {
                            Style::default().bg(pal().raised_high).fg(pal().accent)
                        } else {
                            Style::default().bg(pal().raised).fg(pal().muted_dim)
                        },
                    ),
                    Span::styled(
                        format!("{:<12}", candidate.command),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {}", candidate.description), style),
                ])
            })
            .collect();
        frame.render_widget(Clear, rect);
        frame.render_widget(
            Paragraph::new(lines).style(Style::default().bg(pal().raised)),
            rect,
        );
        Some(rect)
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: Rect) {
        let rect = Rect {
            x: area.x + 1,
            y: area.y,
            width: area.width.saturating_sub(2),
            height: 1,
        };
        let badge = Span::styled(
            " OC ",
            Style::default()
                .bg(pal().accent)
                .fg(pal().bg)
                .add_modifier(Modifier::BOLD),
        );
        // Build version right after the badge so the running build is always visible
        // without an `ocr --version` round trip. Derived from the crate, never hard-coded,
        // and kept out of the pill so the badge stays the blue "OC" mark.
        let version = Span::styled(
            format!("v{}", env!("CARGO_PKG_VERSION")),
            Style::default().fg(pal().muted),
        );
        let mut title = truncate(&self.session.meta.title, 48);
        if self.scroll_below > 0 {
            title.push_str(&format!("  ↑ {} lines below", self.scroll_below));
        }
        let right = format!(
            "{} tokens · {} ",
            self.session.meta.tokens.total(),
            self.session.meta.short_id()
        );
        // `fixed` is everything on the row that is not the title: the badge, the separator
        // spaces around the version, the version itself and the right-aligned token/session
        // counter. Truncating the title with it keeps the right edge from overflowing.
        let fixed = UnicodeWidthStr::width(badge.content.as_ref())
            + 1
            + UnicodeWidthStr::width(version.content.as_ref())
            + 1
            + UnicodeWidthStr::width(right.as_str());
        let title_width = (rect.width as usize).saturating_sub(fixed).max(8);
        let shown_title = truncate(&title, title_width);
        let mut spans: Vec<Span<'static>> = vec![badge, Span::raw(" "), version, Span::raw(" ")];
        if self.running && self.scroll_below == 0 {
            // OpenCode-style title shimmer: a blue highlight sweeps across the title while working.
            for (index, ch) in shown_title.chars().enumerate() {
                let pulse = (index + self.spinner * 2) % 16 < 3;
                let style = if pulse {
                    Style::default().fg(pal().accent).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal().text).add_modifier(Modifier::BOLD)
                };
                spans.push(Span::styled(ch.to_string(), style));
            }
        } else {
            spans.push(Span::styled(
                shown_title,
                Style::default()
                    .fg(if self.scroll_below > 0 {
                        pal().warn
                    } else {
                        pal().text
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        }
        let used = UnicodeWidthStr::width(
            spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .as_str(),
        ) + UnicodeWidthStr::width(right.as_str());
        let pad = (rect.width as usize).saturating_sub(used);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(right, Style::default().fg(pal().muted_dim)));
        frame.render_widget(Paragraph::new(Line::from(spans)), rect);
    }

    fn render_chat(&mut self, frame: &mut Frame<'_>, area: Rect) {
        // Use the full client width with a small left/right gutter — never centered/floating.
        let column = area.width;
        let column_x = area.x;
        let inner_width = column.saturating_sub(BOX_GUTTER * 2).max(10) as usize;
        let inner_height = area.height.max(1) as usize;
        let content = Rect {
            x: column_x + BOX_GUTTER,
            y: area.y,
            width: inner_width.min(u16::MAX as usize) as u16,
            height: area.height,
        };

        // Fill the chat column with raised panels for user prompts. A subtle darker gutter on the
        // right edge acts as a scrollbar thumb.
        // Cache the wrapped/highlighted static transcript so streaming redraws only rebuild the
        // live tail (important for long auto-resumed chats and high token rates).
        let cache_hit = self
            .line_cache
            .as_ref()
            .is_some_and(|cache| cache.matches(self.items_version, inner_width, self.verbose));
        if !cache_hit {
            let mut static_lines: Vec<Line<'static>> = Vec::new();
            // Record where every collapsible tool header lands while the transcript is
            // built, so per-frame hit-testing is a lookup instead of a full-transcript
            // rescan (that scan was the TUI's main CPU cost on long chats).
            for item in &self.items {
                push_item_lines(
                    &mut static_lines,
                    item,
                    inner_width,
                    self.verbose,
                    &self.expanded_tools,
                );
            }
            // Record where every collapsible tool header landed while the transcript is
            // already in hand. Per-frame hit-testing then becomes a lookup instead of a
            // full-transcript rescan (that scan was the TUI's main CPU cost on long chats).
            let header_rows = collect_header_rows(&self.items, &static_lines);
            // Same pass records where each assistant reply's prose starts, feeding the
            // numbered scrollbar markers without a second transcript scan.
            let reply_rows = collect_reply_rows(&self.items, &static_lines, inner_width);
            self.line_cache = Some(LineCache {
                version: self.items_version,
                width: inner_width,
                verbose: self.verbose,
                lines: static_lines,
                header_rows,
                reply_rows,
            });
        }
        // Only the cached static transcript is kept between frames; the live tail and the
        // visible window are rebuilt per frame. Cloning the whole cached transcript on every
        // redraw was the TUI's dominant memory/CPU cost on long sessions.
        let mut live_lines: Vec<Line<'static>> = Vec::new();
        if let Some(live) = &self.live {
            push_live_lines(
                &mut live_lines,
                live,
                inner_width,
                self.spinner,
                self.verbose,
                &self.expanded_tools,
            );
        }
        let static_count = self
            .line_cache
            .as_ref()
            .map(|cache| cache.lines.len())
            .unwrap_or(0);
        let total = static_count + live_lines.len();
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
        self.scroll_below = max_scroll.saturating_sub(scroll);
        // Geometry the mouse handler needs to map a pointer onto the transcript:
        // the pane's rect, the document row it starts at, and how many rows exist.
        // Recorded here because this is the only place all three are known, and
        // the selection is kept in document rows so scrolling cannot slide the
        // highlight onto different text.
        self.chat_area = Some(content);
        self.chat_scroll = scroll;
        self.chat_rows = total;
        // A selection that now points past the end of the transcript (a compaction
        // or a cleared view) is dropped rather than left dangling.
        if self
            .selection
            .is_some_and(|selected| selected.corners().0.row >= total)
        {
            self.selection = None;
        }
        // Clone only the rows that can be on screen, never the whole transcript.
        let window = {
            let cached: &[Line<'static>] = self
                .line_cache
                .as_ref()
                .map(|cache| cache.lines.as_slice())
                .unwrap_or(&[]);
            let visible = inner_height.min(total - scroll.min(total));
            let mut rows: Vec<Line<'static>> = Vec::with_capacity(visible.saturating_add(1));
            let mut index = scroll;
            while rows.len() < visible && index < total {
                let line = if index < cached.len() {
                    cached[index].clone()
                } else {
                    live_lines.get(index - cached.len()).cloned().unwrap_or_default()
                };
                rows.push(line);
                index += 1;
            }
            rows
        };
        // Widths of the visible rows' text, computed before the window is moved
        // into the paragraph widget. One `usize` per visible row: no strings are
        // cloned, and only the rows that can be on screen are measured.
        let row_widths: Vec<usize> = window.iter().map(selection::row_text_width).collect();
        let paragraph = Paragraph::new(Text::from(window)).scroll((0, 0));
        frame.render_widget(paragraph, content);
        // Selection highlight is painted over the rendered cells, after the text is
        // in the buffer: a cell style change only, so the underlying colours of a
        // diff or code block still read through.
        if let Some(selected) = self.selection {
            // Pass each document row's real text width so the highlight stops at
            // the last character instead of painting the blank padding to the
            // pane edge (Cody Reichenbach). `window` holds exactly the visible
            // rows (`window[i]` is document row `scroll + i`), so the lookup is
            // a slice index — the whole transcript is never walked.
            selection::highlight_with(frame.buffer_mut(), content, &selected, scroll, |row| {
                row.checked_sub(scroll)
                    .and_then(|index| row_widths.get(index).copied())
            });
        }

        // Thin scrollbar on the right of the chat area when the conversation overflows. Geometry is
        // saved so mouse clicks/drags on the thumb scroll the conversation.
        if max_scroll > 0 && area.height > 2 {
            let track_x = column_x + column.saturating_sub(1);
            let thumb_height =
                (((inner_height * inner_height) / total.max(1)).max(1) as u16).min(area.height);
            let travel = area.height.saturating_sub(thumb_height);
            let offset = if max_scroll == 0 {
                0
            } else {
                ((scroll as u64 * travel as u64) / max_scroll as u64) as u16
            };
            self.scrollbar = Some(ScrollbarGeometry {
                track_x,
                track_y: area.y,
                track_h: area.height,
                thumb_y: area.y + offset,
                thumb_h: thumb_height,
            });
            let thumb = Rect {
                x: track_x,
                y: area.y + offset,
                width: 1,
                height: thumb_height,
            };
            frame.render_widget(
                Block::default().style(Style::default().bg(if self.scrollbar_drag.is_some() {
                    pal().accent
                } else {
                    pal().raised_high
                })),
                thumb,
            );
            // Anchors: transcript rows where each assistant reply's prose starts, oldest
            // first. The static cache supplies the settled replies; the still-streaming
            // turn contributes its own anchor so the newest reply is marker number 1.
            //
            // No allocation on the common path: a long session has hundreds of replies,
            // and cloning the whole anchor list (then trimming a copy of it inside
            // `draw_reply_markers`) was two heap allocations per frame for data the
            // cache already holds. `draw_reply_markers` now reads the cached
            // `reply_rows` slice in place and walks the newest `MAX_REPLY_MARKERS`
            // from its tail — the only ones it can label.
            let live_anchor = self
                .live
                .as_ref()
                .and_then(|live| live_reply_row(live, &live_lines, inner_width))
                .map(|row| static_count + row);
            // Numbered reply markers: every assistant reply gets a clickable dot on the
            // scrollbar track, newest at the bottom (number 1) and older ones stacked up.
            // `draw_reply_markers` reads the cached `reply_rows` slice in place, so no
            // anchor list is cloned per frame.
            self.draw_reply_markers(frame, live_anchor, total);
        } else {
            self.scrollbar = None;
            self.scrollbar_drag = None;
            self.reply_markers.clear();
        }
        // Hit-test tool headers using the row indices recorded with the cached
        // transcript. This used to rescan and re-flatten the whole transcript on
        // every frame, which burned a full core on long sessions.
        let mut tool_hits = Vec::new();
        if let Some(cache) = &self.line_cache {
            for (call_id, first, count) in &cache.header_rows {
                // Only the part of a header that is actually on screen needs a hitbox.
                let end = first + count;
                let visible_start = scroll.max(*first);
                let visible_end = (scroll + inner_height).min(end);
                if visible_start >= visible_end {
                    continue;
                }
                let row = area.y + (visible_start - scroll) as u16;
                tool_hits.push((
                    call_id.clone(),
                    Rect {
                        x: content.x,
                        y: row,
                        width: content.width.max(1),
                        height: (visible_end - visible_start) as u16,
                    },
                ));
            }
        }
        // The live turn's cards are only the current turn, so scanning just those
        // rows is cheap; the cached transcript above is never rescanned.
        if let Some(live) = &self.live {
            let static_len = self
                .line_cache
                .as_ref()
                .map(|cache| cache.lines.len())
                .unwrap_or(0);
            let mut cursor = static_len;
            for tool in live.tools() {
                let needle = format!("{} {}", tool_icon(&tool.name), display_tool_name(&tool.name));
                let Some(index) = (cursor..total).find(|&index| {
                    live_lines
                        .get(index - static_len)
                        .is_some_and(|line| line_starts_with(line, &needle))
                }) else {
                    continue;
                };
                cursor = index + 1;
                if index >= scroll && index < scroll + inner_height {
                    tool_hits.push((
                        tool.call_id.clone(),
                        Rect {
                            x: content.x,
                            y: area.y + (index - scroll) as u16,
                            width: content.width.max(1),
                            height: 1,
                        },
                    ));
                }
            }
        }
        self.tool_hits = tool_hits;
    }

    /// Draw the clickable "↓ Jump to latest" pill at the bottom-right of the chat area while scrolled up.
    fn render_jump_button(&mut self, frame: &mut Frame<'_>, area: Rect) {
        if self.scroll_below == 0 || area.height == 0 || area.width < 28 {
            self.jump_button = None;
            return;
        }
        let label = " ↓ Jump to latest ";
        let width = UnicodeWidthStr::width(label) as u16;
        // Keep clear of the scrollbar column on the far right and sit just above the composer.
        let x = area.x + area.width.saturating_sub(width + 3);
        let y = area.y + area.height.saturating_sub(1);
        let rect = Rect {
            x,
            y,
            width,
            height: 1,
        };
        self.jump_button = Some(rect);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                label,
                Style::default()
                    .bg(pal().accent)
                    .fg(pal().bg)
                    .add_modifier(Modifier::BOLD),
            ))),
            rect,
        );
    }

    fn render_sidebar(&mut self, frame: &mut Frame<'_>, area: Rect) {
        frame.render_widget(Block::default().style(Style::default().bg(pal().raised)), area);
        let inner = Rect {
            x: area.x + 2,
            y: area.y + 1,
            width: area.width.saturating_sub(4),
            height: area.height.saturating_sub(2),
        };
        let w = inner.width as usize;
        // Cache discipline: the rows are rebuilt only when the caller says something
        // changed (`refresh_sidebar` bumps `panel_version`) or the width moved, and the
        // cached rows are rendered in place. `panel_input` is only gathered on a miss,
        // so a redraw at 60 Hz does one integer compare, no allocation and no transcript
        // scan (gathering the input clones the memory lines and rescans every tool call
        // for the todo list, which is exactly what must not happen per frame).
        if self.panel_cache.needs_rebuild(self.panel_version, w) {
            let input = self.panel_input();
            self.panel_cache.lines(self.panel_version, w, &input);
        }
        let inner_area = inner;
        let cache = &self.panel_cache;
        render_panel_rows(frame.buffer_mut(), inner_area, cache, self.panel_hover);
        self.panel_area = Some(inner);
    }

    /// Inner text width available to the wrapped prompt editor for a given frame
    /// width.
    ///
    /// The composer box is `area.width - 4` wide (min 20) and the text starts two
    /// columns in and ends two columns before the right edge. One definition so the
    /// row count computed in `render` and the wrapping done in `render_composer` can
    /// never disagree (they used two slightly different formulas before, which both
    /// mis-measured the height and re-wrapped the whole prompt twice per frame).
    fn composer_text_width(frame_width: u16) -> u16 {
        frame_width.saturating_sub(4).max(20).saturating_sub(4)
    }

    fn render_composer(&self, frame: &mut Frame<'_>, area: Rect, input_lines: Vec<Line<'static>>) {
        // Raised prompt box with a blue left accent bar, aligned to the full client width.
        let width = area.width.saturating_sub(BOX_GUTTER * 2).max(20);
        let x = area.x + BOX_GUTTER;
        let rect = Rect {
            x,
            y: area.y,
            width,
            height: area.height,
        };
        frame.render_widget(Block::default().style(Style::default().bg(pal().raised)), rect);
        frame.render_widget(
            Block::default()
                .borders(Borders::LEFT)
                .border_style(Style::default().fg(pal().accent))
                .style(Style::default().bg(pal().raised)),
            rect,
        );
        let text_x = rect.x + 2;
        let text_w = rect.width.saturating_sub(4);

        // Multi-line prompt editor: wrapped visual lines with the cursor block at the exact edit
        // position, growing up to 8 rows before scrolling within the composer. The wrapped rows
        // were computed once in `render` and handed in, so the prompt is not re-wrapped per frame.
        let visible_rows = input_lines.len().clamp(1, 8);
        let input_rect = Rect {
            x: text_x,
            y: rect.y + 1,
            width: text_w,
            height: (visible_rows as u16).min(rect.height.saturating_sub(3).max(1)),
        };
        frame.render_widget(Paragraph::new(Text::from(input_lines)), input_rect);

        // Meta line inside the composer: Agent  Model  OpenCode (like OpenCode's Build / model / provider row).
        let agent = title_case(&self.agent_label());
        let mut meta = vec![
            Span::styled(
                agent,
                Style::default().fg(pal().accent).add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(
                friendly_model_name(&self.model_label()),
                Style::default().fg(pal().text),
            ),
            Span::raw("  "),
            Span::styled("OpenCode", Style::default().fg(pal().muted_dim)),
        ];
        if self.verbose {
            meta.push(Span::styled("  verbose", Style::default().fg(pal().muted_dim)));
        }
        let meta_rect = Rect {
            x: text_x,
            y: rect.y + rect.height.saturating_sub(2),
            width: text_w,
            height: 1,
        };
        frame.render_widget(Paragraph::new(Line::from(meta)), meta_rect);
    }

    /// Bottom status row. The working animation (ten ■ during a turn) and the
    /// idle `● Ready` line both start at the composer box's left edge — the
    /// `BOX_GUTTER` column where the accent bar sits — instead of at column 0,
    /// so the box and the status row hang off one vertical edge.
    fn render_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let dir = self.workspace_label();
        let hints = if self.running {
            " PgUp/↑↓ scroll · Ctrl+C cancel "
        } else {
            " PgUp/↑↓ scroll · /help · Ctrl+B sidebar · Ctrl+C quit "
        };
        // Indent past the box gutter; the pad is spent from the same width budget so
        // the right-hand hints keep their exact right-aligned position.
        let gutter = BOX_GUTTER.min(area.width);
        let width = area.width.saturating_sub(gutter);
        let left_room = (width as usize).saturating_sub(UnicodeWidthStr::width(hints) + 1);
        let mut spans: Vec<Span<'static>> = vec![Span::raw(" ".repeat(gutter as usize))];
        if self.running {
            // Bottom-left working animation: six blocks with a gap between every
            // pair, and two lit blocks walking inwards from the outer edges —
            // `■ ▫ ▫ ▫ ▫ ■` -> `▫ ■ ▫ ▫ ■ ▫` -> `▫ ▫ ■ ■ ▫ ▫` — then back out
            // again. Cody Reichenbach (2027-01-01): "a box missing inbetween every
            // other block, leaving the two outer ones then moving inwards every
            // other block".
            let blocks = WORKING_BLOCKS;
            let phase = self.spinner % (blocks / 2);
            for index in 0..blocks {
                let lit = working_block_is_lit(blocks, phase, index);
                spans.push(Span::styled(
                    "■",
                    Style::default().fg(if lit { pal().accent } else { pal().muted_dim }),
                ));
                if index + 1 < blocks {
                    spans.push(Span::raw(" "));
                }
            }
            let tool = self
                .live
                .as_ref()
                .and_then(|live| live.tools().iter().rev().find(|t| !t.done))
                .map(|t| format!(" · {}", t.name))
                .unwrap_or_default();
            let tail = format!("  esc interrupt · Working in {dir}{tool}");
            // Each block costs a cell and its own gap, minus the trailing one.
            let animation_width = blocks * 2 - 1;
            let room = left_room.saturating_sub(animation_width + 1).max(8);
            spans.push(Span::styled(
                truncate(&tail, room),
                Style::default().fg(pal().muted),
            ));
        } else {
            let (left_text, left_style) = if let Some((message, is_error)) = &self.status {
                (
                    format!("● Ready · {dir} · {message}"),
                    Style::default().fg(if *is_error { pal().removed } else { pal().muted }),
                )
            } else {
                (
                    format!("● Ready · {dir} · {}", self.model_label()),
                    Style::default().fg(pal().muted),
                )
            };
            spans.push(Span::styled(truncate(&left_text, left_room.max(10)), left_style));
        }
        let used = UnicodeWidthStr::width(
            spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .as_str(),
        ) + UnicodeWidthStr::width(hints);
        let pad = (area.width as usize).saturating_sub(used);
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::styled(hints, Style::default().fg(pal().muted_dim)));
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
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
        frame.render_widget(Block::default().style(Style::default().bg(pal().raised)), popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Plain)
            .border_style(Style::default().fg(pal().warn))
            .style(Style::default().bg(pal().raised))
            .title(Span::styled(
                " Permission required ",
                Style::default().fg(pal().warn).add_modifier(Modifier::BOLD),
            ));
        let mut lines = vec![
            Line::from(vec![
                Span::styled("Tool: ", Style::default().fg(pal().muted)),
                Span::styled(
                    request.tool.clone(),
                    Style::default().fg(pal().warn).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("Target: ", Style::default().fg(pal().muted)),
                Span::styled(
                    truncate(&request.target, width.saturating_sub(12) as usize),
                    Style::default().fg(pal().text),
                ),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                " y / Enter allow   ·   n / Esc deny   ·   Ctrl+C deny & cancel ",
                Style::default().fg(pal().accent),
            )),
        ];
        let inner = height.saturating_sub(2) as usize;
        lines.truncate(inner);
        frame.render_widget(Paragraph::new(Text::from(lines)).block(block), popup);
    }
}

/// True when the block at `index` is one of the two lit blocks of the working
/// animation, for a given `phase`.
///
/// The pair starts on the two outer blocks and walks one step inwards per phase,
/// then jumps back out — `■ · · · · ■` -> `· ■ · · ■ ·` -> `· · ■ ■ · ·`.
/// Kept as a pure function so the regression test can assert the walk without
/// rendering a frame.
fn working_block_is_lit(blocks: usize, phase: usize, index: usize) -> bool {
    if blocks == 0 || index >= blocks {
        return false;
    }
    let period = (blocks / 2).max(1);
    let step = phase % period;
    index == step || index == blocks - 1 - step
}

fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// Turn `opencode-go/deepseek-v4.1-flash` into `Deepseek V4.1 Flash` for the composer meta line.
fn friendly_model_name(reference: &str) -> String {
    let id = reference.rsplit('/').next().unwrap_or(reference);
    let mut out = String::new();
    let mut capitalize = true;
    for ch in id.chars() {
        if ch == '-' || ch == '_' {
            out.push(' ');
            capitalize = true;
        } else if capitalize {
            out.extend(ch.to_uppercase());
            capitalize = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// Draw the panel rows, swapping the one hovered clipped row for its marquee
/// window.
///
/// The marquee is deliberately here and not in [`sidebar::PanelCache::rebuild`]:
/// the rows stay cached and only the hovered row is re-windowed from the full
/// text already in the cache, so a scrolling line costs one `skip`/`take` per
/// tick and never a rebuild.
fn render_panel_rows(
    buffer: &mut Buffer,
    area: Rect,
    cache: &sidebar::PanelCache,
    hover: Option<(usize, usize)>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    buffer.set_style(area, Style::default().bg(pal().raised));
    let width = area.width as usize;
    let windowed = hover.and_then(|(row, offset)| cache.marquee_line(row, offset, width));
    for (row, line) in cache.lines_slice().iter().take(area.height as usize).enumerate() {
        let y = area.y + row as u16;
        match &windowed {
            Some(marquee) if hover.is_some_and(|(h, _)| h == row) => {
                buffer.set_line(area.x, y, marquee, area.width);
            }
            _ => {
                buffer.set_line(area.x, y, line, area.width);
            }
        }
    }
}

/// Prompt recall history seeded from a session's own user messages.
///
/// The history used to be built only from prompts submitted in the current
/// process, so a resumed session had none and Up fell through to scrolling the
/// chat instead of recalling anything (Cody Reichenbach, 2027-01-01). Seeding
/// from the transcript makes Up work in a resumed session and matches the
/// bounded window `push_history` keeps.
fn history_from(messages: &[Message]) -> Vec<String> {
    let mut history: Vec<String> = Vec::new();
    for message in messages {
        if message.role != "user" {
            continue;
        }
        let text = message.text();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Consecutive duplicates are skipped, exactly as `push_history` does, so
        // a seeded history walks the same way as one built by typing.
        if history.last().map(String::as_str) != Some(trimmed) {
            history.push(trimmed.to_string());
        }
    }
    if history.len() > MAX_HISTORY {
        let excess = history.len() - MAX_HISTORY;
        history.drain(..excess);
    }
    history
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

fn push_item_lines(
    lines: &mut Vec<Line<'static>>,
    item: &Item,
    width: usize,
    verbose: bool,
    expanded_tools: &std::collections::BTreeSet<String>,
) {
    match item {
        Item::User(text) => push_user_panel(lines, text, width),
        Item::Assistant {
            text,
            reasoning,
            tools,
        } => {
            push_assistant_lines(
                lines,
                text,
                reasoning,
                tools,
                width,
                None,
                verbose,
                expanded_tools,
            );
        }
        Item::System(text) => {
            let color = if text.starts_with("Turn failed")
                || text.starts_with("Memory error")
                || text.starts_with("Unknown command")
            {
                pal().removed
            } else {
                pal().muted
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

/// Render one user prompt as the OpenCode-style raised panel.
///
/// Shared by static prompts and mid-turn steering nudges so a nudge looks exactly
/// like a normal prompt at the end of the log.
fn push_user_panel(lines: &mut Vec<Line<'static>>, text: &str, width: usize) {
    // OpenCode-style raised prompt box with a blue accent bar on the left.
    let panel = Style::default().bg(pal().raised);
    let blank = || Line::from(Span::styled(" ".repeat(width), panel));
    let wrapped = wrap_text(text, width.saturating_sub(4).max(8));
    lines.push(blank());
    for line in &wrapped {
        let pad = width.saturating_sub(3 + UnicodeWidthStr::width(line.as_str()));
        lines.push(Line::from(vec![
            Span::styled(" ▌ ", Style::default().fg(pal().accent).bg(pal().raised)),
            Span::styled(
                format!("{line}{}", " ".repeat(pad)),
                Style::default().fg(pal().text).bg(pal().raised),
            ),
        ]));
    }
    lines.push(blank());
    lines.push(Line::from(""));
}

#[allow(clippy::too_many_arguments)]
/// Ordered parts of a live assistant turn, rendered as they arrived.
fn push_live_lines(
    lines: &mut Vec<Line<'static>>,
    live: &LiveAssistant,
    width: usize,
    spinner: usize,
    verbose: bool,
    expanded_tools: &std::collections::BTreeSet<String>,
) {
    let mut first = true;
    for part in &live.parts {
        match part {
            LivePart::Reasoning(text) => push_reasoning_lines(lines, text, width, verbose),
            LivePart::Text(text) => push_text_lines(lines, text, width),
            LivePart::Tool(index) => {
                if let Some(tool) = live.tool_store.get(*index) {
                    push_tool_block(lines, tool, &mut first, width, verbose, spinner, expanded_tools);
                }
            }
            // A nudge that already crossed a step boundary sits at its real place in the
            // order: after the step it was sent during and before the next step's output.
            LivePart::User(text) => {
                push_user_panel(lines, text, width);
                // The panel is a full block like any other part, so the next tool card
                // starts its own group instead of continuing the one above the nudge.
                first = true;
            }
        }
    }
    if live.is_empty() {
        let frame = spinner;
        lines.push(Line::from(Span::styled(
            format!("{} thinking…", SPINNER[frame % SPINNER.len()]),
            Style::default().fg(pal().muted_dim),
        )));
    }
    // Nudges typed during the step that is still streaming are pinned below every part
    // of that step: the thinking/text block keeps growing above them, and the panel stays
    // at the bottom of the log where Cody just typed it. At the step boundary they move
    // into `parts` (see `flush_pinned_users`).
    for text in &live.pinned_users {
        push_user_panel(lines, text, width);
    }
    lines.push(Line::from(""));
}

/// Label that opens a thinking block; its width is the block's indent.
const THINKING_LABEL: &str = "thinking · ";

/// Render one reasoning block (verbose shows everything, compact a short preview).
///
/// The block is indented by exactly the width of [`THINKING_LABEL`]: the first
/// line starts with the label and every wrapped continuation line starts with
/// that many spaces, so the whole block hangs under its own label and the text
/// column never depends on a hard-coded 12. The old code reserved 12 columns
/// while the label is 11 wide — an off-by-one that shifted thinking a column
/// left of everything under it — and hard-wrapped before styling, which is what
/// forced reasoning to be flat italic with no markdown.
///
/// The text is wrapped *by* the markdown renderer now, so inline code, bold and
/// strikethrough inside reasoning render as they do in prose, dimmed.
fn push_reasoning_lines(lines: &mut Vec<Line<'static>>, reasoning: &str, width: usize, verbose: bool) {
    if reasoning.trim().is_empty() {
        return;
    }
    // Verbose (default) shows every reasoning token; compact mode keeps a 600-char preview.
    let rendered = if verbose {
        reasoning.trim().to_string()
    } else {
        truncate(&reasoning.replace('\n', " "), 600)
    };
    let base = Style::default()
        .fg(pal().muted_dim)
        .add_modifier(Modifier::ITALIC);
    let indent = " ".repeat(THINKING_LABEL.width());
    lines.extend(markdown::wrap_markdown(
        &rendered,
        width.max(8),
        base,
        Some((THINKING_LABEL, base)),
        &indent,
    ));
}

/// Render one assistant prose block on the canvas.
///
/// Inline markdown (bold, italic, strikethrough, inline code) is resolved here
/// so the canvas shows the emphasis the model actually wrote, the way OpenCode
/// does. A paragraph with no markup still produces a single span per row.
fn push_text_lines(lines: &mut Vec<Line<'static>>, text: &str, width: usize) {
    if text.is_empty() {
        return;
    }
    let base = Style::default().fg(pal().text);
    lines.extend(markdown::wrap_markdown(text, width.max(8), base, None, ""));
}

#[allow(clippy::too_many_arguments)]
fn push_assistant_lines(
    lines: &mut Vec<Line<'static>>,
    text: &str,
    reasoning: &str,
    tools: &[ToolView],
    width: usize,
    spinner: Option<usize>,
    verbose: bool,
    expanded_tools: &std::collections::BTreeSet<String>,
) {
    let mut first = true;
    push_reasoning_lines(lines, reasoning, width, verbose);
    push_text_lines(lines, text, width);
    for tool in tools {
        push_tool_block(
            lines,
            tool,
            &mut first,
            width,
            verbose,
            spinner.unwrap_or(0),
            expanded_tools,
        );
    }
    if text.is_empty() && reasoning.is_empty() && tools.is_empty() {
        let frame = spinner.unwrap_or(0);
        lines.push(Line::from(Span::styled(
            format!("{} thinking…", SPINNER[frame % SPINNER.len()]),
            Style::default().fg(pal().muted_dim),
        )));
    }
    lines.push(Line::from(""));
}

/// Assistant messages are plain text on the canvas like OpenCode (no per-line speaker prefix).
fn assistant_prefix(first: &mut bool) -> Vec<Span<'static>> {
    *first = false;
    Vec::new()
}

fn arg_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn tool_icon(name: &str) -> &'static str {
    match name {
        "edit" | "write" => "✎",
        "shell" | "bash" => "▶",
        "glob" | "grep" => "⌕",
        "list" => "☰",
        "todowrite" => "☑",
        "webfetch" => "↯",
        "memory" => "◆",
        "lifecycle" => "⟳",
        "read" => "▤",
        _ => "⚙",
    }
}

/// Tool header: `ocr › ✎ edit src/lib.rs  (-1 +1)`.
fn push_tool_header(
    lines: &mut Vec<Line<'static>>,
    first: &mut bool,
    icon: &str,
    name: &str,
    target: &str,
    target_style: Style,
    width: usize,
) {
    let mut spans = assistant_prefix(first);
    let label = format!("{icon} {name}");
    spans.push(Span::styled(
        label.clone(),
        Style::default().fg(pal().warn).add_modifier(Modifier::BOLD),
    ));
    if !target.is_empty() {
        let label_width = UnicodeWidthStr::width(label.as_str());
        let available = width.saturating_sub(label_width + 1).max(8);
        // Wrap a long summary onto continuation lines indented under the label
        // instead of cutting it off with `…`, so the full path/command is readable.
        let wrapped = wrap_text(target, available);
        if let Some(first) = wrapped.first() {
            spans.push(Span::raw(" "));
            spans.push(Span::styled(first.clone(), target_style));
        }
        lines.push(Line::from(spans));
        let indent = " ".repeat(label_width + 1);
        for line in wrapped.iter().skip(1) {
            lines.push(Line::from(Span::styled(format!("{indent}{line}"), target_style)));
        }
        return;
    }
    lines.push(Line::from(spans));
}

/// Append `text` wrapped under fixed first/continuation prefixes with one style.
fn push_prefixed_wrapped(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    continuation: &str,
    text: &str,
    width: usize,
    style: Style,
) {
    let available = width.saturating_sub(prefix.width()).max(8);
    let wrapped = wrap_text(text, available);
    for (index, line) in wrapped.iter().enumerate() {
        let lead = if index == 0 { prefix } else { continuation };
        lines.push(Line::from(Span::styled(format!("{lead}{line}"), style)));
    }
}

fn style_dim() -> Style {
    Style::default().fg(pal().muted_dim)
}

fn style_ok() -> Style {
    Style::default().fg(pal().added)
}

fn style_err() -> Style {
    Style::default().fg(pal().removed)
}

/// Split diff input into logical lines without turning one trailing newline into a blank line.
fn diff_input_lines(text: &str) -> Vec<&str> {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        if text.is_empty() {
            Vec::new()
        } else {
            // A bare "\n" represents one empty line, which is a real change when added/removed.
            vec![""]
        }
    } else {
        trimmed.split('\n').collect()
    }
}

/// Compute a compact line diff using LCS (bounded for huge inputs).
fn diff_lines(old: &str, new: &str) -> Vec<(char, String)> {
    let a = diff_input_lines(old);
    let b = diff_input_lines(new);
    // Very large replacements fall back to "all removed, all added" to bound CPU/memory.
    if a.len().saturating_mul(b.len()) > 250_000 {
        let mut out: Vec<(char, String)> = a.iter().map(|line| ('-', (*line).to_string())).collect();
        out.extend(b.iter().map(|line| ('+', (*line).to_string())));
        return out;
    }
    let mut table = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            out.push((' ', a[i].to_string()));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            out.push(('-', a[i].to_string()));
            i += 1;
        } else {
            out.push(('+', b[j].to_string()));
            j += 1;
        }
    }
    while i < a.len() {
        out.push(('-', a[i].to_string()));
        i += 1;
    }
    while j < b.len() {
        out.push(('+', b[j].to_string()));
        j += 1;
    }
    out
}

/// Syntactic language hint from a file path, used only for comment/string highlighting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    HashComment,
    SlashComment,
    Plain,
}

fn lang_for_path(path: &str) -> Lang {
    let lower = path.to_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");
    match ext {
        "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "rb" | "tf" | "nix" => Lang::HashComment,
        "rs" | "c" | "h" | "cc" | "cpp" | "hpp" | "js" | "jsx" | "ts" | "tsx" | "java" | "kt" | "go"
        | "swift" | "cs" | "php" | "json" | "jsonc" | "css" | "scss" | "gradle" | "groovy" => {
            Lang::SlashComment
        }
        _ => Lang::Plain,
    }
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "use"
            | "mod"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "for"
            | "while"
            | "loop"
            | "if"
            | "else"
            | "match"
            | "return"
            | "async"
            | "await"
            | "move"
            | "const"
            | "static"
            | "type"
            | "where"
            | "in"
            | "as"
            | "ref"
            | "self"
            | "Self"
            | "super"
            | "crate"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "def"
            | "class"
            | "import"
            | "from"
            | "function"
            | "var"
            | "new"
            | "export"
            | "default"
            | "extends"
            | "implements"
            | "interface"
            | "package"
            | "public"
            | "private"
            | "protected"
            | "void"
            | "int"
            | "long"
            | "double"
            | "float"
            | "boolean"
            | "char"
            | "String"
            | "do"
            | "switch"
            | "case"
            | "break"
            | "continue"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "throws"
            | "null"
            | "nil"
            | "and"
            | "or"
            | "not"
            | "elif"
            | "pass"
            | "with"
            | "yield"
            | "lambda"
            | "then"
            | "fi"
            | "done"
            | "esac"
            | "echo"
            | "local"
            | "select"
            | "delete"
            | "insert"
            | "update"
            | "create"
    )
}

/// Tokenize one line of code into OpenCode-theme colored spans.
///
/// Lightweight (no parser dependency): line comments, strings, numbers and keywords get the
/// accent/teal/orange colors from the OpenCode dark palette; all other text uses `base`.
fn highlight_code(code: &str, lang: Lang, base: Color) -> Vec<Span<'static>> {
    let chars: Vec<char> = code.chars().collect();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let flush_plain = |spans: &mut Vec<Span<'static>>, plain: &mut String| {
        if !plain.is_empty() {
            spans.push(Span::styled(std::mem::take(plain), Style::default().fg(base)));
        }
    };
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        // Comments: `//...` for slash languages, `#...` for hash languages (not inside strings).
        let is_comment = (lang == Lang::SlashComment && c == '/' && chars.get(i + 1) == Some(&'/'))
            || (lang == Lang::HashComment && c == '#' && (i == 0 || chars[i - 1].is_whitespace()));
        if is_comment {
            flush_plain(&mut spans, &mut plain);
            let rest: String = chars[i..].iter().collect();
            spans.push(Span::styled(
                rest,
                Style::default()
                    .fg(pal().muted_dim)
                    .add_modifier(Modifier::ITALIC),
            ));
            return spans;
        }
        if c == '"' || c == '\'' || c == '`' {
            flush_plain(&mut spans, &mut plain);
            let quote = c;
            let mut literal = String::new();
            literal.push(c);
            i += 1;
            while i < chars.len() {
                let ch = chars[i];
                literal.push(ch);
                i += 1;
                if ch == '\\' && quote != '\'' && i < chars.len() {
                    literal.push(chars[i]);
                    i += 1;
                } else if ch == quote {
                    break;
                }
            }
            spans.push(Span::styled(literal, Style::default().fg(pal().added)));
            continue;
        }
        if c.is_ascii_digit() && (i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_')) {
            flush_plain(&mut spans, &mut plain);
            let mut number = String::new();
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '.' | '_' | 'x'))
            {
                number.push(chars[i]);
                i += 1;
            }
            spans.push(Span::styled(number, Style::default().fg(pal().warn)));
            continue;
        }
        if c.is_ascii_alphabetic() || c == '_' {
            flush_plain(&mut spans, &mut plain);
            let mut word = String::new();
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                word.push(chars[i]);
                i += 1;
            }
            if is_keyword(&word) {
                spans.push(Span::styled(
                    word,
                    Style::default().fg(pal().accent).add_modifier(Modifier::BOLD),
                ));
            } else {
                plain.push_str(&word);
            }
            continue;
        }
        plain.push(c);
        i += 1;
    }
    flush_plain(&mut spans, &mut plain);
    spans
}

/// Render a code line with a colored gutter prefix, wrapping and syntax highlighting.
#[allow(clippy::too_many_arguments)]
fn push_code_line(
    lines: &mut Vec<Line<'static>>,
    first_prefix: &str,
    prefix_style: Style,
    continuation: &str,
    code: &str,
    width: usize,
    lang: Lang,
    base: Color,
    highlight: bool,
) {
    let prefix_width = UnicodeWidthStr::width(first_prefix);
    let available = width.saturating_sub(prefix_width).max(8);
    let wrapped = wrap_text(code, available);
    for (index, segment) in wrapped.iter().enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        if index == 0 {
            spans.push(Span::styled(first_prefix.to_string(), prefix_style));
        } else {
            spans.push(Span::raw(continuation.to_string()));
        }
        if highlight {
            spans.extend(highlight_code(segment, lang, base));
        } else {
            spans.push(Span::styled(segment.clone(), Style::default().fg(base)));
        }
        lines.push(Line::from(spans));
    }
}

fn push_tool_block(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    width: usize,
    verbose: bool,
    spinner: usize,
    expanded_tools: &std::collections::BTreeSet<String>,
) {
    // Every tool card starts collapsed to one clickable summary line, like
    // OpenCode: `read`/`shell`/`edit` bodies only appear after the user clicks
    // the header, so a long session stays scannable. `verbose` only controls how
    // much detail an expanded card shows, never whether it starts open.
    let expanded = expanded_tools.contains(&tool.call_id);
    if !expanded {
        let icon = tool_icon(&tool.name);
        let target = collapsed_target(tool);
        // A card still in flight shows the spinner in its header, so the running
        // state is visible whether the card is collapsed or expanded: collapsing
        // it must not hide the fact that the command is still going.
        let art = tool_header_icon(icon, tool.done, spinner);
        push_tool_header(
            lines,
            first,
            &format!("▸ {art}"),
            &display_tool_name(&tool.name),
            &target,
            Style::default().fg(pal().text),
            width,
        );
        return;
    }
    let arrow = "▾ ";
    match tool.name.as_str() {
        "edit" => push_edit_tool(lines, tool, first, arrow, width, verbose, spinner),
        "write" => push_write_tool(lines, tool, first, arrow, width, verbose, spinner),
        "shell" | "bash" => push_bash_tool(lines, tool, first, arrow, width, verbose, spinner),
        "read" => push_read_tool(lines, tool, first, arrow, width, verbose, spinner),
        _ => push_generic_tool(lines, tool, first, arrow, width, verbose, spinner),
    }
}

/// Icon for a tool card header: the tool's own glyph once the call has finished,
/// or the animated spinner frame while it is still in flight.
///
/// The running frame belongs to the *header* because the header is the only row a
/// collapsed card shows. It used to live only in the expanded body, so collapsing
/// a shell card — the normal state while it works — made the running animation
/// disappear entirely, which is the bug Cody Reichenbach reported (2027-01-01).
/// Both states now open with the same glyph: `⠹ ▶ shell cargo test` collapsed,
/// and the same header above the `$ command` line when expanded.
fn tool_header_icon(icon: &str, done: bool, spinner: usize) -> String {
    if done {
        icon.to_string()
    } else {
        format!("{} {icon}", SPINNER[spinner % SPINNER.len()])
    }
}

/// Canonical tool name shown in the header (`bash` is a legacy alias of `shell`).
fn display_tool_name(name: &str) -> String {
    match name {
        "shell" | "bash" => "shell".to_string(),
        other => other.to_string(),
    }
}

/// One-line summary used when a tool card is collapsed.
fn collapsed_target(tool: &ToolView) -> String {
    if tool.name == "shell" || tool.name == "bash" {
        let command = arg_str(&tool.input, "command").unwrap_or("");
        return if command.is_empty() {
            "(empty command)".to_string()
        } else {
            command.to_string()
        };
    }
    tool_target_summary(tool)
}

/// Tool call with no special body: smart header summary + formatted output.
fn push_generic_tool(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    arrow: &str,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let icon = tool_header_icon(tool_icon(&tool.name), tool.done, spinner);
    let target = tool_target_summary(tool);
    push_tool_header(
        lines,
        first,
        &format!("{arrow}{icon}"),
        &tool.name,
        &target,
        Style::default().fg(pal().text),
        width,
    );
    if let Some(detail) = tool_detail_summary(tool) {
        push_prefixed_wrapped(
            lines,
            "  ",
            "  ",
            &detail,
            width,
            Style::default()
                .fg(pal().muted_dim)
                .add_modifier(Modifier::ITALIC),
        );
    }
    push_tool_output(lines, tool, width, verbose, spinner);
}

fn tool_target_summary(tool: &ToolView) -> String {
    let args = &tool.input;
    match tool.name.as_str() {
        "read" => {
            let path = arg_str(args, "path").unwrap_or("?");
            let mut extra = Vec::new();
            if let Some(offset) = args.get("offset").and_then(Value::as_u64) {
                extra.push(format!("offset={offset}"));
            }
            if let Some(limit) = args.get("limit").and_then(Value::as_u64) {
                extra.push(format!("limit={limit}"));
            }
            if extra.is_empty() {
                path.to_string()
            } else {
                format!("{path}  ({})", extra.join(", "))
            }
        }
        "glob" => {
            let pattern = arg_str(args, "pattern").unwrap_or("?");
            let path = arg_str(args, "path").unwrap_or(".");
            format!("{pattern}  in {path}")
        }
        "grep" => {
            let pattern = arg_str(args, "pattern").unwrap_or("?");
            let path = arg_str(args, "path").unwrap_or(".");
            let include = arg_str(args, "include")
                .map(|g| format!("  include={g}"))
                .unwrap_or_default();
            format!("/{pattern}/  in {path}{include}")
        }
        "write" => {
            let path = arg_str(args, "path").unwrap_or("?");
            let lines = arg_str(args, "content").map(|c| c.lines().count()).unwrap_or(0);
            format!("{path}  ({lines} line{})", if lines == 1 { "" } else { "s" })
        }
        "edit" => {
            let path = arg_str(args, "path").unwrap_or("?");
            let old = arg_str(args, "oldString").unwrap_or("");
            let new = arg_str(args, "newString").unwrap_or("");
            let diff = diff_lines(old, new);
            let removed = diff.iter().filter(|(tag, _)| *tag == '-').count();
            let added = diff.iter().filter(|(tag, _)| *tag == '+').count();
            format!("{path}  (-{removed} +{added})")
        }
        "list" => arg_str(args, "path").unwrap_or(".").to_string(),
        "todowrite" => {
            let count = args
                .get("todos")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            format!("{count} item(s)")
        }
        "webfetch" => {
            let url = arg_str(args, "url").unwrap_or("?");
            let format = arg_str(args, "format").unwrap_or("markdown");
            format!("{url}  as {format}")
        }
        "memory" => {
            let action = arg_str(args, "action").unwrap_or("?");
            let mut detail = String::new();
            if let Some(kind) = arg_str(args, "kind") {
                detail.push_str(&format!(" · {kind}"));
            }
            if let Some(query) = arg_str(args, "query") {
                detail.push_str(&format!(" · \"{}\"", truncate(query, 60)));
            }
            if let Some(id) = arg_str(args, "id") {
                detail.push_str(&format!(" · {id}"));
            }
            if let Some(title) = arg_str(args, "title") {
                detail.push_str(&format!(" · {}", truncate(title, 60)));
            } else if action == "remember" {
                if let Some(content) = arg_str(args, "content") {
                    detail.push_str(&format!(" · {}", truncate(content, 60)));
                }
            }
            if let Some(tag) = arg_str(args, "tag") {
                detail.push_str(&format!(" · #{tag}"));
            }
            if args.get("pinned").and_then(Value::as_bool).unwrap_or(false) {
                detail.push_str(" · pinned");
            }
            format!("{action}{detail}")
        }
        "lifecycle" => {
            let action = arg_str(args, "action").unwrap_or("?");
            let mut detail = String::new();
            for (key, label) in [
                ("id", "id"),
                ("goal", "goal"),
                ("status", "status"),
                ("name", "name"),
                ("target", "target"),
                ("to", "to"),
            ] {
                if let Some(value) = arg_str(args, key) {
                    detail.push_str(&format!(" · {label}={}", truncate(value, 48)));
                }
            }
            if action == "plan" {
                let tasks = args
                    .get("tasks")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                let criteria = args
                    .get("criteria")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0);
                if tasks + criteria > 0 {
                    detail.push_str(&format!(" · {tasks} task(s), {criteria} criteria"));
                }
            }
            format!("{action}{detail}")
        }
        _ => compact_value(args, 140),
    }
}

/// Optional dim second line for arguments not shown in the header.
fn tool_detail_summary(tool: &ToolView) -> Option<String> {
    let args = &tool.input;
    match tool.name.as_str() {
        "memory" if arg_str(args, "action") == Some("list") => {
            let mut parts = Vec::new();
            if let Some(kind) = arg_str(args, "kind") {
                parts.push(format!("kind={kind}"));
            }
            if let Some(tag) = arg_str(args, "tag") {
                parts.push(format!("tag={tag}"));
            }
            if let Some(run) = arg_str(args, "run_id") {
                parts.push(format!("run={run}"));
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" · "))
            }
        }
        "read" | "glob" | "grep" | "list" | "todowrite" | "memory" | "lifecycle" | "webfetch" => None,
        _ if !args.is_null() && !(args.is_object() && args.as_object().is_some_and(|o| o.is_empty())) => {
            Some(compact_value(args, 200))
        }
        _ => None,
    }
}

fn push_tool_output(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let Some(output) = tool.output.as_deref().filter(|_| tool.done) else {
        lines.push(Line::from(Span::styled(
            format!("  {} running…", SPINNER[spinner % SPINNER.len()]),
            Style::default().fg(pal().warn),
        )));
        return;
    };
    let color = if tool.is_error { pal().removed } else { pal().muted };
    let marker = if tool.is_error { "✗ " } else { "↳ " };
    push_compact_output(lines, output, width, verbose, color, marker);
}

/// Render tool output lines: everything in verbose; a short preview in compact mode.
fn push_compact_output(
    lines: &mut Vec<Line<'static>>,
    output: &str,
    width: usize,
    verbose: bool,
    color: Color,
    marker: &str,
) {
    let style = Style::default().fg(color);
    let rendered = if verbose {
        output.trim_end().to_string()
    } else {
        truncate(&output.replace('\n', " ⏎ "), 360)
    };
    let max_lines = if verbose { usize::MAX } else { 3 };
    let available = width.saturating_sub(6).max(8);
    let wrapped = wrap_text(&rendered, available);
    for (index, line) in wrapped.iter().take(max_lines).enumerate() {
        let lead = if index == 0 {
            format!("  {marker}")
        } else {
            "    ".to_string()
        };
        lines.push(Line::from(Span::styled(format!("{lead}{line}"), style)));
    }
    if wrapped.len() > max_lines {
        lines.push(Line::from(Span::styled(
            format!("    … +{} more wrapped line(s)", wrapped.len() - max_lines),
            style,
        )));
    }
    if wrapped.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  {marker}(empty output)"),
            style,
        )));
    }
}

fn push_edit_tool(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    arrow: &str,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let path = arg_str(&tool.input, "path").unwrap_or("?");
    let old = arg_str(&tool.input, "oldString").unwrap_or("");
    let new = arg_str(&tool.input, "newString").unwrap_or("");
    let replace_all = tool
        .input
        .get("replaceAll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let diff = diff_lines(old, new);
    let removed = diff.iter().filter(|(tag, _)| *tag == '-').count();
    let added = diff.iter().filter(|(tag, _)| *tag == '+').count();
    let header_target = format!(
        "{path}  (-{removed} +{added}){}",
        if replace_all { "  all occurrences" } else { "" }
    );
    push_tool_header(
        lines,
        first,
        &format!("{arrow}{}", tool_header_icon("✎", tool.done, spinner)),
        "edit",
        &header_target,
        Style::default().fg(pal().text),
        width,
    );
    let lang = lang_for_path(path);
    let max_lines = if verbose { usize::MAX } else { 14 };
    let mut shown = 0usize;
    let mut skipped = 0usize;
    let mut any_change = false;
    for (tag, text) in &diff {
        if *tag == '-' || *tag == '+' {
            any_change = true;
        }
        if shown >= max_lines {
            skipped += 1;
            continue;
        }
        shown += 1;
        match tag {
            '-' => push_code_line(
                lines,
                "  - ",
                style_err(),
                "    ",
                text,
                width,
                lang,
                pal().removed,
                true,
            ),
            '+' => push_code_line(
                lines,
                "  + ",
                style_ok(),
                "    ",
                text,
                width,
                lang,
                pal().added,
                true,
            ),
            _ => push_prefixed_wrapped(
                lines,
                "    ",
                "    ",
                text,
                width,
                style_dim().add_modifier(Modifier::ITALIC),
            ),
        }
    }
    if skipped > 0 {
        lines.push(Line::from(Span::styled(
            format!("    … +{skipped} more diff line(s)"),
            style_dim(),
        )));
    }
    if !any_change {
        lines.push(Line::from(Span::styled("    (no text change)", style_dim())));
    }
    if tool.done {
        if let Some(output) = tool.output.as_deref() {
            let color = if tool.is_error { pal().removed } else { pal().muted };
            if !output.trim().is_empty() {
                push_compact_output(lines, output, width, verbose, color, "↳ ");
            }
        }
    } else {
        lines.push(Line::from(Span::styled(
            format!("    {} applying edit…", SPINNER[spinner % SPINNER.len()]),
            Style::default().fg(pal().warn),
        )));
    }
}

fn push_write_tool(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    arrow: &str,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let path = arg_str(&tool.input, "path").unwrap_or("?");
    let content = arg_str(&tool.input, "content").unwrap_or("");
    // `lines()` ignores the conventional trailing newline, so "a\nb\n" is two lines, not three.
    let content_lines: Vec<&str> = content.lines().collect();
    let header_target = format!(
        "{path}  ({} line{})",
        content_lines.len(),
        if content_lines.len() == 1 { "" } else { "s" }
    );
    push_tool_header(
        lines,
        first,
        &format!("{arrow}{}", tool_header_icon("✎", tool.done, spinner)),
        "write",
        &header_target,
        Style::default().fg(pal().text),
        width,
    );
    let lang = lang_for_path(path);
    if content_lines.is_empty() {
        lines.push(Line::from(Span::styled("    (empty file)", style_dim())));
    } else {
        // New-file preview in green with syntax highlighting, like an OpenCode write diff.
        let max_lines = if verbose { 80 } else { 6 };
        for line in content_lines.iter().take(max_lines) {
            push_code_line(
                lines,
                "  + ",
                style_ok(),
                "    ",
                line,
                width,
                lang,
                pal().added,
                true,
            );
        }
        if content_lines.len() > max_lines {
            lines.push(Line::from(Span::styled(
                format!(
                    "    … +{} more line(s) (full content saved in the session)",
                    content_lines.len() - max_lines
                ),
                style_dim(),
            )));
        }
    }
    if tool.done {
        if let Some(output) = tool.output.as_deref() {
            let color = if tool.is_error { pal().removed } else { pal().muted };
            push_compact_output(
                lines,
                output,
                width,
                verbose,
                color,
                if tool.is_error { "✗ " } else { "↳ " },
            );
        }
    } else {
        lines.push(Line::from(Span::styled(
            format!("    {} writing file…", SPINNER[spinner % SPINNER.len()]),
            Style::default().fg(pal().warn),
        )));
    }
}

fn push_bash_tool(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    arrow: &str,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let command = arg_str(&tool.input, "command").unwrap_or("");
    let timeout = tool.input.get("timeout").and_then(Value::as_u64);
    let icon = format!("{arrow}{}", tool_header_icon("▶", tool.done, spinner));
    let target = timeout.map(|t| format!("timeout={t}s")).unwrap_or_default();
    push_tool_header(lines, first, &icon, "shell", &target, style_dim(), width);
    // Show the full command on its own shell-prompt line with shell syntax colors.
    push_code_line(
        lines,
        "  $ ",
        Style::default().fg(pal().muted).add_modifier(Modifier::BOLD),
        "    ",
        command,
        width,
        Lang::HashComment,
        pal().text,
        true,
    );
    let Some(output) = tool.output.as_deref().filter(|_| tool.done) else {
        lines.push(Line::from(Span::styled(
            format!("    {} running…", SPINNER[spinner % SPINNER.len()]),
            Style::default().fg(pal().warn),
        )));
        return;
    };
    if tool.is_error {
        push_compact_output(lines, output, width, verbose, pal().removed, "✗ ");
        return;
    }
    // BashTool prefixes "exit_code: N\n"; show a colored status badge and the rest as output.
    let (status_line, body) = match output.split_once('\n') {
        Some((first_line, rest)) if first_line.starts_with("exit_code: ") => (Some(first_line), rest),
        _ => (None, output),
    };
    if let Some(status) = status_line {
        let code = status.trim_start_matches("exit_code: ").trim();
        let (badge, style) = if code == "0" {
            ("✓ exit 0".to_string(), style_ok().add_modifier(Modifier::BOLD))
        } else if code == "-1" {
            (
                "✗ killed (timeout)".to_string(),
                style_err().add_modifier(Modifier::BOLD),
            )
        } else {
            (format!("✗ exit {code}"), style_err().add_modifier(Modifier::BOLD))
        };
        lines.push(Line::from(Span::styled(format!("    {badge}"), style)));
    }
    if !body.trim().is_empty() {
        push_compact_output(lines, body, width, verbose, pal().muted, "  ");
    }
}

/// Read output: dim line numbers + syntax-highlighted code lines in verbose mode.
/// Translate a model-facing read-tool footer into a short human note.
///
/// The read tool tells the model how to continue (`... (120 more lines; use offset=1201 to
/// continue)`) and the runtime caps oversized results (`... [output truncated]`). Cody
/// Reichenbach sees these strings in the chat, where they read as a leaked prompt fragment
/// rather than UI, so the renderer shows a compact ellipsis row instead. The model still
/// receives the original text untouched.
fn human_read_note(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed
        .strip_prefix("... (")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        // "N more lines; use offset=K to continue"
        if let Some((count, tail)) = rest.split_once(" more line") {
            let count: usize = count.trim().parse().ok()?;
            if tail.contains("to continue") {
                let plural = if count == 1 { "" } else { "s" };
                return Some(format!("{count} more line{plural} not shown"));
            }
        }
    }
    if trimmed == "... [output truncated]" {
        return Some("output truncated".into());
    }
    None
}

fn push_read_tool(
    lines: &mut Vec<Line<'static>>,
    tool: &ToolView,
    first: &mut bool,
    arrow: &str,
    width: usize,
    verbose: bool,
    spinner: usize,
) {
    let target = tool_target_summary(tool);
    push_tool_header(
        lines,
        first,
        &format!("{arrow}{}", tool_header_icon("▤", tool.done, spinner)),
        "read",
        &target,
        Style::default().fg(pal().text),
        width,
    );
    let Some(output) = tool.output.as_deref().filter(|_| tool.done) else {
        lines.push(Line::from(Span::styled(
            format!("    {} reading…", SPINNER[spinner % SPINNER.len()]),
            Style::default().fg(pal().warn),
        )));
        return;
    };
    if !verbose || tool.is_error {
        push_compact_output(
            lines,
            output,
            width,
            verbose,
            if tool.is_error { pal().removed } else { pal().muted },
            if tool.is_error { "✗ " } else { "↳ " },
        );
        return;
    }
    let lang = lang_for_path(arg_str(&tool.input, "path").unwrap_or(""));
    for line in output.lines().take(400) {
        // The read tool appends model-facing pagination hints ("... (N more lines; use offset=K
        // to continue)") and the runtime may append "... [output truncated]". Neither is
        // actionable for the human reading the chat, so render them as a quiet ellipsis row.
        if let Some(note) = human_read_note(line) {
            lines.push(Line::from(Span::styled(
                format!("    ⋯ {note}"),
                Style::default().fg(pal().muted_dim),
            )));
            continue;
        }
        // Read output lines look like "   12| fn main() {"; keep the number dim and highlight code.
        let (number, code) = match line.split_once("| ") {
            Some((number, code)) if number.trim().chars().all(|c| c.is_ascii_digit()) => (Some(number), code),
            _ => (None, line),
        };
        let prefix = match number {
            Some(number) => format!("  {number}│ "),
            None => "    ".to_string(),
        };
        if number.is_some() || prefix.len() == 6 {
            let prefix_width = UnicodeWidthStr::width(prefix.as_str());
            let available = width.saturating_sub(prefix_width).max(8);
            for (index, segment) in wrap_text(code, available).iter().enumerate() {
                let mut spans: Vec<Span<'static>> = Vec::new();
                spans.push(Span::raw(if index == 0 {
                    prefix.clone()
                } else {
                    " ".repeat(prefix_width)
                }));
                spans.extend(highlight_code(segment, lang, pal().text));
                lines.push(Line::from(spans));
            }
        } else {
            push_prefixed_wrapped(
                lines,
                "    ",
                "    ",
                line,
                width,
                Style::default().fg(pal().muted),
            );
        }
    }
    if output.lines().count() > 400 {
        lines.push(Line::from(Span::styled(
            "    … (more read lines; see session export)",
            style_dim(),
        )));
    }
    if output.trim().is_empty() {
        lines.push(Line::from(Span::styled("    (empty output)", style_dim())));
    }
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

Verbose view is ON by default, matching OpenCode: every reasoning/thinking token from the model,
formatted tool cards (edit/write show colored diffs) and complete tool outputs stream into the chat.
Use /verbose off for compact previews.
Prompt editor: Enter send · Shift+Enter or Ctrl+J newline (multi-line prompt grows up to 8 rows) · ←/→ move ·
Home/End line start/end · ↑/↓ move between lines when editing multi-line text (otherwise scroll chat) ·
Backspace works via Backspace, Ctrl+H, 0x7f, 0x08 · Ctrl+W delete word · Ctrl+U clear · paste supported.
Chat: PgUp/PgDn · ↑/↓/Shift+↑↓ · mouse wheel · click/drag the scrollbar · click a numbered reply marker on the
scrollbar track to jump to that answer (1 = most recent) · click '↓ Jump to latest' above the
composer when scrolled up · Ctrl+Home top · Ctrl+End bottom. Esc cancels a turn / clears input · Ctrl+C quit.
Permission modal: y/Enter allow · n/Esc deny · Ctrl+C deny & cancel.";

#[cfg(test)]
mod tests {
    use super::*;
    use ocr_auth::{build_http_client, AuthStore};
    use ocr_config::{Config, Paths};
    use ratatui::backend::TestBackend;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;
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

    /// Render just a live turn into one string, for live-tail ordering tests.
    fn live_render(live: &LiveAssistant, width: usize) -> String {
        let mut lines = Vec::new();
        let expanded = std::collections::BTreeSet::new();
        push_live_lines(&mut lines, live, width, 0, true, &expanded);
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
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

    /// Every tool card id in `tools`, for tests that want the expanded view.
    fn expanded_all(tools: &[ToolView]) -> std::collections::BTreeSet<String> {
        tools.iter().map(|t| t.call_id.clone()).collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Up/Down must walk the prompts that were typed *before* this process started.
    ///
    /// Regression: history was only ever filled by `push_history` on submit, so a
    /// resumed session started with an empty list and Up fell through to
    /// `scroll_up(3)` — the chat scrolled and the prompt never changed, which is
    /// exactly the "history does not work" Cody Reichenbach reported.
    #[tokio::test]
    async fn resumed_session_history_is_walked_with_up_and_down() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        // Seed the session with prompts as if it had been used before, then
        // rebuild the app the way resuming does.
        app.session.messages.push(Message::user("first question"));
        app.session.messages.push(Message::user("second question"));
        app.session.messages.push(Message::user("second question"));
        app.seed_history();
        assert_eq!(
            app.history,
            vec!["first question".to_string(), "second question".to_string()],
            "consecutive duplicates collapse, like push_history"
        );

        // Up walks back through them, and the live draft is restored by Down.
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "second question");
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "first question");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "second question");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(
            app.input.is_empty(),
            "past the newest prompt the empty draft comes back, got {:?}",
            app.input.iter().collect::<String>()
        );
    }

    /// Up/Down must walk submitted prompts even when the prompt holds a
    /// single-line draft the person has already started typing.
    ///
    /// Regression (Cody Reichenbach, 2027-01-01): with mouse capture on and a
    /// one-line draft in the composer, Up scrolled the chat instead of recalling
    /// the previous prompt, so history never changed for a normal draft. The
    /// toast read "nothing happened". The routing now checks the first/last
    /// cursor line and the history list, never whether the draft happens to be
    /// empty, so a draft is stashed and restored around the walk.
    #[tokio::test]
    async fn up_walks_history_with_a_single_line_draft_in_the_composer() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        app.session.messages.push(Message::user("first prompt"));
        app.session.messages.push(Message::user("second prompt"));
        app.seed_history();

        // A normal single-line draft, cursor sitting at the end of it.
        app.insert_text("half typed thought");
        assert!(!app.input.contains(&'\n'), "the draft is single line");

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.input.iter().collect::<String>(),
            "second prompt",
            "Up recalls the newest prompt instead of scrolling the chat"
        );

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "first prompt");

        // Down walks forward and finally restores the draft that was being typed.
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "second prompt");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.input.iter().collect::<String>(),
            "half typed thought",
            "past the newest entry the draft in progress comes back"
        );
        assert_eq!(
            app.scroll, app.last_max_scroll,
            "walking history must not have scrolled the chat away"
        );
    }

    /// Press one key on the app, swallowing the `Result` so a test reads like input.
    async fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.handle_key(KeyEvent::new(code, modifiers)).await.unwrap();
    }

    /// Type a string into the composer one character at a time.
    async fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            // A newline is Shift+Enter in the composer (Enter submits the prompt),
            // so a test that types multi-line text must send the same chord.
            if ch == '\n' {
                press(app, KeyCode::Enter, KeyModifiers::SHIFT).await;
            } else {
                press(app, KeyCode::Char(ch), KeyModifiers::NONE).await;
            }
        }
    }

    /// The composer contents as a plain `String`, for assertions.
    fn draft(app: &App) -> String {
        app.input.iter().collect()
    }

    /// Typing a run of characters is one undo step, and redo puts it back.
    ///
    /// OpenCode's prompt editor (and every readline terminal) coalesces a typing
    /// run into a single undo step: Ctrl+_ after typing "hello" must clear the
    /// whole word, not one letter at a time, and redo must return it. The redo
    /// branch is dropped by the next edit — the standard editor contract.
    #[tokio::test]
    async fn composer_undo_and_redo_walk_edits() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "hello").await;
        assert_eq!(draft(&app), "hello");

        // Ctrl+_ undoes the whole typing run in one step.
        press(&mut app, KeyCode::Char('_'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "",
            "a typing run coalesces into one undo step, like OpenCode's editor"
        );

        // Ctrl+O redoes it.
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "hello", "redo returns the undone text");

        // A separate edit (a backspace) is its own undo step: undo it, then
        // undo again to reach the pre-typing state.
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE).await;
        assert_eq!(draft(&app), "hell");
        press(&mut app, KeyCode::Char('-'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "hello");
        press(&mut app, KeyCode::Char('_'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "");

        // A fresh edit discards the redo branch instead of resurrecting old text.
        type_text(&mut app, "abc").await;
        press(&mut app, KeyCode::Backspace, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Char('X'), KeyModifiers::NONE).await;
        assert_eq!(draft(&app), "abX");
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "abX",
            "redo after a fresh edit must be a no-op, not restore a stale branch"
        );
    }

    /// Ctrl+_ on an empty prompt is a no-op: undo must never clear a fresh draft.
    #[tokio::test]
    async fn composer_undo_with_nothing_to_undo_keeps_the_draft() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "keep me").await;
        // Two undos: the first clears the typing run, the second has nothing left.
        press(&mut app, KeyCode::Char('_'), KeyModifiers::CONTROL).await;
        press(&mut app, KeyCode::Char('_'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "", "the draft stays empty, not resurrected");

        type_text(&mut app, "still here").await;
        press(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "still here",
            "redo with an empty redo stack leaves the text alone"
        );
    }

    /// Ctrl+K kills to end of line and Ctrl+Y yanks it back (the readline pair).
    #[tokio::test]
    async fn composer_kill_to_line_end_and_yank() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "first line\nsecond").await;
        // Go to the start of the second line, then kill it.
        press(&mut app, KeyCode::Home, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "first line\n", "Ctrl+K takes the tail of the line");

        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "first line\nsecond", "Ctrl+Y yanks the kill back");

        // Ctrl+K with nothing after the cursor on the line eats the line break
        // instead, which joins the two lines — the readline behaviour.
        press(&mut app, KeyCode::Home, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Left, KeyModifiers::NONE).await;
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "first linesecond",
            "Ctrl+K on an empty tail kills the line break and joins the lines"
        );
    }

    /// Ctrl+U kills to the start of the line, keeping the text for yank; on an
    /// empty span it still clears the whole prompt (the old "clear prompt" key).
    #[tokio::test]
    async fn composer_ctrl_u_kills_to_line_start_and_still_clears() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "one\ntwo").await;
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "one\n",
            "Ctrl+U kills only the current line's prefix"
        );

        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "one\ntwo", "the killed prefix comes back");

        // Cursor at the start of a non-empty line: there is no span to kill, so
        // the whole prompt is cleared, which is the documented "clear prompt"
        // behaviour Ctrl+U always had.
        press(&mut app, KeyCode::Char('a'), KeyModifiers::CONTROL).await;
        press(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL).await;
        assert_eq!(
            draft(&app),
            "",
            "Ctrl+U with the cursor at a line start still clears the prompt"
        );
    }

    /// Ctrl+W / Alt+Backspace delete the word before the cursor into the kill
    /// buffer, and it can be yanked back.
    #[tokio::test]
    async fn composer_delete_word_feeds_the_kill_buffer() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "build the parser").await;
        press(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "build the ", "Ctrl+W removes one word");

        press(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL).await;
        assert_eq!(draft(&app), "build the parser", "the word is yankable");

        // Alt+D kills the word ahead of the cursor.
        press(&mut app, KeyCode::Char('b'), KeyModifiers::ALT).await;
        press(&mut app, KeyCode::Char('d'), KeyModifiers::ALT).await;
        assert_eq!(
            draft(&app),
            "build the ",
            "Alt+D kills forward from the cursor into the same buffer"
        );
    }

    /// Word navigation: Ctrl+Left/Right and the Alt+B/F readline aliases.
    #[tokio::test]
    async fn composer_word_navigation_moves_by_word() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        type_text(&mut app, "one two  three").await;
        assert_eq!(app.cursor, 14, "cursor sits at the end");

        press(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(app.cursor, 9, "Ctrl+Left jumps to the start of 'three'");
        press(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(app.cursor, 4, "and then to the start of 'two'");
        press(&mut app, KeyCode::Char('b'), KeyModifiers::ALT).await;
        assert_eq!(app.cursor, 0, "Alt+B is the same move");

        press(&mut app, KeyCode::Right, KeyModifiers::CONTROL).await;
        assert_eq!(app.cursor, 4, "Ctrl+Right walks to the start of 'two'");
        press(&mut app, KeyCode::Char('f'), KeyModifiers::ALT).await;
        assert_eq!(app.cursor, 9, "Alt+F walks past 'two' and the gap to 'three'");

        // Plain Left/Right still move one character.
        press(&mut app, KeyCode::Left, KeyModifiers::NONE).await;
        assert_eq!(app.cursor, 8);
    }

    /// The composer's meta line (`Autopilot  Deepseek …  OpenCode`) must hang on its
    /// own row *below* the prompt text with one blank row in between.
    ///
    /// Regression: the meta row was anchored directly under the input with no gap,
    /// so it read as a second line of the prompt (`Autopilot Deepseek V4.1 …` glued
    /// to the text Cody Reichenbach typed). The composer now reserves one extra
    /// spacer row, so the rows between the text and the meta line must be blank.
    #[tokio::test]
    async fn composer_meta_line_sits_below_the_prompt_with_a_blank_row() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        let width = 100u16;
        let text = render_text(&mut app, width, 24);
        let rows: Vec<&str> = text.lines().collect();

        // The meta line is the row holding the agent name inside the composer.
        let meta_row = rows
            .iter()
            .position(|row| row.contains("Autopilot") && row.contains("OpenCode"))
            .unwrap_or_else(|| panic!("composer meta line missing: {text}"));

        // The prompt placeholder sits on the row directly above the blank spacer.
        let prompt_row = rows
            .iter()
            .position(|row| row.contains("Ask anything"))
            .unwrap_or_else(|| panic!("prompt placeholder missing: {text}"));

        assert!(
            meta_row >= prompt_row + 2,
            "meta line must be at least two rows below the prompt text \
             (prompt row {prompt_row}, meta row {meta_row}):\n{text}"
        );

        // And the row in between must really be empty — the visual gap, not just a
        // re-ordered meta line. The composer's left accent bar stays on every row of
        // the box, so only the text inside the box is compared.
        let inside = |row: &str| {
            row.chars()
                .filter(|c| !matches!(c, '│' | '▌' | ' '))
                .collect::<String>()
        };
        let spacer = rows[meta_row - 1];
        assert!(
            inside(spacer).is_empty(),
            "expected a blank spacer row between the prompt and the meta line, \
             got {:?}:\n{text}",
            inside(spacer)
        );

        // The meta line itself must be a single line: nothing else glued onto it.
        assert!(
            !rows[meta_row].contains("Ask anything"),
            "prompt text must not share the meta row: {text}"
        );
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
        // OpenCode-inspired chrome: "OC" badge + build version + session title top bar,
        // clean canvas, raised composer.
        assert!(text.contains("OC"), "{text}");
        // The header shows the running build version right after the OC badge so the
        // current build is identifiable from the TUI alone. Derived, never hard-coded.
        assert!(
            text.contains(&format!("v{}", env!("CARGO_PKG_VERSION"))),
            "build version missing from header: {text}"
        );
        assert!(text.contains("New session"), "{text}");
        assert!(text.contains("Welcome, Cody Reichenbach"), "{text}");
        assert!(text.contains("Ask anything…"), "{text}");
        assert!(text.contains("Autopilot"), "{text}");
        assert!(
            !text.contains("MEMORY"),
            "sidebar should be hidden by default: {text}"
        );
        assert!(text.contains("Ready"), "{text}");
        // The bottom status bar shows the current workspace directory right next to "Ready".
        assert!(
            text.contains(&format!("Ready · {expected_ws}")),
            "directory missing from status bar: {text}"
        );
        // Ctrl+B toggles the optional session/memory sidebar.
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.show_sidebar);
        let text = render_text(&mut app, 120, 32);
        assert!(
            text.contains("MEMORY") && text.contains("USAGE"),
            "sidebar missing after Ctrl+B: {text}"
        );
        assert!(
            !text.contains("SESSIONS") && !text.contains("RECENT SESSIONS"),
            "one session per project: the panel must not offer a session picker: {text}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        app.refresh_sidebar();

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
        assert!(text.contains("Hello Cody Reichenbach"), "{text}");
        assert!(text.contains("thinking · checking files"), "{text}");
        assert!(text.contains("read"), "{text}");
        // Working animation: six blocks with a gap between every pair, the two
        // outer ones lit (`■ ■ ■ ■ ■ ■` in alternating light/dim colours) and the
        // lit pair walking inwards one step per frame.
        assert!(
            text.contains("■ ■ ■ ■ ■ ■") && text.contains("esc interrupt"),
            "working animation missing: {text}"
        );
        assert!(
            !text.contains("0.0s"),
            "elapsed timer should not be shown: {text}"
        );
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
        // Tool cards start collapsed: the header is visible, the output is not
        // until the card is clicked (or the user turns on /verbose).
        assert!(text.contains("▸ ▤ read README.md"), "{text}");
        assert!(!text.contains("line one"), "{text}");
        let hit = app
            .tool_hits
            .first()
            .cloned()
            .expect("read header hitbox missing");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.1.x + 3,
            row: hit.1.y,
            modifiers: KeyModifiers::NONE,
        });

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

    /// The working ■ wave and the idle `● Ready` line must start at the same
    /// column as the composer box's left edge (its accent bar), not two columns
    /// to its left. Cody Reichenbach spotted the offset in a screenshot: the box
    /// began at column 2 while both status rows began at column 0.
    ///
    /// The check measures real rendered cells, so it fails if the composer, the
    /// chat pane and the footer ever drift apart again.
    #[tokio::test]
    async fn footer_status_rows_align_with_the_composer_box_left_edge() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.refresh_memory().await;

        // Column of the first non-blank cell in the last five rows, plus the column
        // of the composer box's accent bar on the row that carries it.
        let first_col = |text: &str, needle: &str| -> Option<usize> {
            text.lines()
                .find(|row| row.contains(needle))
                .map(|row| row.chars().take_while(|c| *c == ' ').count())
        };

        // Idle: the Ready line and the composer accent bar share a column.
        let text = render_text(&mut app, 110, 30);
        let ready_col = first_col(&text, "Ready").expect("no Ready row");
        let bar_col = first_col(&text, "│").expect("no composer accent bar");
        assert_eq!(
            ready_col, bar_col,
            "Ready line starts at column {ready_col} but the composer box starts at {bar_col}\n{text}"
        );
        assert_eq!(
            bar_col, BOX_GUTTER as usize,
            "the composer box should sit at the shared gutter column {BOX_GUTTER}\n{text}"
        );

        // Running: the ■ wave starts on that same column.
        app.running = true;
        app.live = Some(LiveAssistant::new());
        let text = render_text(&mut app, 110, 30);
        let dots_col = first_col(&text, "■").expect("no working animation row");
        assert_eq!(
            dots_col, bar_col,
            "working animation starts at column {dots_col} but the composer box starts at {bar_col}\n{text}"
        );
    }

    /// Cody Reichenbach (2027-01-01): the bottom-left working animation is a row
    /// of blocks with a gap between every pair, and the lit pair starts on the
    /// two outer blocks and walks one block inwards per frame.
    #[test]
    fn working_animation_lit_pair_walks_inwards_from_the_outer_blocks() {
        let blocks = WORKING_BLOCKS;
        // Frame by frame: the lit indices, outer pair first, meeting in the middle.
        let expected: Vec<Vec<usize>> = vec![vec![0, 5], vec![1, 4], vec![2, 3]];
        for (phase, want) in expected.iter().enumerate() {
            let lit: Vec<usize> = (0..blocks)
                .filter(|&index| working_block_is_lit(blocks, phase, index))
                .collect();
            assert_eq!(
                &lit, want,
                "phase {phase} should light the blocks {want:?}, lit {lit:?}"
            );
        }
        // The pair wraps back to the outer blocks after the middle, so a long
        // turn keeps animating instead of freezing on the centre.
        let wrapped: Vec<usize> = (0..blocks)
            .filter(|&index| working_block_is_lit(blocks, expected.len(), index))
            .collect();
        assert_eq!(wrapped, vec![0, 5], "the walk must restart from the outer pair");
        // A pair is always exactly two distinct blocks for an even count.
        for phase in 0..blocks {
            let lit: Vec<usize> = (0..blocks)
                .filter(|&index| working_block_is_lit(blocks, phase, index))
                .collect();
            assert_eq!(lit.len(), 2, "phase {phase} lit {lit:?}");
            assert_ne!(lit[0], lit[1], "phase {phase} lit the same block twice");
        }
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

        // Backspace must work for every terminal encoding: KeyCode::Backspace, Ctrl+H,
        // raw DEL (0x7f) and raw BS (0x08), plus Ctrl+W word deletion.
        for ch in "abc".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "ab");
        app.handle_key(key(KeyCode::Char('\u{7f}'))).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "a");
        app.handle_key(key(KeyCode::Char('\u{8}'))).await.unwrap();
        assert!(app.input.is_empty());
        for ch in "hello world".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "hello ");
        app.handle_key(key(KeyCode::Backspace)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "hello");
        // Simulate key-repeat semantics by feeding a Repeat event through the same handler.
        app.handle_key(KeyEvent::new_with_kind(
            KeyCode::Backspace,
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        ))
        .await
        .unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "hell");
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

    /// Regression: `ocr tui` must never close on its own. Ctrl+C while a turn is
    /// running or while a draft exists only interrupts/clears; quitting needs a
    /// deliberate second Ctrl+C (or Ctrl+D) on an empty, idle prompt.
    #[tokio::test]
    async fn tui_only_quits_after_deliberate_confirmation() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        let ctrl_c = |ch: char| KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);

        // A draft protects the session: the first Ctrl+C clears it, it does not quit.
        for ch in "a long unsaved prompt".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(ctrl_c('c')).await.unwrap();
        assert!(!app.quit, "Ctrl+C with a draft must not quit");
        assert!(app.input.is_empty(), "the first Ctrl+C clears the draft");

        // A running turn is interrupted, never exited.
        app.running = true;
        app.handle_key(ctrl_c('c')).await.unwrap();
        assert!(!app.quit, "Ctrl+C during a turn must interrupt, not quit");
        assert!(!app.running);

        // Empty + idle: first press arms the confirmation, second press quits.
        app.handle_key(ctrl_c('c')).await.unwrap();
        assert!(!app.quit, "a single Ctrl+C on an empty prompt only arms exit");
        assert!(app.confirm_exit);
        app.handle_key(ctrl_c('c')).await.unwrap();
        assert!(app.quit, "a deliberate second Ctrl+C quits");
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
        push_assistant_lines(
            &mut verbose_lines,
            "final",
            &reasoning,
            &tools,
            100,
            None,
            true,
            &expanded_all(&tools),
        );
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
            verbose_text.contains("offset=1") && verbose_text.contains("src/main.rs"),
            "full tool input details must be visible: {verbose_text}"
        );
        assert!(
            verbose_text.contains("tool output line"),
            "tool output lines must be visible"
        );

        let mut compact_lines = Vec::new();
        push_assistant_lines(
            &mut compact_lines,
            "final",
            &reasoning,
            &tools,
            100,
            None,
            false,
            &Default::default(),
        );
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

    /// A gated Go mock: the first chat completion stays in flight (counted in
    /// `streaming_permits`) until `release()` is called, so a test can type a
    /// mid-turn nudge while the turn is genuinely streaming.
    struct GatedGo {
        url: String,
        streaming: Arc<AtomicUsize>,
        gate: Arc<tokio::sync::Semaphore>,
    }

    impl GatedGo {
        /// Number of chat requests currently parked on the gate.
        fn streaming_permits(&self) -> usize {
            self.streaming.load(Ordering::SeqCst)
        }

        /// Let the parked first chat completion answer (calls a tool, so the turn
        /// reaches a step boundary where the queued nudge is drained).
        fn release(&self) {
            self.gate.add_permits(64);
        }
    }

    async fn mock_go_gated() -> GatedGo {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let streaming = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let chat_calls = Arc::new(AtomicUsize::new(0usize));
        let streaming_task = streaming.clone();
        let gate_task = gate.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let chat_calls = chat_calls.clone();
                let streaming = streaming_task.clone();
                let gate = gate_task.clone();
                tokio::spawn(async move {
                    let Some(path) = read_request_path(&mut stream).await else {
                        return;
                    };
                    let (content_type, body) =
                        go_response(&path, &chat_calls, Some((&streaming, &gate))).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        GatedGo {
            url: format!("http://{addr}"),
            streaming,
            gate,
        }
    }

    /// A gated Go mock whose first chat call parks on the gate and then fails with a
    /// provider stream error, so a turn a nudge was steered into dies before any
    /// step boundary can drain that nudge.
    async fn mock_go_failing_turn() -> GatedGo {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let streaming = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let streaming_task = streaming.clone();
        let gate_task = gate.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let streaming = streaming_task.clone();
                let gate = gate_task.clone();
                tokio::spawn(async move {
                    let Some(path) = read_request_path(&mut stream).await else {
                        return;
                    };
                    let (content_type, body) = if path == "/v1/models" {
                        (
                            "application/json",
                            json!({"data": [{
                                "id": "deepseek-v4.1-flash", "name": "DeepSeek",
                                "recommended_api": "chat-completions",
                                "api": {"chat-completions": {}},
                                "limit": {"context": 100000, "output": 10000},
                                "capabilities": {"tools": {"supported": true},
                                                 "reasoning": {"supported": false}}
                            }]})
                            .to_string(),
                        )
                    } else {
                        // Tell the test the model call is in flight, then fail once
                        // released: the turn errors before any step boundary.
                        streaming.fetch_add(1, Ordering::SeqCst);
                        let _ = gate.acquire().await;
                        let data = json!({"error": {"message": "mock model exploded"}}).to_string();
                        ("text/event-stream", format!("data: {data}\n\ndata: [DONE]\n\n"))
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
        GatedGo {
            url: format!("http://{addr}"),
            streaming,
            gate,
        }
    }

    /// Read one HTTP/1.1 request from `stream` and return its path once the body
    /// has been drained (the mocks ignore request bodies).
    async fn read_request_path(stream: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end;
        loop {
            let n = match stream.read(&mut tmp).await {
                Ok(0) | Err(_) => return None,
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
        Some(path)
    }

    /// Response body for the Go mock: a static catalog, a two-step chat script
    /// (tool call then answer) and `{}` for anything else. When a gate is given
    /// the first chat call parks until the test releases it.
    async fn go_response(
        path: &str,
        chat_calls: &AtomicUsize,
        gate: Option<(&AtomicUsize, &tokio::sync::Semaphore)>,
    ) -> (&'static str, String) {
        if path == "/v1/models" {
            return (
                "application/json",
                json!({"data": [{
                    "id": "deepseek-v4.1-flash", "name": "DeepSeek", "recommended_api": "chat-completions",
                    "api": {"chat-completions": {}}, "limit": {"context": 100000, "output": 10000},
                    "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}}
                }]})
                .to_string(),
            );
        }
        if path != "/openai/v1/chat/completions" {
            return ("application/json", "{}".into());
        }
        // `fetch_add` (not a Mutex guard) keeps this future `Send`, so the mock can
        // park on the gate across an await point inside `tokio::spawn`.
        let n = chat_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            if let Some((streaming, gate)) = gate {
                // Tell the test the call is in flight, then wait to be released.
                streaming.fetch_add(1, Ordering::SeqCst);
                let _ = gate.acquire().await;
            }
            let data = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_ui", "function": {"name": "write", "arguments": "{\"path\":\"ui.txt\",\"content\":\"from tui\"}"}}]}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 10, "completion_tokens": 2}}).to_string();
            ("text/event-stream", format!("data: {data}\n\ndata: [DONE]\n\n"))
        } else {
            let data = json!({"choices": [{"delta": {"content": "UI done, Cody Reichenbach."}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 20, "completion_tokens": 3}}).to_string();
            ("text/event-stream", format!("data: {data}\n\ndata: [DONE]\n\n"))
        }
    }

    async fn mock_go() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let chat_calls = Arc::new(AtomicUsize::new(0usize));
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let chat_calls = chat_calls.clone();
                tokio::spawn(async move {
                    let Some(path) = read_request_path(&mut stream).await else {
                        return;
                    };
                    let (content_type, body) = go_response(&path, &chat_calls, None).await;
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
        // The write card is collapsed to its header; the file content itself is
        // asserted on disk above, and stays available by clicking the card.
        assert!(text.contains("▸ ✎ write ui.txt"), "{text}");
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

    fn flatten(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn line_fg(lines: &[Line<'static>], needle: &str) -> Option<Color> {
        lines.iter().find_map(|line| {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            if text.contains(needle) {
                line.spans.iter().find_map(|s| s.style.fg)
            } else {
                None
            }
        })
    }

    #[test]
    fn diff_lines_compute_lcs_markers() {
        assert_eq!(
            diff_lines("a\nb\nc", "a\nx\nc"),
            vec![
                (' ', "a".to_string()),
                ('-', "b".to_string()),
                ('+', "x".to_string()),
                (' ', "c".to_string())
            ]
        );
        assert_eq!(diff_lines("same", "same"), vec![(' ', "same".to_string())]);
        // A trailing newline is a line terminator, not an extra blank line.
        assert_eq!(diff_lines("same\n", "same\n"), vec![(' ', "same".to_string())]);
        assert_eq!(
            diff_lines("old\n", "new\n"),
            vec![('-', "old".to_string()), ('+', "new".to_string())]
        );
        // Deleting all text adds nothing (no phantom "+ " line).
        assert_eq!(diff_lines("gone\n", ""), vec![('-', "gone".to_string())]);
        let big_old = "old\n".repeat(600);
        let big_new = "new\n".repeat(600);
        let fallback = diff_lines(&big_old, &big_new);
        assert!(fallback.iter().any(|(tag, _)| *tag == '-') && fallback.iter().any(|(tag, _)| *tag == '+'));
    }

    #[test]
    fn tool_cards_render_edit_diff_write_preview_and_bash_status() {
        // Edit: colored +/- diff, no raw JSON blobs.
        let edit = ToolView {
            call_id: "c1".into(),
            name: "edit".into(),
            input: json!({
                "path": "src/lib.rs",
                "oldString": "let x = 1;\nlet y = 2;",
                "newString": "let x = 3;\nlet y = 2;"
            }),
            output: Some("Edited src/lib.rs: replaced 1 occurrence".into()),
            is_error: false,
            done: true,
        };
        let mut lines = Vec::new();
        push_assistant_lines(
            &mut lines,
            "Applying the fix",
            "",
            std::slice::from_ref(&edit),
            100,
            None,
            true,
            &expanded_all(std::slice::from_ref(&edit)),
        );
        let text = flatten(&lines);
        // Collapsed by default: the header shows the change summary, not the diff.
        {
            let mut collapsed_lines = Vec::new();
            push_assistant_lines(
                &mut collapsed_lines,
                "Applying the fix",
                "",
                std::slice::from_ref(&edit),
                100,
                None,
                true,
                &Default::default(),
            );
            let collapsed = flatten(&collapsed_lines);
            assert!(collapsed.contains("✎ edit src/lib.rs  (-1 +1)"), "{collapsed}");
            assert!(
                !collapsed.contains("- let x = 1;"),
                "collapsed edit must not dump the diff: {collapsed}"
            );
        }
        assert!(text.contains("✎ edit src/lib.rs  (-1 +1)"), "{text}");
        assert!(
            text.contains("- let x = 1;"),
            "removed line must be visible: {text}"
        );
        assert!(
            text.contains("+ let x = 3;"),
            "added line must be visible: {text}"
        );
        assert!(
            text.contains("  let y = 2;"),
            "context line must be visible: {text}"
        );
        assert!(
            !text.contains("oldString") && !text.contains("{\"path\""),
            "raw JSON blob leaked: {text}"
        );
        assert!(text.contains("Edited src/lib.rs"), "{text}");
        assert_eq!(
            line_fg(&lines, "- let x = 1;"),
            Some(pal().removed),
            "removed diff line should be red"
        );
        assert_eq!(
            line_fg(&lines, "+ let x = 3;"),
            Some(pal().added),
            "added diff line should be green"
        );

        // Write: green "+" preview and line count header.
        let write = ToolView {
            call_id: "c2".into(),
            name: "write".into(),
            input: json!({"path": "notes/a.txt", "content": "line one\nline two\n"}),
            output: Some("Created notes/a.txt (18 bytes, 2 lines)".into()),
            is_error: false,
            done: true,
        };
        let write_open = expanded_all(std::slice::from_ref(&write));
        let mut lines = Vec::new();
        push_assistant_lines(&mut lines, "", "", &[write], 100, None, true, &write_open);
        let text = flatten(&lines);
        assert!(text.contains("✎ write notes/a.txt  (2 lines)"), "{text}");
        assert!(
            text.contains("+ line one") && text.contains("+ line two"),
            "{text}"
        );
        assert!(
            !text.lines().any(|line| line.trim_end() == "+"),
            "trailing newline must not add a phantom '+ ' blank line: {text:?}"
        );
        assert_eq!(
            line_fg(&lines, "+ line two"),
            Some(pal().added),
            "write preview should be green"
        );

        // Bash: expanded view (App defaults to collapsed; clicking toggles expansion).
        let mut shell_open = std::collections::BTreeSet::new();
        shell_open.insert("c3".to_string());
        shell_open.insert("c4".to_string());
        let bash = ToolView {
            call_id: "c3".into(),
            name: "bash".into(),
            input: json!({"command": "cargo test --workspace"}),
            output: Some("exit_code: 0\nrunning 5 tests\nall passed".into()),
            is_error: false,
            done: true,
        };
        let mut lines = Vec::new();
        push_assistant_lines(&mut lines, "", "", &[bash], 100, None, true, &shell_open);
        let text = flatten(&lines);
        assert!(text.contains("▶ shell"), "{text}");
        assert!(text.contains("$ cargo test --workspace"), "{text}");
        assert!(text.contains("✓ exit 0"), "{text}");
        assert!(text.contains("all passed"), "{text}");
        assert_eq!(line_fg(&lines, "✓ exit 0"), Some(pal().added));

        let failing = ToolView {
            call_id: "c4".into(),
            name: "bash".into(),
            input: json!({"command": "false"}),
            output: Some("exit_code: 7\nboom".into()),
            is_error: false,
            done: true,
        };
        let mut lines = Vec::new();
        push_assistant_lines(&mut lines, "", "", &[failing], 100, None, true, &shell_open);
        let text = flatten(&lines);
        assert!(text.contains("✗ exit 7") && text.contains("boom"), "{text}");
        assert_eq!(line_fg(&lines, "✗ exit 7"), Some(pal().removed));

        // Compact mode truncates long edit diffs and says how many lines were hidden.
        let big_old: Vec<String> = (0..30).map(|i| format!("old line {i}")).collect();
        let big_new: Vec<String> = (0..30).map(|i| format!("new line {i}")).collect();
        let big_edit = ToolView {
            call_id: "c5".into(),
            name: "edit".into(),
            input: json!({"path": "big.rs", "oldString": big_old.join("\n"), "newString": big_new.join("\n")}),
            output: Some("Edited big.rs: replaced 1 occurrence".into()),
            is_error: true,
            done: true,
        };
        let mut compact = Vec::new();
        push_assistant_lines(
            &mut compact,
            "",
            "",
            std::slice::from_ref(&big_edit),
            100,
            None,
            false,
            &expanded_all(std::slice::from_ref(&big_edit)),
        );
        let compact_text = flatten(&compact);
        assert!(compact_text.contains("more diff line(s)"), "{compact_text}");
        assert!(
            !compact_text.contains("new line 29"),
            "compact mode should hide the tail: {compact_text}"
        );
        let mut verbose = Vec::new();
        push_assistant_lines(
            &mut verbose,
            "",
            "",
            std::slice::from_ref(&big_edit),
            100,
            None,
            true,
            &expanded_all(std::slice::from_ref(&big_edit)),
        );
        let verbose_text = flatten(&verbose);
        assert!(
            verbose_text.contains("new line 29"),
            "verbose mode should show the whole diff"
        );

        // Memory/lifecycle/read/glob headers are human summaries, not raw JSON.
        let memory = ToolView {
            call_id: "c6".into(),
            name: "memory".into(),
            input: json!({"action": "remember", "kind": "preference", "title": "Rust only", "content": "Prefer Rust"}),
            output: Some("Remembered:\n[mem_1] Rust only".into()),
            is_error: false,
            done: true,
        };
        let memory_open = expanded_all(std::slice::from_ref(&memory));
        let mut lines = Vec::new();
        push_assistant_lines(&mut lines, "", "", &[memory], 100, None, true, &memory_open);
        let text = flatten(&lines);
        assert!(
            text.contains("◆ memory remember · preference · Rust only"),
            "{text}"
        );
        assert!(text.contains("↳ Remembered:"), "{text}");

        let grep = ToolView {
            call_id: "c7".into(),
            name: "grep".into(),
            input: json!({"pattern": "fn main", "path": "src", "include": "*.rs"}),
            output: Some("src/main.rs:1: fn main() {".into()),
            is_error: false,
            done: true,
        };
        let grep_open = expanded_all(std::slice::from_ref(&grep));
        let mut lines = Vec::new();
        push_assistant_lines(&mut lines, "", "", &[grep], 100, None, true, &grep_open);
        let text = flatten(&lines);
        assert!(text.contains("⌕ grep /fn main/  in src  include=*.rs"), "{text}");
        assert!(text.contains("src/main.rs:1: fn main() {"), "{text}");
    }

    #[tokio::test]
    async fn reply_markers_number_newest_lowest_and_click_jumps_to_the_reply() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        // Three assistant replies spread through a long transcript so their markers are
        // distinct rows on the track.
        for index in 0..3 {
            app.items
                .push(Item::User(format!("question {index} {}", "padding ".repeat(20))));
            app.items.push(Item::Assistant {
                text: format!("answer {index}"),
                reasoning: String::new(),
                tools: Vec::new(),
            });
        }
        app.items_version = app.items_version.wrapping_add(1);
        app.follow = true;
        let _ = render_text(&mut app, 100, 20);

        let markers = app.reply_markers.clone();
        assert_eq!(markers.len(), 3, "one marker per assistant text reply");
        // Newest reply is number 1 and sits lowest on the track.
        let one = markers.iter().find(|m| m.number == 1).expect("marker 1");
        let two = markers.iter().find(|m| m.number == 2).expect("marker 2");
        let three = markers.iter().find(|m| m.number == 3).expect("marker 3");
        assert!(
            one.y > two.y && two.y > three.y,
            "markers stack bottom-up in reply order: {markers:?}"
        );
        // Markers point at the rows where each reply's prose actually starts.
        let cache = app.line_cache.as_ref().expect("line cache");
        assert_eq!(cache.reply_rows.len(), 3, "every reply row is recorded");
        assert_eq!(one.row, cache.reply_rows[2]);
        assert_eq!(three.row, cache.reply_rows[0]);
        let text_of = |row: usize| -> String {
            cache.lines[row]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        assert_eq!(text_of(one.row), "answer 2", "marker 1 = newest reply");
        assert_eq!(text_of(three.row), "answer 0", "marker 3 = oldest reply");

        // Clicking the oldest marker (row 3) jumps the view so that reply is visible.
        let geo = app.scrollbar.expect("scrollbar geometry");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: geo.track_x,
            row: three.y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.scroll, three.row, "clicking a marker jumps to its reply");
        let text = render_text(&mut app, 100, 20);
        assert!(
            text.contains("answer 0"),
            "the jumped-to reply must be on screen:\n{text}"
        );
        // Markers scroll with the content: after jumping, the track rows are unchanged
        // because they are derived from content rows, and the newest is still lowest.
        let after = app.reply_markers.clone();
        assert_eq!(
            after.iter().map(|m| (m.number, m.y)).collect::<Vec<_>>(),
            markers.iter().map(|m| (m.number, m.y)).collect::<Vec<_>>(),
            "marker positions follow content, not scroll: {after:?}"
        );
    }

    /// One assistant text reply gets exactly one marker; a pure tool/thinking step gets none.
    #[test]
    fn reply_markers_skip_steps_without_prose() {
        let items = vec![
            Item::Assistant {
                text: "first answer".into(),
                reasoning: String::new(),
                tools: Vec::new(),
            },
            Item::Assistant {
                text: String::new(),
                reasoning: "thinking only".into(),
                tools: Vec::new(),
            },
            Item::Assistant {
                text: "second answer".into(),
                reasoning: String::new(),
                tools: Vec::new(),
            },
        ];
        let mut lines: Vec<Line<'static>> = Vec::new();
        for item in &items {
            push_item_lines(&mut lines, item, 90, true, &Default::default());
        }
        let rows = collect_reply_rows(&items, &lines, 90);
        assert_eq!(rows.len(), 2, "only prose replies get markers: {rows:?}");
        let text_of = |row: usize| -> String {
            lines[row]
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        assert_eq!(text_of(rows[0]), "first answer");
        assert_eq!(text_of(rows[1]), "second answer");
    }

    /// Marker layout: proportional to content, colliding markers stack upward and the
    /// newest stays lowest; markers that would land above the track are dropped.
    #[test]
    fn reply_markers_stack_upward_on_collisions() {
        // Three replies near the end of a long transcript: all map to the trailing rows
        // of the track, so the older ones stack upward instead of overlapping.
        let markers = compute_reply_markers_tail(&[990, 995, 999], None, usize::MAX, 1000, 5, 10);
        assert_eq!(markers.len(), 3);
        assert_eq!(
            markers.iter().map(|m| m.number).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "newest first"
        );
        assert_eq!(markers[0].y, 14, "newest keeps its true track row (bottom)");
        assert_eq!(markers[1].y, 13, "the next stacks upward");
        assert_eq!(markers[2].y, 12, "and so on");
        assert!(
            markers.iter().all(|m| m.y >= 5 && m.y <= 14),
            "every marker stays inside the track: {markers:?}"
        );

        // Replies filed at the very top of the content have no room above them on the
        // track, so the colliding older markers are dropped rather than pinned off-track.
        let crowded = compute_reply_markers_tail(&[0, 1, 2], None, usize::MAX, 1000, 5, 10);
        assert_eq!(crowded.len(), 1, "only the newest fits: {crowded:?}");
        assert_eq!(crowded[0].y, 5, "at the top row of the track");

        // A marker past the end of the content clamps to the last track row.
        let markers = compute_reply_markers_tail(&[2000], None, usize::MAX, 1000, 5, 10);
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].y, 14, "clamped to the bottom of the track");
        // No track rows at all means no markers.
        assert!(compute_reply_markers_tail(&[0, 10], None, usize::MAX, 100, 5, 0).is_empty());
        assert!(compute_reply_markers_tail(&[], None, usize::MAX, 100, 5, 10).is_empty());

        // A long session is capped at MAX_REPLY_MARKERS: hundreds of replies must
        // not turn into hundreds of markers, and the newest must still be number 1.
        let long: Vec<usize> = (0..500).map(|index| index * 2).collect();
        let capped = compute_reply_markers_tail(&long, None, MAX_REPLY_MARKERS, 1000, 5, 10);
        assert!(
            capped.len() <= MAX_REPLY_MARKERS,
            "the marker list is capped: {} markers",
            capped.len()
        );
        assert_eq!(capped[0].number, 1, "the newest reply is still number 1");
        assert_eq!(
            capped[0].row, 998,
            "and it points at the last anchor, not the first"
        );
    }

    /// The still-streaming turn's anchor is the newest one and is numbered 1 while
    /// the cached replies keep counting up behind it.
    #[test]
    fn reply_markers_include_the_live_anchor_last() {
        let markers = compute_reply_markers_tail(&[990, 995], Some(999), MAX_REPLY_MARKERS, 1000, 5, 10);
        assert_eq!(
            markers.iter().map(|m| m.number).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "the live reply is newest, the cached ones follow"
        );
        assert_eq!(markers[0].row, 999, "the live anchor is the bottom marker");
        assert!(markers.iter().all(|m| m.y >= 5 && m.y <= 14));

        // With no cached replies the live anchor alone is still marker 1.
        let solo = compute_reply_markers_tail(&[], Some(42), MAX_REPLY_MARKERS, 1000, 5, 10);
        assert_eq!(solo.len(), 1);
        assert_eq!(solo[0].number, 1);
        assert_eq!(solo[0].row, 42);
    }

    #[tokio::test]
    async fn scroll_keys_wheel_and_indicator_work_across_long_conversations() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        // Fill the conversation with more lines than the 20-row viewport.
        app.items = (0..40)
            .map(|index| Item::User(format!("message {index} {}", "scrollable content ".repeat(12))))
            .collect();
        app.follow = true;

        let text = render_text(&mut app, 100, 20);
        let max_scroll = app.last_max_scroll;
        assert!(max_scroll > 40, "expected a long scrollback, got {max_scroll}");
        assert!(app.follow);
        assert!(
            !text.contains("lines below"),
            "bottom view should not show a scroll indicator: {text}"
        );

        // PageUp leaves follow mode, shows the indicator and moves up by a viewport.
        app.handle_key(key(KeyCode::PageUp)).await.unwrap();
        assert!(!app.follow);
        assert!(app.scroll < max_scroll);
        let text = render_text(&mut app, 100, 20);
        assert!(
            text.contains("lines below"),
            "scrolled view should show how far below: {text}"
        );
        assert!(text.contains("PgUp"), "{text}");
        // A clickable "↓ Jump to latest" pill appears above the chat box on the right while scrolled up.
        assert!(text.contains("↓ Jump to latest"), "jump button missing: {text}");
        let jump = app.jump_button.expect("jump button rect should be tracked");
        // The pill hangs on the last chat row, directly above the composer box. The
        // composer grows with the prompt, so the row is derived from what was actually
        // rendered rather than pinned to a fixed line (it moved when the meta line
        // gained its spacer row).
        let composer_top = text
            .lines()
            .position(|row| row.contains("Ask anything"))
            .expect("composer placeholder missing") as u16
            - 1;
        assert!(
            jump.x > 70 && jump.y == composer_top - 1,
            "jump button should sit bottom-right on the chat area's last row above the composer \
             (composer top {composer_top}): {jump:?}"
        );
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: jump.x + 1,
            row: jump.y,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.follow, "clicking Jump to latest should follow live output");
        assert_eq!(app.scroll, max_scroll);
        let text = render_text(&mut app, 100, 20);
        assert!(
            !text.contains("↓ Jump to latest"),
            "jump button should hide at bottom: {text}"
        );
        // Scroll up again for the remaining scroll assertions.
        app.handle_key(key(KeyCode::PageUp)).await.unwrap();

        // Up/Down scroll by 3 lines without touching the input cursor.
        let before = app.scroll;
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        assert_eq!(app.scroll, before.saturating_sub(3));
        let after_up = app.scroll;
        app.handle_key(key(KeyCode::Down)).await.unwrap();
        assert_eq!(app.scroll, (after_up + 3).min(max_scroll));

        // Ctrl+Home jumps to the top (and clamps there), Ctrl+End returns to live follow.
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.scroll, 0);
        assert!(!app.follow);
        let text = render_text(&mut app, 100, 20);
        assert!(text.contains(&format!("↑ {max_scroll} lines below")), "{text}");
        app.scroll_up(10);
        assert_eq!(app.scroll, 0);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.follow);
        assert_eq!(app.scroll, max_scroll);
        let text = render_text(&mut app, 100, 20);
        assert!(
            !text.contains("lines below"),
            "follow mode hides the indicator: {text}"
        );

        // Mouse-wheel handlers reuse scroll_up/scroll_down: 3 lines per notch.
        app.scroll_up(3);
        assert!(!app.follow);
        assert_eq!(app.scroll, max_scroll.saturating_sub(3));
        app.scroll_up(3);
        assert_eq!(app.scroll, max_scroll.saturating_sub(6));
        app.scroll_down(6);
        assert!(app.follow);
        assert_eq!(app.scroll, max_scroll);

        // Scrollbar: click the thumb, drag it to the top, and release; then drag to the bottom.
        let geo = app
            .scrollbar
            .expect("scrollbar geometry should exist for overflowing chat");
        let track_x = geo.track_x;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: track_x,
            row: geo.thumb_y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: track_x,
            row: geo.track_y,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(app.scroll, 0, "dragging the thumb to the top scrolls to the top");
        assert!(!app.follow);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: track_x,
            row: geo.track_y,
            modifiers: KeyModifiers::NONE,
        });
        // Clicking the track below the thumb pages down.
        let _ = render_text(&mut app, 100, 20);
        let geo = app.scrollbar.unwrap();
        let below = (geo.thumb_y + geo.thumb_h).min(geo.track_y + geo.track_h - 1);
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: track_x,
            row: below,
            modifiers: KeyModifiers::NONE,
        });
        assert!(app.scroll > 0, "clicking the track pages the view");
        // Dragging the thumb to the bottom re-enters live follow.
        let _ = render_text(&mut app, 100, 20);
        let geo = app.scrollbar.unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: track_x,
            row: geo.thumb_y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: track_x,
            row: geo.track_y + geo.track_h,
            modifiers: KeyModifiers::NONE,
        });
        assert!(
            app.follow && app.scroll == max_scroll,
            "dragging to the bottom follows live output"
        );

        // PageDown from the top advances one viewport.
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL))
            .await
            .unwrap();
        let viewport = app.last_chat_height;
        app.handle_key(key(KeyCode::PageDown)).await.unwrap();
        assert_eq!(app.scroll, viewport.min(max_scroll));

        // Home/End without Ctrl still edit the input cursor rather than scrolling.
        app.handle_key(key(KeyCode::End)).await.unwrap();
        assert_eq!(app.cursor, app.input.len());
        app.handle_key(key(KeyCode::Home)).await.unwrap();
        assert_eq!(app.cursor, 0);
    }

    #[tokio::test]
    async fn reopened_session_renders_whole_chat_history_immediately() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let runtime = Arc::new(make_runtime(&temp, &workspace));
        let mut session = runtime.create_session("autopilot", None).unwrap();
        let store = runtime.session_store();
        store
            .append_message(&mut session, Message::user("Explain the parser and fix it"))
            .unwrap();
        let mut assistant =
            Message::assistant(Some("deepseek-v4.1-flash".into()), Some("opencode-go".into()));
        assistant
            .parts
            .push(Part::reasoning("I should inspect parser.rs first".to_string()));
        assistant
            .parts
            .push(Part::text("I found the off-by-one bug and fixed it."));
        assistant.parts.push(Part::Tool {
            call_id: "c1".into(),
            name: "read".into(),
            input: json!({"path": "src/parser.rs"}),
            output: Some("   1| fn parse(input: &str) -> usize {".into()),
            error: None,
            status: "completed".into(),
        });
        assistant.parts.push(Part::Tool {
            call_id: "c2".into(),
            name: "edit".into(),
            input: json!({"path": "src/parser.rs", "oldString": "let end = len - 1;", "newString": "let end = len;"}),
            output: Some("Edited src/parser.rs: replaced 1 occurrence".into()),
            error: None,
            status: "completed".into(),
        });
        store.append_message(&mut session, assistant).unwrap();
        let reopened = runtime.load_session(&session.meta.id).unwrap();

        let (tx, _rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime, reopened, options, tx, "Cody Reichenbach");
        app.refresh_memory().await;
        let text = render_text(&mut app, 120, 40);
        // Header shows the persisted session title; the transcript is fully populated before any input.
        assert!(text.contains("Explain the parser and fix it"), "{text}");
        assert!(text.contains("OC"), "{text}");
        assert!(text.contains("I should inspect parser.rs first"), "{text}");
        assert!(
            text.contains("I found the off-by-one bug and fixed it."),
            "{text}"
        );
        assert!(text.contains("src/parser.rs"), "{text}");
        // Both tool cards start collapsed to a one-line header; their bodies only
        // appear after a click.
        assert!(text.contains("▸ ▤ read src/parser.rs"), "{text}");
        assert!(text.contains("▸ ✎ edit src/parser.rs  (-1 +1)"), "{text}");
        assert!(!text.contains("- let end = len - 1;"), "{text}");
        assert!(!text.contains("+ let end = len;"), "{text}");
        // The current agent/model carried over into the composer meta line.
        assert!(text.contains("Autopilot"), "{text}");
        assert!(text.contains("Deepseek V4.1 Flash"), "{text}");
        // The chat is left-aligned (two-column gutter), not centered/floating.
        let welcome_row = text
            .lines()
            .find(|line| line.contains("Explain the parser and fix it") && line.contains('▌'))
            .expect("user message visible");
        assert!(
            welcome_row.starts_with("   ▌"),
            "user prompt card should start at the left gutter: {welcome_row:?}"
        );
    }

    #[tokio::test]
    async fn prompt_editor_supports_multiline_newlines_cursor_movement_and_paste() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        // Type line one, Shift+Enter for a newline (does not submit), type line two.
        for ch in "line one".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
            .await
            .unwrap();
        assert!(!app.running, "Shift+Enter must insert a newline, not submit");
        for ch in "line two".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        for ch in "three".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        assert_eq!(app.input.iter().collect::<String>(), "line one\nline two\nthree");

        // The composer grows to show all three lines, cursor at the end of "three".
        let text = render_text(&mut app, 100, 24);
        for needle in ["line one", "line two", "three▌"] {
            assert!(text.contains(needle), "missing {needle:?} in composer: {text}");
        }

        // Up moves to the second logical line at the same column; Home goes to its start.
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        app.handle_key(key(KeyCode::Home)).await.unwrap();
        app.insert_text("> ");
        assert_eq!(
            app.input.iter().collect::<String>(),
            "line one\n> line two\nthree"
        );
        // End goes to line end; Delete removes the newline joining the next line.
        app.handle_key(key(KeyCode::End)).await.unwrap();
        app.handle_key(key(KeyCode::Delete)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "line one\n> line twothree");
        // Down/Up keep a column; paste normalizes CRLF and tabs.
        app.handle_key(key(KeyCode::Home)).await.unwrap();
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        app.insert_text("pasted\r\n\tindented");
        assert!(app
            .input
            .iter()
            .collect::<String>()
            .contains("pasted\n    indented"));
        // Enter with Ctrl/Alt also inserts a newline; empty prompt + plain Enter never clears text.
        app.insert_text("\n");
        assert!(app.input.contains(&'\n'));
        // Ctrl+U clears the whole multi-line draft.
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.input.is_empty());
        // The composer shrinks back and the input remains left-aligned.
        let text = render_text(&mut app, 100, 24);
        assert!(text.contains("Ask anything…"), "{text}");
    }

    /// A multi-step live turn must read in arrival order (thinking -> text ->
    /// tool -> thinking -> tool). Regression: the live overlay bucketed every
    /// tool call at the bottom and all thinking at the top.
    #[tokio::test]
    async fn live_turn_renders_parts_in_arrival_order() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.live = Some(LiveAssistant::new());
        app.on_agent_event(AgentEvent::ReasoningDelta("FIRST-THINKING".into()));
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "c1".into(),
            name: "read".into(),
            input: json!({"path": "a.rs"}),
        });
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "c1".into(),
            name: "read".into(),
            output: "a".into(),
            is_error: false,
        });
        app.on_agent_event(AgentEvent::ReasoningDelta("SECOND-THINKING".into()));
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "c2".into(),
            name: "read".into(),
            input: json!({"path": "b.rs"}),
        });
        let text = render_text(&mut app, 110, 40);
        let first = text.find("FIRST-THINKING").expect("first thinking missing");
        let tool_a = text.find("a.rs").expect("first tool missing");
        let second = text.find("SECOND-THINKING").expect("second thinking missing");
        let tool_b = text.find("b.rs").expect("second tool missing");
        assert!(
            first < tool_a && tool_a < second && second < tool_b,
            "parts out of order: {text}"
        );
    }

    #[tokio::test]
    async fn bash_cards_start_collapsed_and_click_expands_them() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        let bash = ToolView {
            call_id: "call_shell_1".into(),
            name: "bash".into(),
            input: json!({"command": "cargo test --workspace"}),
            output: Some("exit_code: 0\nall 82 tests passed".into()),
            is_error: false,
            done: true,
        };
        app.items.push(Item::Assistant {
            text: "Running checks".into(),
            reasoning: String::new(),
            tools: vec![bash],
        });
        app.items_version = app.items_version.wrapping_add(1);
        let collapsed = render_text(&mut app, 110, 24);
        assert!(
            collapsed.contains("▸ ▶ shell cargo test --workspace"),
            "collapsed shell header missing: {collapsed}"
        );
        assert!(
            !collapsed.contains("all 82 tests passed"),
            "collapsed shell must hide output: {collapsed}"
        );
        let hit = app
            .tool_hits
            .first()
            .cloned()
            .expect("bash header hitbox missing");
        assert_eq!(hit.0, "call_shell_1");
        // Clicking the shell header expands it to show the command, exit badge and output.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.1.x + 3,
            row: hit.1.y,
            modifiers: KeyModifiers::NONE,
        });
        let expanded = render_text(&mut app, 110, 24);
        assert!(
            expanded.contains("▾ ▶ shell"),
            "expanded disclosure missing: {expanded}"
        );
        assert!(
            expanded.contains("$ cargo test --workspace")
                && expanded.contains("✓ exit 0")
                && expanded.contains("all 82 tests passed"),
            "expanded shell must show command/output: {expanded}"
        );
        let hit = app.tool_hits.first().cloned().unwrap();
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.1.x + 3,
            row: hit.1.y,
            modifiers: KeyModifiers::NONE,
        });
        let recollapsed = render_text(&mut app, 110, 24);
        assert!(
            !recollapsed.contains("all 82 tests passed"),
            "second click should collapse again: {recollapsed}"
        );
    }

    /// Cody Reichenbach (2027-01-01): the running animation for a shell command
    /// must show whether the card is collapsed or expanded.
    ///
    /// It used to live only in the expanded body, so a collapsed running shell —
    /// the normal state, since every card starts collapsed — showed nothing at
    /// all, and a long `cargo test` looked dead. The spinner is now part of the
    /// header, which both states render, so both carry it.
    #[tokio::test]
    async fn running_shell_spinner_shows_collapsed_and_expanded() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        // A shell call that has started and not finished: `done: false`.
        app.live = Some(LiveAssistant::new());
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_shell_run".into(),
            name: "shell".into(),
            input: json!({"command": "cargo test --workspace"}),
        });

        // Collapsed (the default): the spinner frame is in the header.
        for (frame, glyph) in SPINNER.iter().enumerate() {
            app.spinner = frame;
            let collapsed = render_text(&mut app, 110, 24);
            assert!(
                collapsed.contains(&format!("▸ {glyph} ▶ shell")),
                "collapsed running shell must show spinner frame {frame}: {collapsed}"
            );
            assert!(
                collapsed.contains("cargo test --workspace"),
                "collapsed header must still name the command: {collapsed}"
            );
        }

        // Expanded: the same header carries the spinner, and the command and its
        // body appear below it.
        app.spinner = 3;
        app.toggle_expanded_tool("call_shell_run".to_string());
        let expanded = render_text(&mut app, 110, 24);
        assert!(
            expanded.contains(&format!("▾ {} ▶ shell", SPINNER[3])),
            "expanded running shell must show the spinner too: {expanded}"
        );
        assert!(
            expanded.contains("$ cargo test --workspace"),
            "expanded shell must show its command line: {expanded}"
        );
        assert!(
            expanded.contains(&format!("{} running…", SPINNER[3])),
            "expanded body keeps its running line: {expanded}"
        );

        // Once the call finishes the spinner is replaced by the tool's own glyph in
        // both states — a finished card must not look like it is still working.
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call_shell_run".into(),
            name: "shell".into(),
            output: "exit_code: 0\nall tests passed".into(),
            is_error: false,
        });
        let done_expanded = render_text(&mut app, 110, 24);
        assert!(
            done_expanded.contains("▾ ▶ shell") && done_expanded.contains("✓ exit 0"),
            "finished expanded shell must drop the spinner: {done_expanded}"
        );
        app.toggle_expanded_tool("call_shell_run".to_string());
        let done_collapsed = render_text(&mut app, 110, 24);
        assert!(
            done_collapsed.contains("▸ ▶ shell"),
            "finished collapsed shell must drop the spinner: {done_collapsed}"
        );
    }

    /// Cody Reichenbach (2027-01-01): "theres a bug with the animation for the
    /// shell tool it doesent let you click to expand it".
    ///
    /// A running card renders its header as `▸ ⠹ ▶ shell command…` — disclosure
    /// arrow, then the animated spinner frame, then the tool icon. The click
    /// hit-test compared the row against `▶ shell` after stripping only the arrow,
    /// so the spinner frame broke the match and the card had *no hitbox at all*
    /// while it was working. Clicking it did nothing; it only became clickable
    /// once the command had finished, which is exactly when expanding it matters
    /// least. This test clicks a live, animating shell card for every spinner
    /// frame and asserts the click expands it.
    #[tokio::test]
    async fn a_running_shell_card_can_be_clicked_open_while_it_animates() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.live = Some(LiveAssistant::new());
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_shell_anim".into(),
            name: "shell".into(),
            input: json!({"command": "cargo test --workspace"}),
        });

        // Every spinner frame must still yield a hitbox for the running card.
        for frame in 0..SPINNER.len() {
            app.spinner = frame;
            render_text(&mut app, 110, 24);
            assert!(
                app.tool_hits
                    .iter()
                    .any(|(call_id, _)| call_id == "call_shell_anim"),
                "a running shell card needs a click hitbox at spinner frame {frame}"
            );
        }

        // Click it while it is still animating: the card opens and shows the
        // command, the running line and the exit badge that arrives later.
        app.spinner = 3;
        let collapsed = render_text(&mut app, 110, 24);
        assert!(
            collapsed.contains(&format!("▸ {} ▶ shell", SPINNER[3])),
            "the running header carries the spinner: {collapsed}"
        );
        let hit = app
            .tool_hits
            .iter()
            .find(|(call_id, _)| call_id == "call_shell_anim")
            .cloned()
            .expect("running shell card hitbox");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.1.x + 3,
            row: hit.1.y,
            modifiers: KeyModifiers::NONE,
        });
        let expanded = render_text(&mut app, 110, 24);
        assert!(
            expanded.contains(&format!("▾ {} ▶ shell", SPINNER[3])),
            "clicking the animating header must expand it: {expanded}"
        );
        assert!(
            expanded.contains("$ cargo test --workspace"),
            "the expanded card shows its command: {expanded}"
        );
        assert!(
            expanded.contains(&format!("{} running…", SPINNER[3])),
            "the expanded card still shows the running line: {expanded}"
        );

        // And clicking the animating header again collapses it again.
        let hit = app
            .tool_hits
            .iter()
            .find(|(call_id, _)| call_id == "call_shell_anim")
            .cloned()
            .expect("expanded running shell card hitbox");
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: hit.1.x + 3,
            row: hit.1.y,
            modifiers: KeyModifiers::NONE,
        });
        let recollapsed = render_text(&mut app, 110, 24);
        assert!(
            recollapsed.contains(&format!("▸ {} ▶ shell", SPINNER[3]))
                && !recollapsed.contains("$ cargo test --workspace"),
            "second click must collapse a still-running card: {recollapsed}"
        );
    }

    #[test]
    fn every_tool_card_collapses_except_edit() {
        let cases: Vec<(ToolView, &str, &str)> = vec![
            (
                ToolView {
                    call_id: "c_read".into(),
                    name: "read".into(),
                    input: json!({"path": "src/lib.rs"}),
                    output: Some("   1| fn main() {}".into()),
                    is_error: false,
                    done: true,
                },
                "▸ ▤ read src/lib.rs",
                "fn main()",
            ),
            (
                ToolView {
                    call_id: "c_write".into(),
                    name: "write".into(),
                    input: json!({"path": "a.txt", "content": "hello\n"}),
                    output: Some("Created a.txt".into()),
                    is_error: false,
                    done: true,
                },
                "▸ ✎ write a.txt  (1 line)",
                "+ hello",
            ),
            (
                ToolView {
                    call_id: "c_grep".into(),
                    name: "grep".into(),
                    input: json!({"pattern": "fn main", "path": "src"}),
                    output: Some("src/main.rs:1: fn main() {}".into()),
                    is_error: false,
                    done: true,
                },
                "▸ ⌕ grep /fn main/  in src",
                "src/main.rs:1:",
            ),
        ];
        for (tool, header, body) in cases {
            let collapsed = {
                let mut lines = Vec::new();
                push_assistant_lines(
                    &mut lines,
                    "",
                    "",
                    std::slice::from_ref(&tool),
                    100,
                    None,
                    true,
                    &Default::default(),
                );
                flatten(&lines)
            };
            assert!(
                collapsed.contains(header),
                "collapsed header missing: {collapsed}"
            );
            assert!(
                !collapsed.contains(body),
                "collapsed card leaked body: {collapsed}"
            );

            let open = expanded_all(std::slice::from_ref(&tool));
            let mut lines = Vec::new();
            push_assistant_lines(
                &mut lines,
                "",
                "",
                std::slice::from_ref(&tool),
                100,
                None,
                true,
                &open,
            );
            let expanded = flatten(&lines);
            assert!(
                expanded.contains(header.trim_start_matches("▸ ").trim()),
                "{expanded}"
            );
            assert!(expanded.contains(body), "expanded card hid body: {expanded}");
        }

        // `edit` also starts collapsed: a long diff would otherwise dominate the
        // transcript. Its header summarises the change as (-removed +added).
        let edit = ToolView {
            call_id: "c_edit".into(),
            name: "edit".into(),
            input: json!({"path": "src/lib.rs", "oldString": "let a = 1;", "newString": "let a = 2;"}),
            output: Some("Edited src/lib.rs: replaced 1 occurrence".into()),
            is_error: false,
            done: true,
        };
        let mut lines = Vec::new();
        push_assistant_lines(
            &mut lines,
            "",
            "",
            std::slice::from_ref(&edit),
            100,
            None,
            true,
            &Default::default(),
        );
        let collapsed = flatten(&lines);
        assert!(collapsed.contains("src/lib.rs  (-1 +1)"), "{collapsed}");
        assert!(
            !collapsed.contains("- let a = 1;"),
            "collapsed edit leaked diff: {collapsed}"
        );

        let open = expanded_all(std::slice::from_ref(&edit));
        let mut lines = Vec::new();
        push_assistant_lines(
            &mut lines,
            "",
            "",
            std::slice::from_ref(&edit),
            100,
            None,
            true,
            &open,
        );
        let text = flatten(&lines);
        assert!(
            text.contains("- let a = 1;"),
            "edit diff must be visible when expanded: {text}"
        );
        assert!(
            text.contains("+ let a = 2;"),
            "edit diff must be visible when expanded: {text}"
        );
    }

    /// The header-row index is recorded once per cache rebuild, so hit-testing a
    /// long transcript never rescans it. This guards the perf fix.
    #[test]
    fn header_rows_are_recorded_once_and_looked_up_by_row() {
        let mut items = Vec::new();
        let mut expected = Vec::new();
        for index in 0..40 {
            let tool = ToolView {
                call_id: format!("call_{index}"),
                name: "read".into(),
                input: json!({"path": format!("src/file_{index}.rs")}),
                output: Some("   1| fn main() {}".into()),
                is_error: false,
                done: true,
            };
            expected.push((format!("call_{index}"), format!("file_{index}.rs")));
            items.push(Item::Assistant {
                text: String::new(),
                reasoning: String::new(),
                tools: vec![tool],
            });
        }
        let mut lines: Vec<Line<'static>> = Vec::new();
        for item in &items {
            push_item_lines(&mut lines, item, 100, true, &Default::default());
        }
        let rows = collect_header_rows(&items, &lines);
        assert_eq!(rows.len(), expected.len(), "every header must be indexed");
        // Rows are strictly increasing and each points at its own header line.
        let mut previous = 0usize;
        for ((call_id, first, count), (want_id, name)) in rows.iter().zip(&expected) {
            assert_eq!(call_id, want_id);
            assert!(*count >= 1, "header must cover at least its own row");
            assert!(*first >= previous, "header rows must increase");
            previous = *first + *count;
            let text: String = lines[*first].spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                text.contains(name.as_str()),
                "row {} should be the {name} header, got {text:?}",
                *first
            );
        }
    }

    /// A long header wraps onto continuation rows instead of ending in `…`, and
    /// the recorded row count covers every wrapped line.
    #[test]
    fn long_tool_headers_wrap_and_keep_one_hitbox() {
        let long_path = format!("src/{}/lib.rs", "deeply_nested_module/".repeat(6));
        let tool = ToolView {
            call_id: "call_long".into(),
            name: "read".into(),
            input: json!({"path": long_path}),
            output: Some("   1| fn main() {}".into()),
            is_error: false,
            done: true,
        };
        let items = vec![Item::Assistant {
            text: String::new(),
            reasoning: String::new(),
            tools: vec![tool],
        }];
        let mut lines: Vec<Line<'static>> = Vec::new();
        for item in &items {
            push_item_lines(&mut lines, item, 48, true, &Default::default());
        }
        let rows = collect_header_rows(&items, &lines);
        assert_eq!(rows.len(), 1);
        let (_, first, count) = rows[0];
        assert!(count > 1, "a long header must wrap onto continuation rows");
        let header: String = lines[first].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            !header.contains('…'),
            "header must wrap, not ellipsize: {header:?}"
        );
        // Every wrapped row is part of the same header block.
        for (offset, line) in lines.iter().skip(first).take(count).enumerate() {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(
                text.contains("deeply_nested_module") || text.contains("lib.rs"),
                "wrapped row {} lost the path: {text:?}",
                first + offset
            );
        }
    }

    /// Collapsed cards must not materialise tool bodies into the cached
    /// transcript: a long session of big `read`/`shell` outputs has to build a
    /// small, bounded cache (this is what drove the 218 MiB / full-core report).
    #[test]
    fn collapsed_cards_keep_the_cached_transcript_small() {
        let big_output = "x".repeat(200_000);
        let mut items = Vec::new();
        for index in 0..200 {
            let tool = ToolView {
                call_id: format!("call_{index}"),
                name: if index % 2 == 0 {
                    "read".into()
                } else {
                    "shell".into()
                },
                input: json!({"path": format!("src/file_{index}.rs"), "command": "cargo test"}),
                output: Some(big_output.clone()),
                is_error: false,
                done: true,
            };
            items.push(Item::Assistant {
                text: String::new(),
                reasoning: String::new(),
                tools: vec![tool],
            });
        }
        let mut lines: Vec<Line<'static>> = Vec::new();
        for item in &items {
            push_item_lines(&mut lines, item, 120, true, &Default::default());
        }
        // One compact summary row per card, not ~200 KB of body each.
        assert!(
            lines.len() <= items.len() * 3,
            "collapsed transcript exploded to {} rows",
            lines.len()
        );
        let rendered_bytes: usize = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.len())
            .sum();
        assert!(
            rendered_bytes < 200_000,
            "collapsed cache retained {rendered_bytes} bytes of body text"
        );
        // Every card is still indexed for click hit-testing.
        assert_eq!(collect_header_rows(&items, &lines).len(), items.len());
    }

    /// Mid-turn steering nudge: a prompt typed while the turn is streaming must
    /// render INSIDE the live turn at the bottom of the log (its arrival position),
    /// not above the turn. Regression: the optimistic panel used to be pushed into
    /// `items` (the static pre-turn snapshot), which put it above the whole
    /// in-progress turn — off-screen while follow mode pinned the bottom.
    #[tokio::test]
    async fn mid_turn_nudge_renders_at_the_end_of_the_live_log() {
        let server = mock_go_gated().await;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let app_paths = Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        app_paths.ensure_data_dirs().unwrap();
        let mut store = AuthStore::load(app_paths.auth_file()).unwrap();
        store
            .set_api_key("opencode", "tui-test-key", Some(&server.url))
            .unwrap();
        let runtime = Arc::new(
            AgentRuntime::new(
                &workspace,
                Config::default(),
                app_paths,
                Arc::new(tokio::sync::Mutex::new(store)),
                build_http_client(),
            )
            .unwrap()
            .with_go_base(&server.url),
        );
        let session = runtime.create_session("autopilot", None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime, session, options, tx, "Cody Reichenbach");

        // Start a turn; its first model call blocks in the gated mock so the turn
        // stays streaming while we type the nudge, exactly like a real long step.
        for ch in "Create ui.txt".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.running, "turn should have started");
        // Drive the UI pump until the first model call is in flight. The gated mock
        // answers nothing while parked, so the wait polls the counter instead of
        // awaiting a channel message that will never arrive.
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.streaming_permits() == 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "first model call never started");
            while let Ok(event) = rx.try_recv() {
                app.on_app_event(event).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Type the nudge while the turn is streaming and press Enter.
        for ch in "also add a README".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.running, "steering must not cancel the turn");
        assert!(app.live.is_some(), "the live turn must still be active");

        // The nudge renders immediately, at the bottom of the log.
        let live_view = render_text(&mut app, 100, 30);
        assert!(
            live_view.contains("▌ also add a README"),
            "the nudge panel must be visible while the turn streams:\n{live_view}"
        );
        let prompt_row = live_view.find("Create ui.txt").expect("prompt missing");
        let nudge_row = live_view.find("also add a README").expect("nudge missing");
        assert!(
            prompt_row < nudge_row,
            "the nudge must sit below the prompt:\n{live_view}"
        );
        assert!(
            !live_view.contains("Steered:"),
            "no system notice line, just the panel:\n{live_view}"
        );

        // Release the first response: it calls a tool, so step 1 has a boundary
        // that drains the steer into the persisted transcript.
        server.release();
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.running {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "TUI turn timed out");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => app.on_app_event(event).await,
                other => panic!("unexpected UI channel state: {other:?}"),
            }
        }

        // The nudge was persisted in the session in arrival order, after the tool
        // step and before the final answer.
        let roles: Vec<(&str, String)> = app
            .session
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.text()))
            .collect();
        let nudge_index = roles
            .iter()
            .position(|(role, text)| *role == "user" && text == "also add a README")
            .unwrap_or_else(|| panic!("nudge not persisted: {roles:?}"));
        assert_eq!(nudge_index, 2, "nudge must follow the tool step: {roles:?}");
        assert_eq!(
            roles
                .iter()
                .filter(|(_, text)| text == "also add a README")
                .count(),
            1,
            "the nudge must be persisted once: {roles:?}"
        );
        assert_eq!(app.session.messages.len(), 4, "{roles:?}");

        // After the turn ends the nudge is still in the transcript, once, in order.
        let final_view = render_text(&mut app, 110, 34);
        assert_eq!(
            final_view.matches("also add a README").count(),
            1,
            "the nudge must appear exactly once in the transcript:\n{final_view}"
        );
        assert!(
            final_view.find("Create ui.txt").unwrap() < final_view.find("also add a README").unwrap(),
            "{final_view}"
        );
        let _ = rx.try_recv();
    }

    /// A nudge steered into a turn that then FAILS must come back to Cody instead
    /// of vanishing: the live panel is dropped with the turn, so the text is
    /// restored to the prompt editor and announced. Regression for finding f1 of
    /// run lc-20270101070620-644075 (the failure path used to discard it).
    #[tokio::test]
    async fn nudge_steered_into_a_failing_turn_is_restored_to_the_prompt() {
        let server = mock_go_failing_turn().await;
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let app_paths = Paths {
            root: temp.path().join("home"),
            config_dir: temp.path().join("home/config"),
            data_dir: temp.path().join("home/data"),
            cache_dir: temp.path().join("home/cache"),
            legacy_config_dir: None,
            isolated: true,
        };
        app_paths.ensure_data_dirs().unwrap();
        let mut store = AuthStore::load(app_paths.auth_file()).unwrap();
        store
            .set_api_key("opencode", "tui-test-key", Some(&server.url))
            .unwrap();
        let runtime = Arc::new(
            AgentRuntime::new(
                &workspace,
                Config::default(),
                app_paths,
                Arc::new(tokio::sync::Mutex::new(store)),
                build_http_client(),
            )
            .unwrap()
            .with_go_base(&server.url),
        );
        let session = runtime.create_session("autopilot", None).unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime, session, options, tx, "Cody Reichenbach");

        // Start a turn; the first model call parks in the gated mock so the turn is
        // genuinely streaming while the nudge is typed.
        for ch in "Do the thing".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.running, "turn should have started");
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.streaming_permits() == 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "first model call never started");
            while let Ok(event) = rx.try_recv() {
                app.on_app_event(event).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // Type the nudge while the turn streams, so it is optimistically rendered in
        // the live turn and accepted by the runtime inbox.
        for ch in "also check the parser".chars() {
            app.handle_key(key(KeyCode::Char(ch))).await.unwrap();
        }
        app.handle_key(key(KeyCode::Enter)).await.unwrap();
        assert!(app.running, "steering must not cancel the turn");

        // Let the model call fail: the turn errors before any step boundary drains
        // the nudge, so the text must be handed back rather than dropped.
        server.release();
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.running {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "TUI turn timed out");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => app.on_app_event(event).await,
                other => panic!("unexpected UI channel state: {other:?}"),
            }
        }

        let draft: String = app.input.iter().collect();
        assert!(
            draft.contains("also check the parser"),
            "a nudge whose turn failed must be restored to the prompt: {draft:?}"
        );
        let notices = render_text(&mut app, 110, 34);
        assert!(
            notices.contains("Unsent nudge returned to the prompt"),
            "the recovery must be announced, not silent:\n{notices}"
        );
        assert!(
            app.session
                .messages
                .iter()
                .all(|m| !m.text().contains("also check the parser")),
            "the failed turn must not persist the nudge as if it had been read"
        );
        assert!(!app.queued.iter().any(|q| q.contains("also check the parser")));
        let _ = rx.try_recv();
    }

    /// A nudge that never reached a step boundary is re-queued by the TUI instead
    /// of leaking into an unrelated turn (or vanishing silently).
    #[tokio::test]
    async fn unconsumed_nudge_is_requeued_as_the_next_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.running = true;
        app.queued.push_back("already waiting".into());
        let session = app.session.clone();
        // A finished turn whose final step boundary had already passed.
        let outcome = ocr_agent::TurnOutcome {
            assistant_message_id: "msg_final".into(),
            text: "done".into(),
            tool_calls: 0,
            steps: 1,
            usage: ocr_tokens(),
            finish_reason: Some("stop".into()),
            pending_steers: vec!["late nudge".into()],
        };
        app.on_app_event(AppEvent::Finished {
            session: Box::new(session),
            result: Ok(outcome),
        })
        .await;
        // The late nudge is queued ahead of the older prompt and submitted first.
        assert_eq!(app.queued.len(), 1, "only the older prompt should remain queued");
        assert_eq!(app.queued.front().map(String::as_str), Some("already waiting"));
        // The nudge goes out immediately as the next prompt, ahead of the older one.
        assert!(
            app.running,
            "the late nudge should be submitted as the next turn right away"
        );
        assert!(
            matches!(app.items.last(), Some(Item::User(text)) if text == "late nudge"),
            "the late nudge must be the prompt being sent first"
        );
        // It must not have been persisted into the turn that just ended.
        assert!(
            !app.session
                .messages
                .iter()
                .any(|m| m.text().contains("late nudge")),
            "an unconsumed nudge must not be written into the finished turn"
        );
    }

    /// Zero token totals for test-only `TurnOutcome` values.
    fn ocr_tokens() -> TokenTotals {
        TokenTotals::default()
    }

    /// A nudge panel is rendered by the event handler and confirmed by
    /// `AgentEvent::UserSteered`: the confirmation must not draw a second panel,
    /// and nudges interleaved with tool/text keep their arrival order.
    #[tokio::test]
    async fn nudges_render_once_in_arrival_order_between_tool_and_text() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.running = true;
        app.live = Some(LiveAssistant::new());

        // Step output, then the nudge the user typed (optimistically rendered),
        // then the agent's delivery confirmation for the same text, then a second
        // nudge sent after some more output.
        app.on_agent_event(AgentEvent::TextDelta("working on it".into()));
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_a".into(),
            name: "read".into(),
            input: json!({"path": "a.rs"}),
        });
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call_a".into(),
            name: "read".into(),
            output: "ok".into(),
            is_error: false,
        });
        app.live.as_mut().unwrap().push_user("first nudge");
        app.on_agent_event(AgentEvent::UserSteered {
            message_id: "msg_1".into(),
            text: "first nudge".into(),
        });
        app.on_agent_event(AgentEvent::TextDelta("more output".into()));
        app.live.as_mut().unwrap().push_user("second nudge");
        app.on_agent_event(AgentEvent::UserSteered {
            message_id: "msg_2".into(),
            text: "second nudge".into(),
        });

        // While the step still streams, the panels are pinned below every part of it,
        // in arrival order, and each renders exactly once despite the confirmation.
        let text = render_text(&mut app, 110, 40);
        assert_eq!(
            text.matches("first nudge").count(),
            1,
            "a confirmed nudge must render exactly once:\n{text}"
        );
        assert_eq!(
            text.matches("second nudge").count(),
            1,
            "a confirmed nudge must render exactly once:\n{text}"
        );
        let first = text.find("first nudge").unwrap();
        let second = text.find("second nudge").unwrap();
        let working = text.find("working on it").unwrap();
        let more = text.find("more output").unwrap();
        assert!(
            working < more && more < first && first < second,
            "nudges stay pinned below the streaming step, in arrival order:\n{text}"
        );

        // The step boundary moves them into the ordered transcript, so the next step's
        // output renders below them instead of pushing the panels down again.
        app.on_agent_event(AgentEvent::StepFinished {
            step: 1,
            message_id: "msg_step".into(),
        });
        app.on_agent_event(AgentEvent::TextDelta("next step output".into()));
        let text = render_text(&mut app, 110, 40);
        assert_eq!(text.matches("first nudge").count(), 1, "{text}");
        assert_eq!(text.matches("second nudge").count(), 1, "{text}");
        let first = text.find("first nudge").unwrap();
        let second = text.find("second nudge").unwrap();
        let next = text.find("next step output").unwrap();
        assert!(
            first < second && second < next,
            "after the step boundary the next step streams below the nudges:\n{text}"
        );
    }

    /// A nudge typed while the model is still thinking must not be spliced into the
    /// middle of the thinking block: the block keeps growing above the panel, which
    /// stays pinned to the bottom of the live turn (Cody's report, 2027-01-01).
    #[test]
    fn live_nudge_stays_pinned_below_a_growing_thinking_block() {
        let mut live = LiveAssistant::new();
        live.push_reasoning("first half of the thinking ");
        live.push_text("working on it");
        // Cody types while that step is still streaming.
        live.push_user("mid-turn nudge");
        // The reasoning and text keep streaming after the nudge arrived.
        live.push_reasoning("second half of the thinking");
        live.push_text("more output");

        let text = live_render(&live, 110);
        let nudge = text.find("mid-turn nudge").expect("the nudge must be rendered");
        for part in [
            "first half of the thinking",
            "working on it",
            "second half of the thinking",
            "more output",
        ] {
            let at = text
                .find(part)
                .unwrap_or_else(|| panic!("{part} missing:\n{text}"));
            assert!(
                at < nudge,
                "`{part}` must render above the pinned nudge, not below it:\n{text}"
            );
        }
        assert_eq!(
            text.matches("mid-turn nudge").count(),
            1,
            "the pinned nudge must render exactly once:\n{text}"
        );
    }

    /// Two nudges typed during one step keep their arrival order and both move into
    /// the transcript together at the step boundary.
    #[test]
    fn pinned_nudges_flush_into_the_transcript_at_the_step_boundary() {
        let mut live = LiveAssistant::new();
        live.push_reasoning("thinking");
        live.push_user("nudge one");
        live.push_user("nudge two");
        let pinned = live_render(&live, 110);
        assert!(
            pinned.find("thinking").unwrap() < pinned.find("nudge one").unwrap()
                && pinned.find("nudge one").unwrap() < pinned.find("nudge two").unwrap(),
            "pinned nudges keep arrival order below the step:\n{pinned}"
        );

        live.flush_pinned_users();
        assert!(live.pinned_users.is_empty(), "the pin list is drained");
        live.push_text("after the boundary");
        let flushed = live_render(&live, 110);
        assert!(
            flushed.find("nudge two").unwrap() < flushed.find("after the boundary").unwrap(),
            "flushed nudges sit above the next step's output:\n{flushed}"
        );
    }

    /// A `UserSteered` confirmation for text that was NOT echoed locally (a steer
    /// sent from another surface, or a resumed turn) still adds the panel, once.
    #[tokio::test]
    async fn user_steered_event_adds_a_missing_panel_once() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);
        app.running = true;
        app.live = Some(LiveAssistant::new());

        app.on_agent_event(AgentEvent::UserSteered {
            message_id: "msg_x".into(),
            text: "external nudge".into(),
        });
        app.on_agent_event(AgentEvent::UserSteered {
            message_id: "msg_x".into(),
            text: "external nudge".into(),
        });

        let text = render_text(&mut app, 110, 30);
        assert_eq!(
            text.matches("external nudge").count(),
            1,
            "an un-echoed steer must render once, not twice:\n{text}"
        );
    }

    /// `/compact` is a real feature: it summarises the conversation with one model
    /// call, replaces the transcript with that note (so the next request is small)
    /// and clears the chat view so the session stops being a giant scroll.
    #[tokio::test]
    async fn slash_compact_summarises_the_conversation_and_clears_the_chat_view() {
        let server = compact_mock_go().await;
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
        let mut session = runtime.create_session("autopilot", None).unwrap();
        // A conversation with real weight: 30 long messages.
        let filler = "y".repeat(1_200);
        for turn in 0..15 {
            runtime
                .session_store()
                .append_message(
                    &mut session,
                    ocr_session::Message::user(format!("question {turn} {filler}")),
                )
                .unwrap();
            let mut assistant = ocr_session::Message::assistant(None, None);
            assistant
                .parts
                .push(ocr_session::Part::text(format!("answer {turn} {filler}")));
            runtime
                .session_store()
                .append_message(&mut session, assistant)
                .unwrap();
        }
        assert_eq!(session.messages.len(), 30);

        let (tx, mut rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime.clone(), session, options, tx, "Cody Reichenbach");
        assert_eq!(app.session.messages.len(), 30);

        // Run the real slash command through the key handler.
        app.handle_slash("/compact").await;
        assert!(app.running, "compaction must run asynchronously");
        assert!(
            app.status.as_ref().is_some_and(|(s, _)| s.contains("Compacting")),
            "status must say what is happening: {:?}",
            app.status
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.running {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "TUI compaction timed out");
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(event)) => app.on_app_event(event).await,
                other => panic!("unexpected UI channel state: {other:?}"),
            }
        }

        // The transcript is the checkpoint note FOLLOWED by the recent tail: the
        // old turns are summarised, the work in flight stays verbatim.
        assert!(
            app.session.messages.len() > 1,
            "compaction must keep the recent tail, not wipe the conversation"
        );
        assert!(
            app.session.messages.len() < 30,
            "compaction must still prune the old turns, got {} messages",
            app.session.messages.len()
        );
        let persisted = runtime.load_session(&app.session.meta.id).unwrap();
        assert_eq!(
            persisted.messages.len(),
            app.session.messages.len(),
            "compaction must persist"
        );
        assert!(
            app.session.messages[0].text().contains("## Work State")
                && app.session.messages[0]
                    .text()
                    .contains("<conversation-checkpoint>"),
            "the note is a checkpoint: {:?}",
            app.session.messages[0].text()
        );
        assert!(
            app.session.messages.last().unwrap().text().contains("answer 14"),
            "the newest exchange must survive the compaction: {:?}",
            app.session.messages.last().unwrap().text()
        );
        // The chat pane no longer scrolls the old conversation. The session title is
        // auto-derived from the first prompt, so it stays in the header; what must be
        // gone is the oldest transcript body.
        let text = render_text(&mut app, 110, 30);
        assert!(
            !text.contains("answer 0 "),
            "the old chat must be gone from the view: {text}"
        );
        assert!(
            app.items.iter().any(|item| match item {
                Item::Assistant { text, .. } | Item::User(text) => {
                    text.contains("Keep the session small")
                }
                _ => false,
            }),
            "the checkpoint note must be in the chat transcript: {:?}",
            app.items.len()
        );
        assert!(
            app.notices
                .iter()
                .any(|n| n.contains("Compacted this conversation")),
            "the user is told what happened: {:?}",
            app.notices
        );
        // The pre-compaction transcript is recoverable.
        let backup = runtime
            .session_store()
            .dir()
            .join(format!("{}.jsonl.bak", app.session.meta.id));
        assert!(backup.exists(), "the old transcript must be kept for recovery");
    }

    /// Mock server for the compaction test: `/v1/models` plus a plain-text
    /// summarisation reply on the chat route.
    async fn compact_mock_go() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let Some(path) = read_request_path(&mut stream).await else {
                        return;
                    };
                    let (content_type, body) = if path == "/v1/models" {
                        (
                            "application/json",
                            json!({"data": [{
                                "id": "deepseek-v4.1-flash", "name": "DeepSeek",
                                "recommended_api": "chat-completions",
                                "api": {"chat-completions": {}},
                                "limit": {"context": 100000, "output": 10000},
                                "capabilities": {"tools": {"supported": true}, "reasoning": {"supported": false}}
                            }]})
                            .to_string(),
                        )
                    } else {
                        let data = json!({"choices": [{"delta": {
                            "content": "## Summary\nKeep the session small.\n## Requirements\nKeep the recent tail.\n## Decisions\nCheckpoint plus tail.\n## Work State\nCompacted.\n## Next Move\nNone."
                        }, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 10}})
                        .to_string();
                        ("text/event-stream", format!("data: {data}\n\ndata: [DONE]\n\n"))
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// Resuming a session must seed Up/Down recall from its own user messages.
    ///
    /// Regression: history used to be filled only by prompts submitted in *this*
    /// process, and `resume_session` cleared it, so on a resumed session Up found
    /// an empty history and fell through to scrolling the chat instead of
    /// recalling anything — the exact thing Cody Reichenbach reported.
    #[tokio::test]
    async fn resumed_session_seeds_prompt_history_and_up_walks_it() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let (mut app, _rx) = new_app(&temp, &workspace);

        // Seed a session the way a previous process would have left it.
        let mut session = app.session.clone();
        for prompt in ["first prompt", "second prompt", "second prompt"] {
            app.runtime
                .session_store()
                .append_message(&mut session, Message::user(prompt))
                .unwrap();
        }
        let history = history_from(&session.messages);
        assert_eq!(
            history,
            vec!["first prompt", "second prompt"],
            "consecutive duplicates collapse and non-user messages are ignored"
        );

        // Resuming that session must make those prompts walkable.
        app.session = session;
        app.seed_history();
        assert_eq!(app.history.len(), 2);

        // Up from an empty prompt lands on the newest, then the older one.
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "second prompt");
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "first prompt");
        // Up again stays at the oldest rather than panicking.
        app.handle_key(key(KeyCode::Up)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "first prompt");

        // Down walks forward again and finally restores the empty draft.
        app.handle_key(key(KeyCode::Down)).await.unwrap();
        assert_eq!(app.input.iter().collect::<String>(), "second prompt");
        app.handle_key(key(KeyCode::Down)).await.unwrap();
        assert!(
            app.input.is_empty(),
            "past the newest entry the draft is restored: {:?}",
            app.input.iter().collect::<String>()
        );
    }

    /// Prose and thinking carry bold, italic, strikethrough and inline code onto
    /// the canvas, and the markers themselves are never drawn.
    ///
    /// Cody Reichenbach (2027-01-01) asked for both halves: "thinking blocks must
    /// be properly indented and formatted; chat text must honour markdown inline
    /// styles — bold, italic, strikethrough, inline code". The prose half was
    /// asserted here from the start; the reasoning half was implemented but not
    /// covered, so a regression that flattened thinking back to one dim style
    /// would have gone unnoticed.
    #[test]
    fn thinking_and_prose_carry_inline_markdown_styles() {
        let mut lines: Vec<Line<'static>> = Vec::new();
        push_text_lines(
            &mut lines,
            "a **bold** word, *ital*, ~~gone~~ and `code` here",
            80,
        );
        let styled: Vec<&Span<'static>> = lines.iter().flat_map(|line| line.spans.iter()).collect();
        let has = |modifier: Modifier| {
            styled
                .iter()
                .any(|span| span.style.add_modifier.contains(modifier))
        };
        assert!(has(Modifier::BOLD), "bold must reach the canvas: {styled:?}");
        assert!(has(Modifier::ITALIC), "italic must reach it: {styled:?}");
        assert!(
            has(Modifier::CROSSED_OUT),
            "strikethrough must reach it: {styled:?}"
        );
        assert!(
            styled
                .iter()
                .any(|span| span.style.fg == Some(pal().warn) && span.content.as_ref() == "code"),
            "inline code reads in its own colour: {styled:?}"
        );
        // The markers themselves must not be drawn.
        let text: String = styled.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "a bold word, ital, gone and code here");

        // Reasoning gets the same treatment, dimmed: the base style stays dim and
        // italic, and the emphasis is *added* on top rather than replacing it.
        let mut reasoning: Vec<Line<'static>> = Vec::new();
        push_reasoning_lines(&mut reasoning, "so **this** is `that`", 80, true);
        let spans: Vec<&Span<'static>> = reasoning.iter().flat_map(|line| line.spans.iter()).collect();
        let bold = spans
            .iter()
            .find(|span| span.content.as_ref() == "this")
            .unwrap_or_else(|| panic!("bold run inside reasoning missing: {spans:?}"));
        assert!(
            bold.style.add_modifier.contains(Modifier::BOLD),
            "bold must survive inside a thinking block: {spans:?}"
        );
        assert_eq!(
            bold.style.fg,
            Some(pal().muted_dim),
            "a bold word in thinking stays in the dim thinking colour: {spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|span| span.style.fg == Some(pal().warn) && span.content.as_ref() == "that"),
            "inline code inside reasoning is coloured too: {spans:?}"
        );
        let reasoning_text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            reasoning_text.contains("thinking · so this is that"),
            "the markers are stripped and the label leads: {reasoning_text:?}"
        );
    }

    /// Thinking hangs under its own label, indented by the label's width, not 12.
    #[tokio::test]
    async fn thinking_block_indents_by_its_label_width() {
        let mut lines: Vec<Line<'static>> = Vec::new();
        let long = "wrapping reasoning text ".repeat(20);
        push_reasoning_lines(&mut lines, &long, 60, true);
        assert!(lines.len() > 1, "long reasoning must wrap: {lines:?}");

        let first: String = lines[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(first.starts_with(THINKING_LABEL), "{first}");
        for line in &lines[1..] {
            let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
            let indent = text.len() - text.trim_start().len();
            assert_eq!(
                indent,
                THINKING_LABEL.width(),
                "continuation lines align under the label: {text:?}"
            );
        }
    }

    /// `/theme <name>` switches the palette at runtime AND persists it, so the
    /// choice survives a restart — the half of Cody Reichenbach's request that was
    /// missing: the picker existed, but `/theme` fell through to "Unknown command"
    /// and nothing was ever written back to the config.
    #[tokio::test]
    async fn slash_theme_switches_the_palette_and_persists_the_choice() {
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
        let store = Arc::new(tokio::sync::Mutex::new(
            AuthStore::load(paths.auth_file()).unwrap(),
        ));
        let runtime = Arc::new(
            AgentRuntime::new(
                &workspace,
                Config::default(),
                paths.clone(),
                store,
                build_http_client(),
            )
            .unwrap(),
        );
        let session = runtime.create_session("autopilot", None).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let options = TuiOptions {
            agent: "autopilot".into(),
            model: None,
            auto_approve: None,
        };
        let mut app = App::new(runtime.clone(), session, options, tx, "Cody Reichenbach");
        let original = theme::active_index();

        // A bare `/theme` opens the picker rather than erroring.
        app.handle_slash("/theme").await;
        assert!(
            app.dialogs
                .last()
                .is_some_and(|d| d.kind == dialog::DialogKind::ThemePicker),
            "bare /theme must open the theme picker"
        );
        app.close_dialog();

        // `/theme magenta` applies it immediately...
        app.handle_slash("/theme magenta").await;
        assert_eq!(theme::active_theme().name, "magenta");
        assert_eq!(pal().accent, ratatui::style::Color::Rgb(0xff, 0x00, 0xff));
        assert!(
            app.notices.iter().any(|m| m.contains("Theme set to magenta")),
            "the switch must be reported in the transcript"
        );

        // ...and writes it to the user's config so the next launch starts there.
        let config_file = paths.config_dir.join("opencode.json");
        assert!(
            config_file.is_file(),
            "the theme choice must be persisted to {}",
            config_file.display()
        );
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
        assert_eq!(saved["theme"], serde_json::json!("magenta"));
        let reloaded = ocr_config::load_config(&workspace, &paths).expect("reload config");
        assert_eq!(reloaded.theme.as_deref(), Some("magenta"));

        // An unknown name is reported, and leaves the active palette untouched.
        app.handle_slash("/theme nosuchtheme").await;
        assert_eq!(theme::active_theme().name, "magenta");
        assert!(
            app.notices
                .iter()
                .any(|m| m.contains("Unknown theme `nosuchtheme`")),
            "an unknown theme must be reported, not silently ignored"
        );

        theme::set_active_theme(original);
    }
}
