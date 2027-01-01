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

/// Lifecycle task rows listed in the panel.
///
/// Small on purpose: the chat pane and the bottom status bar carry the run's
/// detail, and the panel only has to make the current state readable at a
/// glance. Twelve keeps a whole wave visible without letting a 40-task run
/// swallow the todos and usage sections below it.
pub const MAX_LIFECYCLE_TASKS: usize = 12;

/// Glyph and style for one lifecycle task status.
///
/// `doing` is the only row that gets the accent colour: it is the one Cody
/// Reichenbach is waiting on, so it should be the thing the eye finds first.
fn lifecycle_task_glyph(status: &str, body: Style, dim: Style) -> (&'static str, Style) {
    match status {
        "done" => ("✔", dim),
        "skipped" => ("⊘", dim),
        "doing" => (
            "▸",
            Style::default().fg(pal().accent).add_modifier(Modifier::BOLD),
        ),
        _ => ("·", body),
    }
}

/// Build one section heading: the label, then a dim rule filling the width.
///
/// Every section in the panel uses this so the headings line up as a column of
/// labels on a column of rules (Cody Reichenbach's "consistent section headings
/// and dividers"). The rule is computed from display width so a heading never
/// overflows the panel and leaves the layout ragged.
fn section_heading(label: &str, width: usize) -> Line<'static> {
    let style = Style::default().fg(pal().muted).add_modifier(Modifier::BOLD);
    let used = label.chars().count();
    // One space between the label and the rule, and the rule never wraps onto a
    // second row: a panel narrower than the label simply shows the label.
    let rule = width.saturating_sub(used + 1);
    if rule == 0 {
        return Line::from(Span::styled(truncate(label, width), style));
    }
    Line::from(vec![
        Span::styled(label.to_string(), style),
        Span::styled(
            format!(" {}", "─".repeat(rule)),
            Style::default().fg(pal().border),
        ),
    ])
}

/// Widest lifecycle task id in the list, clamped so one long id cannot flatten
/// every title beside it.
fn task_id_width(tasks: &[LifecycleTaskRow]) -> usize {
    tasks
        .iter()
        .take(MAX_LIFECYCLE_TASKS)
        .map(|task| task.id.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(2, 5)
}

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

/// One task row of the lifecycle run shown in the panel.
///
/// A trimmed copy of the run's task list: the panel only ever needs the id,
/// a short title and the status glyph, so the full `ocr_lifecycle::Task`
/// (with its detail string) is never cloned per frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleTaskRow {
    /// Stable id (`t1`, `t2`, ...).
    pub id: String,
    /// Short title.
    pub title: String,
    /// `todo`, `doing`, `done` or `skipped`.
    pub status: String,
}

/// Snapshot of the workspace's current lifecycle run for the panel.
///
/// Plain data: gathered once when the panel rebuilds, never per frame, and
/// never read from disk inside `render`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleView {
    /// Phase name (`plan`, `build`, `verify`, ...).
    pub phase: String,
    /// Run status (`active`, `blocked`, `done`).
    pub status: String,
    /// Number of incomplete tasks, computed by the caller.
    pub open_tasks: usize,
    /// Total tasks in the run.
    pub total_tasks: usize,
    /// Bounded task rows.
    pub tasks: Vec<LifecycleTaskRow>,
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
    /// Current lifecycle run, when one exists for this workspace.
    ///
    /// Cody Reichenbach's rule: the panel must show the *lifecycle run's* task
    /// list, not only what `todowrite` last wrote. The snapshot is plain data
    /// so the panel stays unit-testable and never touches the filesystem
    /// itself.
    pub lifecycle: Option<LifecycleView>,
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
    /// Rows that had to be clipped to the panel width, with their complete text.
    ///
    /// Sparse and in row order: only the rows that actually overflow are kept,
    /// so a panel with nothing long to show costs one empty `Vec`. Keeping the
    /// full text here is what makes the horizontal marquee cheap — a hovered
    /// row is re-windowed from this cached string, so nothing is rebuilt and no
    /// input is re-gathered per frame.
    clipped: Vec<ClippedRow>,
}

/// One clipped row: its complete text and the style it is drawn in.
#[derive(Clone, Debug)]
struct ClippedRow {
    /// Row offset inside the panel's inner area.
    row: usize,
    /// Untruncated row text, prefix included (glyph, task id, score suffix).
    text: String,
    /// Style for the whole row.
    style: Style,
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
        self.clipped.clear();
    }

    /// How far a row can scroll sideways before its end is reached.
    ///
    /// `None` when the row is not clipped (nothing to marquee) — that is the
    /// single probe the caller needs both to decide whether a hovered row
    /// should scroll and to loop the offset. Cheap: a linear scan over the
    /// handful of clipped rows, never a rebuild.
    pub fn overflow_len(&self, row: usize, width: usize) -> Option<usize> {
        let clipped = self.clipped.iter().find(|c| c.row == row)?;
        let width = width.max(1);
        clipped
            .text
            .chars()
            .count()
            .checked_sub(width)
            .filter(|max| *max > 0)
    }

    /// The hovered row re-windowed at `offset`, or `None` when there is nothing
    /// to scroll.
    ///
    /// This is the whole marquee: one `skip`/`take` over the cached full text
    /// and one `Line` for the single hovered row. No rebuild, no input
    /// re-gather, no allocation of the other rows. `offset == 0` returns `None`
    /// so the row keeps its normal rendering (which, for a tool row, still
    /// carries its ✓/✗ status suffix) until the first step is taken.
    pub fn marquee_line(&self, row: usize, offset: usize, width: usize) -> Option<Line<'static>> {
        if offset == 0 {
            return None;
        }
        let max = self.overflow_len(row, width)?;
        let clipped = self.clipped.iter().find(|c| c.row == row)?;
        let window: String = clipped.text.chars().skip(offset.min(max)).take(width).collect();
        Some(Line::from(Span::styled(window, clipped.style)))
    }

    /// Rebuild rows and hits for the given width.
    fn rebuild(&mut self, version: u64, width: usize, input: &PanelInput) {
        let width = width.max(8);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut hits: Vec<PanelHit> = Vec::new();
        // Rows whose full text did not fit the width: kept so a hovered row can
        // be re-windowed (horizontal marquee) without rebuilding anything.
        let mut clipped: Vec<ClippedRow> = Vec::new();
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
        lines.push(section_heading("SESSION", width));
        lines.push(Line::from(Span::styled(
            format!("{} messages · {} tokens", input.messages, input.tokens),
            body,
        )));

        // --- todos ----------------------------------------------------------
        if !input.todos.is_empty() {
            lines.push(Line::from(""));
            lines.push(section_heading("TODOS", width));
            for todo in input.todos.iter().take(MAX_TODOS) {
                let style = if todo.is_done() { dim } else { body };
                let full = format!("{} {}", todo.glyph(), todo.content);
                let row = lines.len();
                if full.chars().count() > width {
                    clipped.push(ClippedRow {
                        row,
                        text: full.clone(),
                        style,
                    });
                }
                lines.push(Line::from(Span::styled(truncate(&full, width), style)));
            }
            if input.todos.len() > MAX_TODOS {
                lines.push(Line::from(Span::styled(
                    format!("+{} more", input.todos.len() - MAX_TODOS),
                    dim,
                )));
            }
        }

        // --- lifecycle run ---------------------------------------------------
        // Cody Reichenbach's rule: the panel shows the *lifecycle run's* tasks,
        // not only what `todowrite` last wrote. Phase and open counts sit in a
        // one-line header so a long run still fits the panel; the rows below are
        // compact "t1 ▸ title" lines with a status glyph.
        if let Some(run) = &input.lifecycle {
            lines.push(Line::from(""));
            // Phase first (that is what tells Cody Reichenbach where the run is),
            // then the done/total counter so the rule line carries the progress
            // instead of a separate row.
            lines.push(section_heading(
                &format!(
                    "LIFECYCLE · {} · {}/{}",
                    run.phase,
                    run.total_tasks.saturating_sub(run.open_tasks),
                    run.total_tasks
                ),
                width,
            ));
            // Pad the id column to the widest id in this view so the titles start
            // on one vertical line and the rows scan as a table.
            let id_width = task_id_width(&run.tasks);
            for task in run.tasks.iter().take(MAX_LIFECYCLE_TASKS) {
                let (glyph, style) = lifecycle_task_glyph(&task.status, body, dim);
                let full = format!(
                    "{glyph} {:<id_width$} {}",
                    task.id,
                    task.title,
                    id_width = id_width
                );
                let row = lines.len();
                if full.chars().count() > width {
                    clipped.push(ClippedRow {
                        row,
                        text: full.clone(),
                        style,
                    });
                }
                lines.push(Line::from(Span::styled(truncate(&full, width), style)));
            }
            if run.total_tasks > run.tasks.len().min(MAX_LIFECYCLE_TASKS) {
                let hidden = run.total_tasks - run.tasks.len().min(MAX_LIFECYCLE_TASKS);
                lines.push(Line::from(Span::styled(format!("+{hidden} more"), dim)));
            }
        }

        // --- live tool tree -------------------------------------------------
        if !input.tools.is_empty() {
            lines.push(Line::from(""));
            lines.push(section_heading(
                if input.running {
                    "TOOLS · running"
                } else {
                    "TOOLS"
                },
                width,
            ));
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
                // Keep the trailing ✓/✗ status suffix visible in the normal
                // rendering, but record the full untruncated label so the hover
                // marquee can scroll the whole thing (suffix included) sideways.
                let name = display_tool_name(&tool.name);
                let clipped_name = truncate(&name, width.saturating_sub(5));
                let label = format!("{glyph} {clipped_name} {status}");
                let row = lines.len();
                let full = format!("{glyph} {name} {status}");
                if full.chars().count() > width {
                    clipped.push(ClippedRow {
                        row,
                        text: full,
                        style,
                    });
                }
                hits.push(PanelHit {
                    row,
                    action: PanelAction::Tool(tool.call_id.clone()),
                });
                lines.push(Line::from(Span::styled(label, style)));
            }
        }

        // --- usage meter ----------------------------------------------------
        lines.push(Line::from(""));
        lines.push(section_heading("USAGE", width));
        if input.usage.is_empty() {
            lines.push(Line::from(Span::styled("(no account usage yet)", dim)));
        } else {
            for meter in input.usage.iter().take(3) {
                // The meter is a table row too: an eight-column label, the bar,
                // then a right-aligned percentage. The bar takes whatever the
                // other two columns leave over so the row always fits the panel
                // — the old fixed floor of four cells could overflow a narrow
                // panel and wrap the whole layout.
                let percent = format!("{:>3.0}%", meter.percent.clamp(0.0, 100.0));
                let label_width = meter.window.chars().count().max(8).min(width);
                let bar_width = width.saturating_sub(label_width + percent.chars().count() + 2);
                if bar_width == 0 {
                    lines.push(Line::from(Span::styled(
                        truncate(&format!("{} {percent}", meter.window), width),
                        body,
                    )));
                    continue;
                }
                let filled = ((meter.percent.clamp(0.0, 100.0) / 100.0) * bar_width as f64).round() as usize;
                let bar: String =
                    "█".repeat(filled.min(bar_width)) + &"░".repeat(bar_width.saturating_sub(filled));
                lines.push(Line::from(Span::styled(
                    format!(
                        "{:<label_width$}{bar} {percent}",
                        meter.window,
                        label_width = label_width
                    ),
                    body,
                )));
            }
        }

        // --- memory ---------------------------------------------------------
        lines.push(Line::from(""));
        lines.push(section_heading("MEMORY", width));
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
        self.clipped = clipped;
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
            lifecycle: Some(LifecycleView {
                phase: "build".into(),
                status: "active".into(),
                open_tasks: 2,
                total_tasks: 3,
                tasks: vec![
                    LifecycleTaskRow {
                        id: "t1".into(),
                        title: "Terminal window title".into(),
                        status: "done".into(),
                    },
                    LifecycleTaskRow {
                        id: "t2".into(),
                        title: "Bash alias before the gate".into(),
                        status: "doing".into(),
                    },
                    LifecycleTaskRow {
                        id: "t3".into(),
                        title: "Loop safeguards".into(),
                        status: "todo".into(),
                    },
                ],
            }),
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

    /// The panel must show the workspace's *lifecycle run* tasks, not only what
    /// `todowrite` last wrote, and a `doing` row must be visually distinct.
    #[test]
    fn the_lifecycle_run_shows_its_phase_counts_and_task_rows() {
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 34, &input()));
        assert!(
            rendered.contains("LIFECYCLE · build"),
            "the run's phase is in the header: {rendered}"
        );
        assert!(
            rendered.contains("1/3"),
            "done/total counts are shown on the rule: {rendered}"
        );
        for id in ["t1", "t2", "t3"] {
            assert!(rendered.contains(id), "task {id} is listed: {rendered}");
        }
        assert!(
            rendered.contains("Terminal window title"),
            "task titles are truncated to the panel, not dropped: {rendered}"
        );
    }

    /// The lifecycle rows are a table: the id column is padded to the widest id
    /// so every title starts on the same column, and the status glyph leads.
    #[test]
    fn lifecycle_rows_align_their_id_column() {
        let mut panel = input();
        panel.lifecycle = Some(LifecycleView {
            phase: "build".into(),
            status: "active".into(),
            open_tasks: 2,
            total_tasks: 3,
            tasks: vec![
                LifecycleTaskRow {
                    id: "t1".into(),
                    title: "first".into(),
                    status: "done".into(),
                },
                LifecycleTaskRow {
                    id: "t10".into(),
                    title: "tenth".into(),
                    status: "todo".into(),
                },
            ],
        });
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 40, &panel));
        // "✔ t1  first" and "· t10 tenth": the title column starts at the same
        // offset because the id is padded to the widest id (`t10`, 3 chars).
        assert!(rendered.contains("✔ t1  first"), "{rendered}");
        assert!(rendered.contains("· t10 tenth"), "{rendered}");
        let title_columns: Vec<usize> = ["first", "tenth"]
            .iter()
            .map(|title| {
                let line = rendered
                    .lines()
                    .find(|line| line.ends_with(title))
                    .expect("title row rendered");
                // Character offset, not byte offset: the status glyph is
                // multi-byte, so `find` would compare apples to oranges.
                line[..line.find(title).expect("title in row")].chars().count()
            })
            .collect();
        assert_eq!(
            title_columns[0], title_columns[1],
            "titles start on one column: {rendered}"
        );
    }

    /// Every section heading is a label followed by a dim rule that fills the
    /// panel, so the headings line up as one column of rules.
    #[test]
    fn every_section_heading_carries_a_rule_to_the_panel_edge() {
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 34, &input()));
        for label in ["SESSION", "TODOS", "LIFECYCLE", "TOOLS", "USAGE", "MEMORY"] {
            let line = rendered
                .lines()
                .find(|line| line.starts_with(label))
                .unwrap_or_else(|| panic!("{label} heading rendered: {rendered}"));
            assert!(line.contains('─'), "{label} heading carries a rule: {line:?}");
            assert_eq!(
                line.chars().count(),
                34,
                "{label} heading fills the panel width: {line:?}"
            );
        }
    }

    #[test]
    fn a_long_run_is_capped_with_a_more_marker() {
        let mut panel = input();
        panel.lifecycle = Some(LifecycleView {
            phase: "build".into(),
            status: "active".into(),
            open_tasks: 40,
            total_tasks: 40,
            tasks: (0..MAX_LIFECYCLE_TASKS)
                .map(|i| LifecycleTaskRow {
                    id: format!("t{}", i + 1),
                    title: "a task".into(),
                    status: "todo".into(),
                })
                .collect(),
        });
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 34, &panel));
        assert!(
            rendered.contains(&format!("+{} more", 40 - MAX_LIFECYCLE_TASKS)),
            "the capped overflow is summarised: {rendered}"
        );
    }

    /// A workspace with no run must not render an empty LIFECYCLE section.
    #[test]
    fn no_lifecycle_run_renders_no_section() {
        let mut panel = input();
        panel.lifecycle = None;
        let mut cache = PanelCache::new();
        let rendered = text(cache.lines(1, 34, &panel));
        assert!(!rendered.contains("LIFECYCLE"), "no run, no section: {rendered}");
    }

    /// A row wider than the panel must report its overflow so the caller knows to
    /// marquee it, and a row that fits must report nothing.
    #[test]
    fn a_clipped_row_reports_its_overflow_and_a_fitting_row_reports_none() {
        let mut cache = PanelCache::new();
        let mut panel = input();
        panel.lifecycle = Some(LifecycleView {
            phase: "build".into(),
            status: "active".into(),
            open_tasks: 1,
            total_tasks: 1,
            tasks: vec![LifecycleTaskRow {
                id: "t1".into(),
                title: "a task title far too long to fit in a narrow panel".into(),
                status: "doing".into(),
            }],
        });
        let row = {
            let lines = cache.lines(1, 20, &panel);
            lines
                .iter()
                .position(|line| text(std::slice::from_ref(line)).contains("t1"))
                .expect("lifecycle row rendered")
        };
        let overflow = cache
            .overflow_len(row, 20)
            .expect("a truncated row reports its overflow");
        assert!(overflow > 0, "overflow is positive: {overflow}");
        // A row that fits (the short_id is short at this width) reports nothing.
        let short = {
            let lines = cache.lines(1, 20, &panel);
            lines
                .iter()
                .position(|line| text(std::slice::from_ref(line)).contains("ses_1234"))
                .expect("short id row rendered")
        };
        assert_eq!(cache.overflow_len(short, 20), None);
    }

    /// The marquee window is the cached full text shifted by `offset`, so the
    /// hovered row advances through its whole text without a rebuild.
    #[test]
    fn the_marquee_window_advances_through_the_full_row_text() {
        let mut cache = PanelCache::new();
        let mut panel = input();
        panel.lifecycle = Some(LifecycleView {
            phase: "build".into(),
            status: "active".into(),
            open_tasks: 1,
            total_tasks: 1,
            tasks: vec![LifecycleTaskRow {
                id: "t1".into(),
                title: "0123456789abcdefghijklmnopqrstuvwxyz".into(),
                status: "doing".into(),
            }],
        });
        let lines = cache.lines(1, 20, &panel);
        let row = lines
            .iter()
            .position(|line| text(std::slice::from_ref(line)).contains("t1"))
            .expect("lifecycle row rendered");

        // offset 0 keeps the normal rendering (so a tool row keeps its suffix).
        assert!(cache.marquee_line(row, 0, 20).is_none());

        let first = cache.marquee_line(row, 1, 20).expect("offset 1 window");
        let last = cache.marquee_line(row, 999, 20).expect("deep offset window");
        let first_text = text(std::slice::from_ref(&first));
        let last_text = text(std::slice::from_ref(&last));
        assert_ne!(first_text, last_text, "the window advances");
        assert!(
            last_text.ends_with("z"),
            "the window reaches the end of the full text: {last_text}"
        );
        for window in [&first_text, &last_text] {
            assert!(
                window.chars().count() <= 20,
                "the window never exceeds the panel width: {window}"
            );
        }
    }

    /// Hovering a row that fits must not produce a marquee window at all.
    #[test]
    fn a_fitting_row_has_no_marquee_window() {
        let mut cache = PanelCache::new();
        let panel = input();
        let lines = cache.lines(1, 20, &panel);
        let row = lines
            .iter()
            .position(|line| text(std::slice::from_ref(line)).contains("ses_1234"))
            .expect("short id row rendered");
        assert!(cache.marquee_line(row, 3, 20).is_none());
    }
}
