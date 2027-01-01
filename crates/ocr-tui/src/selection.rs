//! Mouse text selection over the chat pane, and copying it to the clipboard.
//!
//! Cody Reichenbach asked (2027-01-01) for chat text to be selectable and
//! copyable "like opencode does it". The TUI runs with mouse capture enabled so
//! it can draw a scrollbar and click tool cards — which means the terminal will
//! *not* do its own drag-select: the application has to. So the chat pane keeps
//! a selection of its own:
//!
//! * a drag from press to release marks a rectangle of cells in the rendered
//!   chat lines;
//! * the marked cells are re-styled with a selection background in the frame
//!   that draws them, so the highlight is real, not a guess;
//! * on release the text under the mark is copied to the clipboard.
//!
//! Two things keep this affordable in a process whose whole point is a small
//! resident footprint:
//!
//! * The selection is three numbers ([`Selection`]) — no text is retained, so a
//!   stale selection can never pin a transcript in memory.
//! * Copying is done two ways, because a Linux terminal has no single answer:
//!   an OSC 52 escape sequence (works over ssh and in most modern terminals)
//!   and, when a clipboard tool is installed, the native clipboard via a pipe.
//!   OSC 52 alone is not universally supported, and a native tool alone fails
//!   over ssh, so both are tried and either succeeding counts.
//!
//! The pure parts ([`Selection`], [`copy_selection`], [`select_text`]) are unit
//! tested without a terminal.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;

/// Largest clipboard payload we will push as OSC 52.
///
/// A terminal that does not support OSC 52 is allowed to ignore the sequence,
/// but some will print it or choke on a large one, and base64 of a huge
/// selection can be megabytes. Eight kilobytes of selected chat is far more
/// than a terminal drag ever means to copy.
pub const MAX_CLIPBOARD_BYTES: usize = 8 * 1024;

/// One end of a selection: a cell in the chat pane's rendered rows.
///
/// `row` is a **document** row — an index into the whole rendered transcript,
/// not into the visible window. That is what keeps a selection attached to the
/// same text while the chat scrolls; the draw code compares it against the
/// scroll offset and the copy code indexes the transcript directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    /// Row index into the rendered transcript.
    pub row: usize,
    /// Column offset inside that row.
    pub col: usize,
}

/// A drag-selection of chat cells.
///
/// `anchor` is where the press happened and `head` is where the pointer is now;
/// either may be the earlier one, so the getters normalise. `active` is true
/// while the button is still held — an inactive selection is still drawn (it is
/// still there after release) but will not grow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    /// Where the drag started.
    pub anchor: Position,
    /// Where the pointer is now.
    pub head: Position,
    /// True while the mouse button is held.
    pub active: bool,
}

impl Selection {
    /// Start a new selection at `position` with the button held.
    pub fn start(position: Position) -> Self {
        Self {
            anchor: position,
            head: position,
            active: true,
        }
    }

    /// Extend the selection to `position` (pointer moved).
    pub fn extend(&mut self, position: Position) {
        self.head = position;
    }

    /// Finish the drag: the selection stays, but will not grow.
    pub fn finish(&mut self) {
        self.active = false;
    }

    /// True when the selection covers no cell at all (a bare click).
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// Normalised (top-left, bottom-right) corners.
    ///
    /// Ordered by row first, then within the same row by column, so a drag in
    /// any direction yields the same pair. A selection that spans several rows
    /// keeps the columns as they are: when the head is on a later row but an
    /// earlier column that is a valid multi-line selection, not an inverted one.
    pub fn corners(&self) -> (Position, Position) {
        let forward = self.anchor.row < self.head.row
            || (self.anchor.row == self.head.row && self.anchor.col <= self.head.col);
        if forward {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// True when the cell at `(row, col)` is inside the selection.
    ///
    /// Rows strictly between the two ends are covered edge to edge; the two end
    /// rows are covered from/to their columns. A single-row selection covers the
    /// span between the columns only.
    pub fn contains(&self, row: usize, col: usize) -> bool {
        let (start, end) = self.corners();
        if row < start.row || row > end.row {
            return false;
        }
        if start.row == end.row {
            return col >= start.col && col <= end.col;
        }
        if row == start.row {
            return col >= start.col;
        }
        if row == end.row {
            return col <= end.col;
        }
        true
    }

    /// Restrict the selection to rows below `top`, dropping it when it falls off.
    ///
    /// The chat pane is scrolled, so the rows a selection referred to move. A
    /// selection that scrolled out of view is dropped rather than left pointing
    /// at content that is no longer there.
    pub fn shifted(&self, scroll: usize, height: usize) -> Option<Self> {
        let (start, end) = self.corners();
        if end.row < scroll || start.row >= scroll + height {
            return None;
        }
        let clamp = |row: usize| row.saturating_sub(scroll).min(height.saturating_sub(1));
        Some(Self {
            anchor: Position {
                row: clamp(self.anchor.row),
                col: self.anchor.col,
            },
            head: Position {
                row: clamp(self.head.row),
                col: self.head.col,
            },
            active: self.active,
        })
    }
}

/// Style a cell gets while selected.
///
/// Deliberately a **background-only** change: the text keeps its own colour and
/// modifiers, so a selected diff still reads as a diff, selected thinking stays
/// dim italic and selected bold stays bold. Setting an fg here would have made a
/// selection look like it flattened the transcript.
pub fn selection_style() -> Style {
    Style::default().bg(crate::theme::pal().accent)
}

/// Plain text of one rendered row (spans concatenated).
pub fn line_text(line: &Line<'static>) -> String {
    let mut rendered = String::new();
    for span in &line.spans {
        rendered.push_str(span.content.as_ref());
    }
    rendered
}

/// Extract the selected text from the rendered rows, resolving each row by index.
///
/// Rows are the chat pane's rendered lines in **document** order (not viewport
/// order), already wrapped to the pane width, so what is copied is exactly what
/// was on screen. Trailing whitespace of each row is trimmed — that is wrap
/// padding, not content — and rows are joined with `\n`.
pub fn select_text_with<F>(selection: &Selection, row_text: F) -> String
where
    F: Fn(usize) -> Option<String>,
{
    let (start, end) = selection.corners();
    let mut out = String::new();
    for row in start.row..=end.row {
        let Some(rendered) = row_text(row) else { break };
        let from = if row == start.row { start.col } else { 0 };
        // The end column only bounds the *last* row; earlier rows run to the end
        // of their own text. Using the rendered length here would make a
        // single-row drag copy the whole line.
        let to = if row == end.row { end.col } else { usize::MAX };
        let piece: String = rendered
            .chars()
            .skip(from)
            .take(to.saturating_sub(from).saturating_add(1))
            .collect();
        if row > start.row {
            out.push('\n');
        }
        out.push_str(piece.trim_end());
    }
    out
}

/// Extract the selected text from a slice of rendered rows.
pub fn select_text(selection: &Selection, lines: &[Line<'static>]) -> String {
    select_text_with(selection, |row| lines.get(row).map(line_text))
}

/// Paint the selection highlight over the cells it covers.
///
/// `scroll` is the document row the chat pane's first visible row shows, so a
/// selection expressed in document rows lands on the right screen cells after
/// any amount of scrolling. Cells outside the pane are skipped.
///
/// `row_width` gives the **text** width of a document row (the columns its
/// characters actually occupy, without the blank padding to the right of the
/// text). A selection that spans several rows must not highlight that trailing
/// padding: on screen it reads as a bright block running to the pane edge,
/// which is not what was selected (Cody Reichenbach). A row whose text is
/// shorter than the drag start, or a row with no text at all, contributes
/// nothing; a row that ends before the selection starts is left unhighlighted.
pub fn highlight_with<F>(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    selection: &Selection,
    scroll: usize,
    row_width: F,
) where
    F: Fn(usize) -> Option<usize>,
{
    if area.width == 0 || area.height == 0 {
        return;
    }
    let style = selection_style();
    let last_col = area.width.saturating_sub(1) as usize;
    let (start, end) = selection.corners();
    for row in start.row..=end.row {
        if row < scroll {
            continue;
        }
        let screen = row - scroll;
        if screen >= area.height as usize {
            break;
        }
        let y = area.y + screen as u16;
        // The rightmost column this row really has content in. `None` means the
        // row is empty: there is nothing to highlight, and painting it anyway is
        // exactly the blank-block artefact this guards against.
        let Some(text_width) = row_width(row) else {
            continue;
        };
        if text_width == 0 {
            continue;
        }
        let text_last = text_width - 1;
        let (from, to) = if start.row == end.row {
            (start.col, end.col)
        } else if row == start.row {
            (start.col, last_col)
        } else if row == end.row {
            (0, end.col)
        } else {
            (0, last_col)
        };
        // Never past the row's own text, and never past the pane.
        let to = to.min(text_last).min(last_col);
        if from > to {
            // The drag started beyond this row's text (for example in the blank
            // area after a short line): highlight nothing here rather than the
            // padding.
            continue;
        }
        for col in from..=to {
            let x = area.x + col as u16;
            buffer[(x, y)].set_style(style);
        }
    }
}

/// Paint the selection highlight, deriving each row's text width from its spans.
///
/// Convenience wrapper over [`highlight_with`] for callers that hold the
/// rendered `Line`s: the text width of a row is the sum of its span widths,
/// which is what [`ratatui::layout::Size`] of the text (not the pane) occupies.
pub fn highlight(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    selection: &Selection,
    scroll: usize,
    lines: &[Line<'static>],
) {
    highlight_with(buffer, area, selection, scroll, |row| {
        lines.get(row).map(row_text_width)
    });
}

/// Number of terminal columns a rendered row's text occupies (no padding).
pub fn row_text_width(line: &Line<'static>) -> usize {
    use unicode_width::UnicodeWidthStr;
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

/// Encode `text` as an OSC 52 clipboard escape sequence.
///
/// Returns `None` when the payload is empty or larger than
/// [`MAX_CLIPBOARD_BYTES`]. The sequence is emitted as `ESC ] 52 ; c ; <base64> BEL`
/// (`c` = the `CLIPBOARD` selection), which is the form xterm, kitty, wezterm,
/// foot, ghostty, tmux and Windows Terminal all understand.
pub fn osc52(text: &str) -> Option<String> {
    if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
        return None;
    }
    Some(format!("\u{1b}]52;c;{}\u{7}", base64(text.as_bytes())))
}

/// Copy `text` to the clipboard, trying every route available.
///
/// Tries the native clipboard tool first (when installed and on a session that
/// has a display) because that is what a desktop user expects, then falls back
/// to OSC 52 which works over ssh. Returns a short description of how it worked
/// so the caller can tell the user, or an error when nothing worked.
///
/// The text is passed to the clipboard tool on **stdin**, never on the command
/// line (so it is not visible in `ps`), and the child is waited on so the write
/// has completed before we report success. No process is left running.
pub fn copy_to_clipboard(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("nothing selected".to_string());
    }
    let mut errors: Vec<String> = Vec::new();
    if let Some(program) = native_clipboard() {
        match write_clipboard_tool(program, text) {
            Ok(()) => return Ok(format!("clipboard ({program})")),
            Err(error) => errors.push(format!("{program}: {error}")),
        }
    }
    if let Some(sequence) = osc52(text) {
        if write_stdout(sequence.as_bytes()).is_ok() {
            return Ok("OSC 52".to_string());
        }
        errors.push("OSC 52: write failed".to_string());
    }
    if errors.is_empty() {
        Err("no clipboard route available".to_string())
    } else {
        Err(errors.join("; "))
    }
}

/// Which clipboard tool is actually installed here, if any.
///
/// Checked by running the tool with `--version`, which is cheap and does not
/// touch the clipboard. The search is done once per copy rather than cached:
/// a copy is a human action, and caching a path would be retained state that
/// can go stale when a package is installed or removed.
fn native_clipboard() -> Option<&'static str> {
    // Without a display, `xclip`/`xsel` hang waiting for one; go straight to
    // OSC 52, which needs no display at all.
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return None;
    }
    for program in ["xclip", "xsel", "wl-copy"] {
        let ok = std::process::Command::new(program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if ok {
            return Some(program);
        }
    }
    None
}

/// Pipe `text` into a clipboard tool on stdin and wait for it to exit.
fn write_clipboard_tool(program: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    let args: Vec<&str> = match program {
        "xclip" => vec!["-selection", "clipboard"],
        "xsel" => vec!["--clipboard", "--input"],
        _ => Vec::new(),
    };
    let mut child = std::process::Command::new(program)
        .args(&args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    {
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        stdin
            .write_all(text.as_bytes())
            .map_err(|error| error.to_string())?;
        // stdin closes here, which is what makes xclip/xsel/wl-copy finish.
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("exited with {status}"))
    }
}

/// Write raw bytes to stdout and flush, bypassing the ratatui buffer.
///
/// The TUI draws through `Terminal::draw`, which owns stdout. An OSC sequence
/// written here is picked up by the terminal immediately and does not disturb
/// the next draw (it moves nothing on screen).
fn write_stdout(bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut stdout = std::io::stdout();
    stdout
        .write_all(bytes)
        .and_then(|()| stdout.flush())
        .map_err(|error| error.to_string())
}

/// Minimal base64 encoder (RFC 4648, padded).
///
/// Written out rather than pulling in a crate: this is the only base64 in the
/// project and a dependency would cost compile time and binary size for twenty
/// lines of arithmetic.
pub fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(triple >> 18) as usize & 0x3f] as char);
        out.push(TABLE[(triple >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(triple >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[triple as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Map a mouse position onto a position in the chat rows, clamped to the pane.
///
/// Returns `None` when the pointer is not inside `area` at all, so a drag that
/// leaves the pane does not create a selection out of nothing.
pub fn position_in(area: Rect, column: u16, row: u16, total_rows: usize) -> Option<Position> {
    if column < area.x || column >= area.x.saturating_add(area.width) {
        return None;
    }
    if row < area.y || row >= area.y.saturating_add(area.height) {
        return None;
    }
    Some(Position {
        row: ((row - area.y) as usize).min(total_rows.saturating_sub(1)),
        col: (column - area.x) as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::text::Span;

    fn lines() -> Vec<Line<'static>> {
        vec![
            Line::from(Span::raw("hello world")),
            Line::from(Span::raw("second line")),
            Line::from(Span::raw("third")),
        ]
    }

    /// The highlight must stop at the row's last character: a drag that ends in
    /// the blank padding after a short line must not paint an empty bar out to
    /// the pane edge (the artefact this replaced).
    #[test]
    fn the_highlight_stops_at_the_rows_last_character() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let area = Rect::new(0, 0, 20, 1);
        let mut buffer = Buffer::empty(area);
        let blank = buffer[(19, 0)].style();
        let selection = Selection {
            anchor: Position { row: 0, col: 0 },
            head: Position { row: 0, col: 19 },
            active: false,
        };
        // Row 0 is `third` — five columns of text in a twenty column pane.
        highlight_with(&mut buffer, area, &selection, 0, |row| (row == 0).then_some(5));

        // Every cell of the real text is painted...
        for col in 0..5 {
            assert_ne!(
                buffer[(col, 0)].style(),
                blank,
                "column {col} of the text should be highlighted"
            );
        }
        // ...and the fourteen columns of padding after it stay untouched.
        for col in 5..20 {
            assert_eq!(
                buffer[(col, 0)].style(),
                blank,
                "column {col} is padding and must not be highlighted"
            );
        }
    }

    #[test]
    fn a_single_row_selection_copies_only_its_columns() {
        let selection = Selection {
            anchor: Position { row: 0, col: 0 },
            head: Position { row: 0, col: 4 },
            active: false,
        };
        assert_eq!(select_text(&selection, &lines()), "hello");
    }

    #[test]
    fn a_backwards_drag_selects_the_same_text_as_a_forwards_one() {
        let backwards = Selection {
            anchor: Position { row: 0, col: 4 },
            head: Position { row: 0, col: 0 },
            active: false,
        };
        assert_eq!(select_text(&backwards, &lines()), "hello");
    }

    #[test]
    fn a_multi_row_selection_takes_whole_middle_rows_and_trims_padding() {
        let selection = Selection {
            anchor: Position { row: 0, col: 6 },
            head: Position { row: 2, col: 4 },
            active: false,
        };
        assert_eq!(select_text(&selection, &lines()), "world\nsecond line\nthird");
    }

    #[test]
    fn contains_covers_the_full_span_between_the_ends() {
        let selection = Selection {
            anchor: Position { row: 0, col: 2 },
            head: Position { row: 2, col: 1 },
            active: false,
        };
        assert!(selection.contains(0, 2));
        assert!(!selection.contains(0, 1));
        // A middle row is covered edge to edge.
        assert!(selection.contains(1, 0));
        assert!(selection.contains(1, 99));
        assert!(selection.contains(2, 1));
        assert!(!selection.contains(2, 2));
        assert!(!selection.contains(3, 0));
    }

    #[test]
    fn a_drag_that_leaves_the_pane_does_not_select() {
        let area = Rect {
            x: 0,
            y: 1,
            width: 10,
            height: 3,
        };
        assert!(position_in(area, 5, 2, 10).is_some());
        assert!(position_in(area, 10, 2, 10).is_none());
        assert!(position_in(area, 5, 0, 10).is_none());
        // Clamped to the last rendered row.
        assert_eq!(
            position_in(area, 0, 3, 2).map(|p| p.row),
            Some(1),
            "a row past the content clamps instead of pointing at nothing"
        );
    }

    #[test]
    fn a_selection_scrolls_with_its_rows_and_is_dropped_when_it_scrolls_away() {
        let selection = Selection {
            anchor: Position { row: 10, col: 2 },
            head: Position { row: 12, col: 4 },
            active: false,
        };
        let shifted = selection.shifted(10, 20).expect("visible after scrolling");
        assert_eq!(shifted.anchor.row, 0);
        assert_eq!(shifted.head.row, 2);
        // Scrolled far past it: dropped, not left pointing at other content.
        assert!(selection.shifted(100, 20).is_none());
    }

    #[test]
    fn osc52_is_a_base64_payload_wrapped_in_the_clipboard_escape() {
        let sequence = osc52("hi").expect("small text encodes");
        assert_eq!(sequence, "\u{1b}]52;c;aGk=\u{7}");
        assert!(osc52("").is_none(), "nothing to copy");
        assert!(
            osc52(&"x".repeat(MAX_CLIPBOARD_BYTES + 1)).is_none(),
            "an oversized payload is refused rather than dumped at the terminal"
        );
    }

    #[test]
    fn base64_matches_the_known_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"hello world"), "aGVsbG8gd29ybGQ=");
    }

    #[test]
    fn a_bare_click_selects_one_cell_and_copies_nothing_on_its_own() {
        // A press with no drag covers exactly the cell under the cursor; the TUI
        // treats `is_empty` as "no drag happened" and copies nothing.
        let selection = Selection::start(Position { row: 0, col: 0 });
        assert!(selection.is_empty());
        assert_eq!(select_text(&selection, &lines()), "h");
        assert!(copy_to_clipboard("").is_err());
    }
}
