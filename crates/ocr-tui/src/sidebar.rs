//! Rich side panel model: sections, rows and the cached render.
//!
//! Cody Reichenbach asked for a real side panel (OpenCode's sidebar is the model
//! here): the current conversation, its todos, the live tool/agent tree and a
//! usage meter.
//!
//! **One session per project.** Cody Reichenbach's rule: each project folder runs
//! one `ocr` process with one session, so there is deliberately no session
//! picker here — the panel describes *this* conversation only.
//!
//! Two things make this affordable in a project whose whole point is a small
//! resident footprint:
//!
//! * **Built once per change, not per frame.** [`PanelCache`] keeps the rendered
//!   rows plus the clickable row spans, and rebuilds only when the caller's
//!   version counter moves. A redraw loop at 60 Hz does one integer compare.
//! * **Bounded.** Each section caps its rows ([`MAX_TODOS`], [`MAX_TOOLS`]) and
//!   every row is clipped to the panel width, so a session with a thousand tool
//!   calls costs the same as one with ten.
//!
//! The model is plain data ([`PanelInput`]) so the whole panel — including which
//! row a click maps to — is unit-testable without a terminal.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme::pal;
use crate::{display_tool_name, tool_icon, truncate};

/// Todos listed in the panel.
pub const MAX_TODOS: usize = 6;
/// Live tool calls listed in the panel.
pub const MAX_TOOLS: usize = 6;

/// One clickable row in the rendered panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelHit {
    /// Row offset inside the panel's inner area.
    pub row: usize,
    /// What the click does — a row that toggles a tool card in the chat pane.
    pub action: PanelAction,
}

/// What clicking a panel row does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PanelAction {
    /// Toggle a tool card's collapse state (by call id) in the chat pane.
    Tool(String),
}

/// Parse the Go `/v1/usage` payload into panel meters.
///
/// The endpoint returns `{ "usage": { "rolling": { "percent": 42.0, ... },
/// "weekly": {...}, "monthly": {...} } }`. Anything unexpected yields an empty
/// list so the panel simply shows "(no account usage yet)" instead of an error:
/// usage is a convenience, never a reason for the TUI to complain.
pub fn parse_usage_meters(value: &serde_json::Value) -> Vec<UsageMeter> {
    let Some(usage) = value.get("usage") else {
        return Vec::new();
    };
    let mut meters = Vec::new();
    for window in ["rolling", "weekly", "monthly"] {
        let Some(meter) = usage.get(window) else {
            continue;
        };
        let Some(percent) = meter.get("percent").and_then(serde_json::Value::as_f64) else {
            continue;
        };
        meters.push(UsageMeter {
            window: window.to_string(),
            percent,
        });
    }
    meters
}

/// Todo listed in the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoEntry {
    /// Todo text.
    pub content: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
}

impl TodoEntry {
    /// One-glyph status marker used in the panel.
    fn glyph(&self) -> &'static str {
        match self.status.as_str() {
            "completed" | "done" => "✔",
            "in_progress" | "doing" => "▸",
            _ => "○",
        }
    }

    /// True when the todo is finished, so the panel can dim it.
    fn is_done(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "done")
    }
}

/// A live tool call as the panel shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolEntry {
    /// Call id, used for the toggle action.
    pub call_id: String,
    /// Canonical tool name.
    pub name: String,
    /// True once the call finished.
    pub done: bool,
    /// True when the call ended in an error.
    pub is_error: bool,
}

/// Usage meter for one Go metering window (`rolling`, `weekly`, `monthly`).
#[derive(Clone, Debug, PartialEq)]
pub struct UsageMeter {
    /// Window label.
    pub window: String,
    /// Percent used, 0..=100.
    pub percent: f64,
}

/// Everything the panel renders, gathered by the caller.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelInput {
    /// Current session title.
    pub title: String,
    /// Current session short id.
    pub short_id: String,
    /// Message count of the current session.
    pub messages: usize,
    /// Total tokens of the current session.
    pub tokens: u64,
    /// Bounded memory lines (already formatted).
    pub memory: Vec<String>,
    /// Current todos.
    pub todos: Vec<TodoEntry>,
    /// Live tool calls of the running turn.
    pub tools: Vec<ToolEntry>,
    /// Usage meters from Go `/v1/usage`, empty until fetched.
    pub usage: Vec<UsageMeter>,
    /// True while a turn is streaming.
    pub running: bool,
}

/// Rendered panel rows plus their clickable spans, cached per input version.
#[derive(Debug, Default)]
pub struct PanelCache {
    version: u64,
    width: usize,
    lines: Vec<Line<'static>>,
    hits: Vec<PanelHit>,
}

impl PanelCache {
    /// New empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached rows, rebuilding only when the version or width changed.
    ///
    /// The width is compared clamped, exactly as [`Self::rebuild`] stores it: a
    /// raw compare against a panel narrower than 8 columns would never match and
    /// would rebuild the rows on every single frame.
    pub fn lines(&mut self, version: u64, width: usize, input: &PanelInput) -> &[Line<'static>] {
        if self.needs_rebuild(version, width) {
            self.rebuild(version, width, input);
        }
        &self.lines
    }

    /// True when the next draw must rebuild the rows.
    ///
    /// A pure compare: the render loop calls this every frame, and it must not
    /// allocate, clone or walk anything. The width is compared against the
    /// clamped width `rebuild` stores so a very narrow panel does not force a
    /// rebuild on every single frame (which is what comparing raw widths did).
    pub fn needs_rebuild(&self, version: u64, width: usize) -> bool {
        self.version != version || self.width != width.max(8) || self.lines.is_empty()
    }

    /// Cached rows, without rebuilding. Only valid after [`Self::lines`] or a
    /// `needs_rebuild` check that returned false.
    pub fn lines_slice(&self) -> &[Line<'static>] {
        &self.lines
    }

    /// Clickable rows from the last build.
    pub fn hits(&self) -> &[PanelHit] {
        &self.hits
    }

    /// What a click on `row` (an offset inside the panel's inner area) does.
    pub fn action_at(&self, row: usize) -> Option<&PanelAction> {
        self.hits.iter().find(|hit| hit.row == row).map(|hit| &hit.action)
    }

    /// Drop the cached rows (used when the panel is resized).
    pub fn invalidate(&mut self) {
        self.lines.clear();
        self.hits.clear();
    }

    /// Rebuild rows and hits for the given width.
    fn rebuild(&mut self, version: u64, width: usize, input: &PanelInput) {
        let width = width.max(8);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut hits: Vec<PanelHit> = Vec::new();
        let heading = Style::default().fg(pal().muted).add_modifier(Modifier::BOLD);
        let body = Style::default().fg(pal().muted);
        let dim = Style::default().fg(pal().muted_dim);

        // --- header: conversation title + id + counters ----------------------
        for wrapped in crate::wrap_text(&input.title, width) {
            lines.push(Line::from(Span::styled(
                wrapped,
                Style::default().fg(pal().text).add_modifier(Modifier::BOLD),
            )));
        }
        lines.push(Line::from(Span::styled(input.short_id.clone(), dim)));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("SESSION", heading)));
        lines.push(Line::from(Span::styled(
            format!("{} messages · {} tokens", input.messages, input.tokens),
            body,
        )));

        // --- todos ----------------------------------------------------------
        if !input.todos.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("TODOS", heading)));
            for todo in input.todos.iter().take(MAX_TODOS) {
                let style = if todo.is_done() { dim } else { body };
                lines.push(Line::from(Span::styled(
                    format!(
                        "{} {}",
                        todo.glyph(),
                        truncate(&todo.content, width.saturating_sub(3))
                    ),
                    style,
                )));
            }
            if input.todos.len() > MAX_TODOS {
                lines.push(Line::from(Span::styled(
                    format!("+{} more", input.todos.len() - MAX_TODOS),
                    dim,
                )));
            }
        }

        // --- live tool tree -------------------------------------------------
        if !input.tools.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                if input.running {
                    "TOOLS · running"
                } else {
                    "TOOLS"
                },
                heading,
            )));
            for tool in input.tools.iter().rev().take(MAX_TOOLS) {
                let glyph = tool_icon(&tool.name);
                let status = if tool.is_error {
                    "✗"
                } else if tool.done {
                    "✓"
                } else {
                    "…"
                };
                let style = if tool.is_error {
                    Style::default().fg(pal().removed)
                } else if tool.done {
                    body
                } else {
                    Style::default().fg(pal().accent)
                };
                let label = format!(
                    "{glyph} {} {status}",
                    truncate(&display_tool_name(&tool.name), width.saturating_sub(5))
                );
                hits.push(PanelHit {
                    row: lines.len(),
                    action: PanelAction::Tool(tool.call_id.clone()),
                });
                lines.push(Line::from(Span::styled(label, style)));
            }
        }

        // --- usage meter ----------------------------------------------------
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("USAGE", heading)));
        if input.usage.is_empty() {
            lines.push(Line::from(Span::styled("(no account usage yet)", dim)));
        } else {
            for meter in input.usage.iter().take(3) {
                let bar_width = width.saturating_sub(meter.window.chars().count() + 7).max(4);
                let filled = ((meter.percent.clamp(0.0, 100.0) / 100.0) * bar_width as f64).round() as usize;
                let bar: String =
                    "█".repeat(filled.min(bar_width)) + &"░".repeat(bar_width.saturating_sub(filled));
                lines.push(Line::from(Span::styled(
                    format!("{:<8}{bar} {:>3.0}%", meter.window, meter.percent),
                    body,
                )));
            }
        }

        // --- memory ---------------------------------------------------------
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("MEMORY", heading)));
        if input.memory.is_empty() {
            lines.push(Line::from(Span::styled("(loading)", dim)));
        } else {
            for line in &input.memory {
                for wrapped in crate::wrap_text(line, width) {
                    lines.push(Line::from(Span::styled(wrapped, body)));
                }
            }
        }

        self.version = version;
        self.width = width;
        self.lines = lines;
        self.hits = hits;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> PanelInput {
        PanelInput {
            title: "Fix the parser".into(),
            short_id: "ses_1234".into(),
            messages: 12,
            tokens: 3456,
            memory: vec!["pinned: never commit keys".into()],
            todos: vec![
                TodoEntry {
                    content: "write the test".into(),
                    status: "completed".into(),
                },
                TodoEntry {
                    content: "wire the panel".into(),
                    status: "in_progress".into(),
                },
            ],
            tools: vec![ToolEntry {
                call_id: "call_1".into(),
                name: "shell".into(),
                done: false,
                is_error: false,
            }],
            usage: vec![UsageMeter {
                window: "rolling".into(),
                percent: 42.0,
            }],
            running: true,
        }
    }

    fn text(lines: &[Line<'static>]) -> String {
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

    #[test]
    fn panel_renders_every_section() {
        let mut cache = PanelCache::new();
        let lines = cache.lines(1, 30, &input());
        let rendered = text(lines);
        for needle in [
            "Fix the parser",
            "SESSION",
            "12 messages · 3456 tokens",
            "TODOS",
            "✔ write the test",
            "▸ wire the panel",
            "TOOLS · running",
            "USAGE",
            "rolling",
            "42%",
            "MEMORY",
            "pinned: never commit keys",
        ] {
            assert!(
                rendered.contains(needle),
                "panel must show {needle:?}: {rendered}"
            );
        }
        assert!(
            !rendered.contains("SESSIONS"),
            "one session per project: there is no session picker: {rendered}"
        );
    }

    #[test]
    fn tool_rows_are_clickable() {
        let mut cache = PanelCache::new();
        cache.lines(1, 30, &input());
        let hits = cache.hits().to_vec();
        assert!(
            hits.iter()
                .any(|hit| hit.action == PanelAction::Tool("call_1".into())),
            "live tool rows must be clickable: {hits:?}"
        );
        // Every hit row must be inside the rendered area.
        let rows = cache.lines(1, 30, &input()).len();
        assert!(hits.iter().all(|hit| hit.row < rows));
    }

    #[test]
    fn rows_are_cached_until_the_version_or_width_changes() {
        let mut cache = PanelCache::new();
        let first = cache.lines(1, 30, &input()).len();
        // Same version and width: no rebuild, so the row count cannot change even
        // if the caller's input did (that is what the version counter is for).
        let mut changed = input();
        changed.todos.clear();
        assert_eq!(cache.lines(1, 30, &changed).len(), first);
        // A new version rebuilds. The TODOS section is a blank line, a heading and
        // one row per todo, so clearing two todos removes four rows.
        assert_eq!(cache.lines(2, 30, &changed).len(), first - 4);
        // A new width rebuilds too.
        assert!(cache.lines(2, 12, &changed).len() >= first - 4);
    }

    #[test]
    fn long_sections_are_capped_so_the_panel_stays_bounded() {
        let mut big = input();
        big.todos = (0..50)
            .map(|index| TodoEntry {
                content: format!("todo {index}"),
                status: "pending".into(),
            })
            .collect();
        big.tools = (0..50)
            .map(|index| ToolEntry {
                call_id: format!("call_{index}"),
                name: "shell".into(),
                done: true,
                is_error: false,
            })
            .collect();
        let mut cache = PanelCache::new();
        cache.lines(1, 30, &big);
        let rendered = {
            let lines = cache.lines(1, 30, &big);
            text(lines)
        };
        let rows: Vec<usize> = cache
            .lines(1, 30, &big)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.chars().count()).sum())
            .collect();
        assert!(
            rendered.contains("+44 more"),
            "todo overflow is summarised: {rendered}"
        );
        assert_eq!(
            cache
                .hits()
                .iter()
                .filter(|h| matches!(h.action, PanelAction::Tool(_)))
                .count(),
            MAX_TOOLS
        );
        // Every row is within the requested width so nothing wraps unexpectedly.
        for width in rows {
            assert!(width <= 30, "row wider than the panel: {width}");
        }
    }

    #[test]
    fn an_empty_panel_explains_itself_instead_of_showing_nothing() {
        let mut cache = PanelCache::new();
        let empty = PanelInput {
            title: "New session".into(),
            short_id: "ses_new".into(),
            ..Default::default()
        };
        let rendered = text(cache.lines(1, 30, &empty));
        assert!(rendered.contains("MEMORY"));
        assert!(rendered.contains("(loading)"), "{rendered}");
        assert!(rendered.contains("(no account usage yet)"), "{rendered}");
        assert!(
            !rendered.contains("SESSIONS"),
            "one session per project: no session picker: {rendered}"
        );
        assert!(cache.hits().is_empty(), "an empty panel has nothing to click");
    }

    #[test]
    fn failed_and_running_tools_are_distinguishable() {
        let mut panel = input();
        panel.tools = vec![
            ToolEntry {
                call_id: "a".into(),
                name: "shell".into(),
                done: false,
                is_error: false,
            },
            ToolEntry {
                call_id: "b".into(),
                name: "edit".into(),
                done: true,
                is_error: true,
            },
        ];
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 30, &panel));
        assert!(
            rendered.contains("…"),
            "a running tool shows the spinner mark: {rendered}"
        );
        assert!(rendered.contains("✗"), "a failed tool shows an x: {rendered}");
    }
}
