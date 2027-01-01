//! Terminal window title management (OSC 0/2 escapes).
//!
//! Cody Reichenbach asked for the terminal window title to show the conversation
//! title, on Linux, like OpenCode does. Terminals implement this with an escape
//! sequence rather than an ioctl: `OSC 0 ; <text> BEL` sets both the icon name
//! and the window title, `OSC 2 ; <text> BEL` sets the window title alone. Linux
//! terminal emulators (xterm, kitty, alacritty, foot, gnome-terminal, Konsole,
//! wezterm, tmux) all honour at least `OSC 2`; `OSC 0` is the most widely
//! supported and is what crossterm's own `SetTitle` emits.
//!
//! Rules this module enforces:
//!
//! * **Never inject control characters.** The title carries user and model text,
//!   so `ESC`, `BEL` and C1 controls are stripped before the escape is built;
//!   otherwise a session title containing `\x07` could break out of the sequence
//!   and corrupt the terminal.
//! * **Bounded length.** Terminals truncate anyway, and the whole point of this
//!   project is a small resident footprint, so the title is clipped to a short
//!   display width instead of carrying a whole message.
//! * **Never stale.** The title is written on entry, rewritten whenever the
//!   conversation title changes (`/title`, a generated title, a session switch)
//!   and restored on exit — normal quit, error return and panic hook alike.
//! * **Nothing per frame.** Writes only happen when the title actually changed,
//!   so a redraw loop at 60 Hz emits no terminal traffic.
//!
//! The decision logic ([`TitleState`]) is pure and generic over the writer, so
//! the "write once per change" and "always restore" rules are unit-testable
//! without touching a real terminal.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

/// Maximum display width of the title we send. Terminals clip far lower; this
/// keeps the escape sequence tiny and the rendered title readable next to a
/// terminal's own chrome.
pub const MAX_TITLE_CHARS: usize = 80;

/// Title used when the terminal had none we could read back.
///
/// We cannot query the current title portably before taking over the screen (the
/// reply arrives as terminal input, which would be consumed as keystrokes in raw
/// mode), so the restore value defaults to the program name. That is exactly what
/// a shell leaves in the title bar after the child exits.
pub const DEFAULT_RESTORE_TITLE: &str = "ocr";

/// True once this process has actually written a title to its terminal.
///
/// The panic hook runs on a `panic = "abort"` build where no destructor runs, so
/// it has to decide on its own whether restoring the title is safe. Restoring a
/// title this process never set would clobber whatever the shell had put there,
/// so the hook only writes when this flag says we changed it.
static TITLE_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Escape sequence that sets the terminal window title (`OSC 0` + BEL).
///
/// `OSC 0` sets icon name *and* window title, which is what Linux terminals
/// expose as the window title; `OSC 2` (window title only) is used by a few
/// implementations, but `OSC 0` is universally understood and matches what
/// crossterm's `SetTitle` emits.
pub fn set_title_sequence(title: &str) -> String {
    format!("\x1b]0;{}\x07", sanitize_title(title))
}

/// Escape sequence that restores the title the terminal had before `ocr` started.
///
/// An empty title is not usable (some terminals then show the raw escape), so an
/// empty restore value falls back to [`DEFAULT_RESTORE_TITLE`].
pub fn restore_title_sequence(previous: &str) -> String {
    if sanitize_title(previous).is_empty() {
        return set_title_sequence(DEFAULT_RESTORE_TITLE);
    }
    set_title_sequence(previous)
}

/// The title shown for a session: `ocr — <conversation title>`.
///
/// A blank session title (brand-new session before the first message) falls back
/// to the session id so the window is still identifiable.
pub fn window_title(session_title: &str, session_id: &str) -> String {
    let title = sanitize_title(session_title);
    if title.is_empty() {
        return format!("ocr — {}", short_session_id(session_id));
    }
    format!("ocr — {title}")
}

/// First 8 characters of a session id, as the UI shows it elsewhere.
fn short_session_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Strip control characters and clip to [`MAX_TITLE_CHARS`] display cells.
///
/// Control characters must never reach the escape sequence: a title containing
/// `\x07` (BEL) or `\x1b` (ESC) would terminate the OSC early and let the rest
/// of the title be interpreted as fresh escape codes — a terminal injection.
fn sanitize_title(title: &str) -> String {
    let mut cleaned = String::with_capacity(title.len().min(MAX_TITLE_CHARS));
    let mut width = 0usize;
    for ch in title.chars() {
        if ch.is_control() || ch == '\u{7f}' {
            // Collapse tabs/newlines into a space so words do not run together.
            if (ch == '\t' || ch == '\n' || ch == '\r') && width > 0 {
                cleaned.push(' ');
                width += 1;
            }
            continue;
        }
        let cell = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + cell > MAX_TITLE_CHARS {
            break;
        }
        cleaned.push(ch);
        width += cell;
    }
    cleaned.trim().to_string()
}

/// Write one escape sequence to `out` and flush it.
///
/// The flush matters: the TUI draws through ratatui's own buffered writer, so an
/// unflushed title escape would sit behind the next frame — precisely the "the
/// title looks stale" bug this module exists to avoid.
pub fn write_sequence(mut out: impl Write, sequence: &str) -> std::io::Result<()> {
    out.write_all(sequence.as_bytes())?;
    out.flush()
}

/// Pure title bookkeeping: what to write, and when, for one terminal.
///
/// Separated from the writer so the two rules that matter — *only write when the
/// title changed* and *always restore what we took over* — can be asserted
/// against an in-memory buffer instead of a real terminal.
#[derive(Debug)]
pub struct TitleState {
    /// Title restored when the TUI exits; see [`DEFAULT_RESTORE_TITLE`].
    previous: String,
    /// Last title sent to the terminal, `None` before the first write or after a
    /// restore.
    current: Option<String>,
}

impl TitleState {
    /// New state that will restore `previous` on exit.
    pub fn new(previous: impl Into<String>) -> Self {
        Self {
            previous: previous.into(),
            current: None,
        }
    }

    /// Escape sequence needed to show `session_title`, or `None` when the
    /// terminal already shows exactly that.
    pub fn sequence_for(&mut self, session_title: &str, session_id: &str) -> Option<String> {
        let wanted = window_title(session_title, session_id);
        if self.current.as_deref() == Some(wanted.as_str()) {
            return None;
        }
        let sequence = set_title_sequence(&wanted);
        self.current = Some(wanted);
        Some(sequence)
    }

    /// Escape sequence that puts the terminal's own title back, or `None` when
    /// this process never changed it (so it must not clobber the shell's title).
    pub fn restore_sequence(&mut self) -> Option<String> {
        self.current.take()?;
        Some(restore_title_sequence(&self.previous))
    }

    /// Title sent last, for tests and diagnostics.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }
}

/// Owns the terminal window title for the lifetime of the TUI.
///
/// Writes the session title when created, updates it whenever the conversation
/// title changes, and restores the terminal's previous title on drop — so a
/// normal quit and an error return both leave the terminal as they found it (the
/// panic hook restores it too, since a `panic = "abort"` build never drops this).
///
/// Cheap by design: one short escape per actual title change, nothing per frame.
#[derive(Debug)]
pub struct TerminalTitle<W: Write = std::io::Stdout> {
    state: TitleState,
    out: W,
}

impl TerminalTitle<std::io::Stdout> {
    /// Begin managing this process's terminal title for the given session.
    ///
    /// Writes the initial title immediately so the window is labelled before the
    /// first frame is drawn.
    pub fn new(session_title: &str, session_id: &str) -> Self {
        Self::with_writer(std::io::stdout(), session_title, session_id)
    }
}

impl<W: Write> TerminalTitle<W> {
    /// Begin managing a title on an arbitrary writer (used by tests).
    pub fn with_writer(out: W, session_title: &str, session_id: &str) -> Self {
        let mut title = Self {
            state: TitleState::new(DEFAULT_RESTORE_TITLE),
            out,
        };
        title.set(session_title, session_id);
        title
    }

    /// Update the window title when the conversation title changed.
    ///
    /// Returns `true` when a write happened; an unchanged title is a no-op so
    /// redraws never emit terminal traffic.
    pub fn set(&mut self, session_title: &str, session_id: &str) -> bool {
        let Some(sequence) = self.state.sequence_for(session_title, session_id) else {
            return false;
        };
        if write_sequence(&mut self.out, &sequence).is_ok() {
            TITLE_CLAIMED.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Restore the terminal's previous title (best effort, idempotent).
    pub fn restore(&mut self) {
        if let Some(sequence) = self.state.restore_sequence() {
            let _ = write_sequence(&mut self.out, &sequence);
        }
    }

    /// Title sent last, for tests and diagnostics.
    pub fn current(&self) -> Option<&str> {
        self.state.current()
    }
}

impl<W: Write> Drop for TerminalTitle<W> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Write the restore sequence from the panic hook.
///
/// Release builds use `panic = "abort"`, so [`TerminalTitle::drop`] never runs on
/// a panic and the hook must do the restore itself. Free function so the hook can
/// call it without owning the guard, and a no-op when this process never set a
/// title (so it cannot clobber the shell's own title).
pub fn restore_from_hook() {
    if !TITLE_CLAIMED.swap(false, Ordering::Relaxed) {
        return;
    }
    let _ = write_sequence(
        std::io::stdout().lock(),
        &restore_title_sequence(DEFAULT_RESTORE_TITLE),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_uses_osc_0_and_bel() {
        assert_eq!(set_title_sequence("ocr — hello"), "\x1b]0;ocr — hello\x07");
    }

    #[test]
    fn control_characters_cannot_escape_the_sequence() {
        // A title carrying BEL/ESC must not be able to end the OSC early.
        let seq = set_title_sequence("safe\x07\x1b]2;evil");
        assert_eq!(seq.matches('\x07').count(), 1, "only the terminator BEL: {seq:?}");
        assert!(!seq.contains("\x1b]2;"), "ESC must be stripped: {seq:?}");
        assert_eq!(seq, "\x1b]0;safe]2;evil\x07");
    }

    #[test]
    fn titles_are_clipped_to_the_display_budget() {
        let long = "a".repeat(500);
        let seq = set_title_sequence(&long);
        let body = seq.trim_start_matches("\x1b]0;").trim_end_matches('\x07');
        assert_eq!(body.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn newlines_become_spaces_so_words_do_not_run_together() {
        assert_eq!(
            set_title_sequence("line one\nline two"),
            "\x1b]0;line one line two\x07"
        );
    }

    #[test]
    fn window_title_prefixes_the_brand_and_falls_back_to_the_session_id() {
        assert_eq!(window_title("Fix the parser", "ses_1234"), "ocr — Fix the parser");
        assert_eq!(window_title("   ", "ses_abcdef123456"), "ocr — ses_abcd");
    }

    #[test]
    fn restore_falls_back_when_no_previous_title_is_known() {
        assert_eq!(
            restore_title_sequence(""),
            set_title_sequence(DEFAULT_RESTORE_TITLE)
        );
        assert_eq!(
            restore_title_sequence("   "),
            set_title_sequence(DEFAULT_RESTORE_TITLE)
        );
        assert_eq!(
            restore_title_sequence("~/Projects"),
            set_title_sequence("~/Projects")
        );
    }

    #[test]
    fn title_state_writes_only_when_the_title_changes() {
        let mut state = TitleState::new(DEFAULT_RESTORE_TITLE);
        assert!(state.sequence_for("Fix the parser", "ses_1").is_some());
        assert!(
            state.sequence_for("Fix the parser", "ses_1").is_none(),
            "an unchanged title must not be rewritten"
        );
        // `/title` renames the conversation: the next frame must update the window.
        assert_eq!(
            state.sequence_for("Rename me", "ses_1").as_deref(),
            Some("\x1b]0;ocr — Rename me\x07")
        );
        assert_eq!(state.current(), Some("ocr — Rename me"));
    }

    #[test]
    fn title_state_restores_once_and_never_clobbers_an_unset_title() {
        let mut untouched = TitleState::new("~/Projects");
        assert!(
            untouched.restore_sequence().is_none(),
            "a title this process never set must not be restored"
        );
        let mut state = TitleState::new("~/Projects");
        state.sequence_for("Fix the parser", "ses_1");
        assert_eq!(
            state.restore_sequence().as_deref(),
            Some("\x1b]0;~/Projects\x07"),
            "the terminal's own title comes back"
        );
        assert!(state.restore_sequence().is_none(), "restore is idempotent");
    }

    #[test]
    fn guard_writes_the_title_on_entry_updates_live_and_restores_on_drop() {
        let mut buffer: Vec<u8> = Vec::new();
        {
            let mut title = TerminalTitle::with_writer(&mut buffer, "Fix the parser", "ses_1234");
            assert_eq!(title.current(), Some("ocr — Fix the parser"));
            assert!(!title.set("Fix the parser", "ses_1234"));
            assert!(title.set("Renamed", "ses_1234"));
        }
        let written = String::from_utf8(buffer).unwrap();
        assert_eq!(
            written, "\x1b]0;ocr — Fix the parser\x07\x1b]0;ocr — Renamed\x07\x1b]0;ocr\x07",
            "entry, live update, then restore on drop: {written:?}"
        );
    }

    /// A writer wrapper over a shared buffer so a test can inspect what was written
    /// while the guard that owns the writer is still alive.
    struct SharedBuffer(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_per_frame_set_of_an_unchanged_title_writes_no_terminal_traffic() {
        let buffer = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut title = TerminalTitle::with_writer(SharedBuffer(buffer.clone()), "Steady", "ses_1");
        let after_entry = buffer.borrow().len();
        assert!(after_entry > 0, "the entry title must be written");
        for _ in 0..120 {
            assert!(!title.set("Steady", "ses_1"));
        }
        assert_eq!(
            buffer.borrow().len(),
            after_entry,
            "a 120-frame redraw loop must emit nothing once the title is set"
        );
    }
}
