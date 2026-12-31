//! Modal dialogs for `ocr`: a dialog stack, a fuzzy-filtered item list and the
//! command table shared by the command palette (`Ctrl+P`) and `/` autocomplete.
//!
//! Dialogs are pure data plus selection/filter logic here; `lib.rs` renders them and
//! maps a chosen item onto a TUI action. The shape mirrors upstream OpenCode's
//! `DialogSelect` (filter row, grouped rows, a marker for the current value and a
//! footer with key hints) without pulling in any new dependency.

use std::fmt;

/// What a dialog lists and what selecting an item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DialogKind {
    /// Fuzzy-filtered command palette (`Ctrl+P`, `/commands`).
    CommandPalette,
    /// Built-in and markdown agents (`/agent`, `<leader>a`).
    AgentPicker,
    /// Model catalog grouped by provider (`/models`, `<leader>m`).
    ModelPicker,
    /// Stored sessions (`/sessions`, `<leader>l`).
    SessionPicker,
    /// Bundled themes with live preview (`/theme`, `<leader>t`).
    ThemePicker,
}

impl DialogKind {
    /// Dialog box width in columns, following OpenCode's dialog sizes
    /// (medium 60, large 88, xlarge 116) clamped to the terminal.
    pub fn width(self) -> u16 {
        match self {
            DialogKind::CommandPalette => 88,
            DialogKind::AgentPicker => 64,
            DialogKind::ModelPicker => 88,
            DialogKind::SessionPicker => 116,
            DialogKind::ThemePicker => 60,
        }
    }

    /// Text shown in the dialog title bar.
    pub fn title(self) -> &'static str {
        match self {
            DialogKind::CommandPalette => "Commands",
            DialogKind::AgentPicker => "Agents",
            DialogKind::ModelPicker => "Models",
            DialogKind::SessionPicker => "Sessions",
            DialogKind::ThemePicker => "Themes",
        }
    }
}

/// One row in a dialog.
#[derive(Clone, Debug)]
pub struct DialogItem {
    /// Selection value: command id, agent name, `provider/model`, session id or theme name.
    pub id: String,
    /// Primary label.
    pub title: String,
    /// Secondary muted text on the same row.
    pub description: String,
    /// Group header shown above the first row of each group.
    pub group: String,
    /// Marks the currently active value (gutter dot).
    pub current: bool,
    /// Right-aligned key hint (slash command or keybind badge).
    pub shortcut: String,
}

/// A dialog instance on the stack.
#[derive(Clone, Debug)]
pub struct Dialog {
    /// What this dialog lists.
    pub kind: DialogKind,
    /// Current filter text.
    pub filter: String,
    /// Selected row index into [`Dialog::visible`].
    pub selected: usize,
    /// Rows in source order.
    pub items: Vec<DialogItem>,
    /// Theme active when the theme picker opened, restored on cancel.
    pub theme_original: Option<usize>,
    /// First visible row (keeps the selection in view).
    pub scroll: usize,
}

impl Dialog {
    /// Build a dialog of `kind` from its rows.
    pub fn new(kind: DialogKind, items: Vec<DialogItem>) -> Self {
        Self {
            kind,
            filter: String::new(),
            selected: 0,
            items,
            theme_original: None,
            scroll: 0,
        }
    }

    /// Indices of rows that survive the current filter, in source order.
    pub fn visible(&self) -> Vec<usize> {
        if self.filter.trim().is_empty() {
            return (0..self.items.len()).collect();
        }
        let mut scored: Vec<(i32, usize)> = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let haystack = format!("{} {} {} {}", item.title, item.description, item.group, item.id);
            if let Some(score) = fuzzy_score(&self.filter, &haystack) {
                scored.push((score, index));
            }
        }
        // Best score first, then source order so group headers stay stable.
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.into_iter().map(|(_, index)| index).collect()
    }

    /// Currently selected row, if any.
    pub fn selected_item(&self) -> Option<&DialogItem> {
        let visible = self.visible();
        visible.get(self.selected).map(|index| &self.items[*index])
    }

    /// Move the selection by `delta` rows, wrapping at both ends.
    pub fn move_selection(&mut self, delta: isize) {
        let total = self.visible().len();
        if total == 0 {
            self.selected = 0;
            return;
        }
        let current = self.selected.min(total - 1) as isize;
        let next = (current + delta).rem_euclid(total as isize);
        self.selected = next as usize;
    }

    /// Clamp the selection after the filter changed, preferring the first row.
    pub fn reset_selection(&mut self) {
        self.selected = 0;
        self.scroll = 0;
    }

    /// Append one filter character.
    pub fn push_char(&mut self, ch: char) {
        self.filter.push(ch);
        self.reset_selection();
    }

    /// Remove the last filter character.
    pub fn pop_char(&mut self) {
        if self.filter.pop().is_some() {
            self.reset_selection();
        }
    }
}

/// Subsequence fuzzy match returning a score (higher is better) or `None`.
///
/// Matching is case-insensitive over the whole haystack, preferring consecutive and
/// word-start matches. It is deliberately tiny: no allocations beyond the lowercased
/// buffers, no regex, no dependency.
pub fn fuzzy_score(query: &str, haystack: &str) -> Option<i32> {
    let query: Vec<char> = query
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !c.is_whitespace())
        .collect();
    if query.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = haystack.chars().flat_map(char::to_lowercase).collect();
    let mut score = 0i32;
    let mut pos = 0usize;
    let mut last: Option<usize> = None;
    for wanted in query {
        let found = hay[pos..].iter().position(|c| *c == wanted)?;
        let at = pos + found;
        score += 10;
        if at == 0 || matches!(hay.get(at - 1), Some(' ' | '-' | '_' | '/' | '.')) {
            score += 12;
        }
        if let Some(previous) = last {
            if at == previous + 1 {
                score += 8;
            }
        }
        last = Some(at);
        pos = at + 1;
    }
    // Slightly prefer shorter labels when scores would otherwise tie.
    Some(score - hay.len() as i32 / 12)
}

/// One entry in the command table (palette row + `/` completion + slash command help).
#[derive(Clone, Copy, Debug)]
pub struct CommandSpec {
    /// Stable command id (matches OpenCode ids where one exists).
    pub id: &'static str,
    /// Palette title and `/` completion description.
    pub title: &'static str,
    /// One-line description shown next to the title.
    pub description: &'static str,
    /// Palette group header.
    pub category: &'static str,
    /// Extra keywords the fuzzy filter should match.
    pub keywords: &'static [&'static str],
    /// Slash command that triggers the same action (empty when there is none).
    pub slash: &'static str,
    /// Keybind id whose spec is shown as the row shortcut.
    pub keybind: &'static str,
}

/// Every command reachable from the palette. Order defines palette groups.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        id: "session.new",
        title: "New session",
        description: "Start a fresh conversation",
        category: "Session",
        keywords: &["clear", "reset"],
        slash: "/new",
        keybind: "session.new",
    },
    CommandSpec {
        id: "session.list",
        title: "Switch session",
        description: "Open a stored session",
        category: "Session",
        keywords: &["sessions", "resume", "history", "load"],
        slash: "/sessions",
        keybind: "session.list",
    },
    CommandSpec {
        id: "session.rename",
        title: "Rename session",
        description: "Set the session title",
        category: "Session",
        keywords: &["title", "name"],
        slash: "/title",
        keybind: "",
    },
    CommandSpec {
        id: "session.usage",
        title: "Show token usage",
        description: "Tokens spent on this session and the last turn",
        category: "Session",
        keywords: &["tokens", "cost", "usage"],
        slash: "/usage",
        keybind: "",
    },
    CommandSpec {
        id: "model.list",
        title: "Switch model",
        description: "Pick a model from the catalog",
        category: "Agent",
        keywords: &["model", "provider", "llm"],
        slash: "/models",
        keybind: "model.list",
    },
    CommandSpec {
        id: "agent.list",
        title: "Switch agent",
        description: "Pick the active lifecycle agent",
        category: "Agent",
        keywords: &["agent", "autopilot", "plan", "review"],
        slash: "/agent",
        keybind: "agent.list",
    },
    CommandSpec {
        id: "agent.cycle",
        title: "Cycle agent",
        description: "Jump to the next built-in agent",
        category: "Agent",
        keywords: &["agent", "next", "tab"],
        slash: "",
        keybind: "agent.cycle",
    },
    CommandSpec {
        id: "theme.switch",
        title: "Switch theme",
        description: "Preview and apply a bundled palette",
        category: "Theme",
        keywords: &["theme", "colors", "palette", "appearance"],
        slash: "/theme",
        keybind: "theme.switch",
    },
    CommandSpec {
        id: "app.toggle_verbose",
        title: "Toggle verbose view",
        description: "Full thinking and tool output, or compact previews",
        category: "View",
        keywords: &["verbose", "thinking", "detail", "compact"],
        slash: "/verbose",
        keybind: "",
    },
    CommandSpec {
        id: "app.toggle_sidebar",
        title: "Toggle sidebar",
        description: "Show or hide memory and recent sessions",
        category: "View",
        keywords: &["sidebar", "panel", "memory"],
        slash: "",
        keybind: "",
    },
    CommandSpec {
        id: "app.help",
        title: "Show help",
        description: "Slash commands, keys and editor bindings",
        category: "View",
        keywords: &["help", "keys", "shortcuts"],
        slash: "/help",
        keybind: "",
    },
    CommandSpec {
        id: "app.compact",
        title: "Explain compaction",
        description: "How automatic context compaction works",
        category: "View",
        keywords: &["compact", "context", "tokens"],
        slash: "/compact",
        keybind: "",
    },
    CommandSpec {
        id: "memory.status",
        title: "Memory status",
        description: "Project memory counts and lifecycle state",
        category: "Memory",
        keywords: &["memory", "status", "sqlite"],
        slash: "/memory status",
        keybind: "",
    },
    CommandSpec {
        id: "memory.recap",
        title: "Memory recap",
        description: "Render the injected memory + lifecycle digest",
        category: "Memory",
        keywords: &["memory", "recap", "digest"],
        slash: "/memory recap",
        keybind: "",
    },
    CommandSpec {
        id: "memory.sync",
        title: "Sync lifecycle memory",
        description: "Re-read lifecycle artifacts into memory",
        category: "Memory",
        keywords: &["memory", "sync", "lifecycle"],
        slash: "/memory sync",
        keybind: "",
    },
    CommandSpec {
        id: "command.palette.show",
        title: "Show command palette",
        description: "Search every command",
        category: "System",
        keywords: &["palette", "commands", "search"],
        slash: "/commands",
        keybind: "command_list",
    },
    CommandSpec {
        id: "app.quit",
        title: "Quit",
        description: "Exit ocr",
        category: "System",
        keywords: &["exit", "close", "quit"],
        slash: "/quit",
        keybind: "",
    },
];

/// Slash commands offered by `/` autocomplete, in display order.
pub const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "show help and key bindings"),
    ("/new", "start a new session"),
    ("/agent", "switch agent: /agent <name>"),
    ("/models", "pick a model from the catalog"),
    ("/model", "switch model: /model provider/model"),
    ("/sessions", "pick a stored session"),
    ("/theme", "pick a theme: /theme <name>"),
    ("/title", "show or rename this session"),
    ("/usage", "token usage"),
    ("/verbose", "toggle full thinking and tool output"),
    ("/memory", "memory commands: status|recap|remember|search|sync"),
    ("/compact", "how automatic context compaction works"),
    ("/commands", "open the command palette"),
    ("/quit", "quit ocr"),
    ("/exit", "quit ocr"),
];

impl fmt::Display for Dialog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}({:?})", self.kind, self.filter)
    }
}

/// One `/` autocomplete candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashCandidate {
    /// Full slash command including the leading `/`.
    pub command: String,
    /// Short description shown beside it.
    pub description: String,
}

/// Candidates for a partially typed slash command, best match first.
///
/// Returns an empty list once the user typed a space (the argument is free text) or
/// when the prompt does not start with `/`.
pub fn slash_candidates(input: &str) -> Vec<SlashCandidate> {
    if !input.starts_with('/') || input.contains(char::is_whitespace) {
        return Vec::new();
    }
    let mut scored: Vec<(i32, usize)> = Vec::new();
    for (index, (command, _)) in SLASH_COMMANDS.iter().enumerate() {
        // Match on the command name without the leading slash so `h` finds `/help`.
        if let Some(score) = fuzzy_score(&input[1..], command.trim_start_matches('/')) {
            scored.push((score, index));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .map(|(_, index)| SlashCandidate {
            command: SLASH_COMMANDS[index].0.to_string(),
            description: SLASH_COMMANDS[index].1.to_string(),
        })
        .collect()
}

/// Palette rows from the command table, with shortcuts resolved from keybinds.
pub fn command_items(keybind_spec: impl Fn(&str) -> Option<String>) -> Vec<DialogItem> {
    COMMANDS
        .iter()
        .map(|command| {
            let key = keybind_spec(command.keybind).unwrap_or_default();
            let slash = command.slash.to_string();
            DialogItem {
                id: command.id.to_string(),
                title: command.title.to_string(),
                description: command.description.to_string(),
                group: command.category.to_string(),
                current: false,
                shortcut: if !key.is_empty() {
                    key
                } else if !slash.is_empty() && slash != "/help" {
                    slash
                } else {
                    String::new()
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn palette() -> Dialog {
        Dialog::new(
            DialogKind::CommandPalette,
            command_items(|id| Some(format!("key:{id}"))),
        )
    }

    #[test]
    fn fuzzy_matches_subsequences_preferring_word_starts() {
        assert!(fuzzy_score("ss", "Switch session").is_some());
        assert!(fuzzy_score("zzz", "Switch session").is_none());
        assert!(fuzzy_score("", "anything").is_some());
        let start = fuzzy_score("s", "Session").unwrap();
        let inner = fuzzy_score("s", "Usage").unwrap();
        assert!(
            start > inner,
            "word-start match should outrank inner: {start} vs {inner}"
        );
    }

    #[test]
    fn palette_filters_groups_and_navigates() {
        let mut dialog = palette();
        assert_eq!(dialog.visible().len(), COMMANDS.len());
        dialog.push_char('t');
        dialog.push_char('h');
        dialog.push_char('e');
        let visible = dialog.visible();
        assert!(!visible.is_empty());
        assert!(
            visible
                .iter()
                .any(|index| dialog.items[*index].id == "theme.switch"),
            "theme command should match 'the'"
        );
        assert_eq!(dialog.selected, 0);
        let total = dialog.visible().len();
        dialog.move_selection(-1);
        assert_eq!(dialog.selected, total - 1, "moving up wraps to the end");
        dialog.move_selection(1);
        assert_eq!(dialog.selected, 0, "moving down wraps to the start");
        dialog.pop_char();
        dialog.pop_char();
        dialog.pop_char();
        assert_eq!(dialog.filter, "");
        assert_eq!(dialog.visible().len(), COMMANDS.len());
        // Every command has a unique id and a category.
        let mut ids: Vec<&str> = COMMANDS.iter().map(|c| c.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), COMMANDS.len());
        assert!(COMMANDS.iter().all(|c| !c.category.is_empty()));
    }

    #[test]
    fn slash_candidates_complete_commands_and_stop_after_a_space() {
        let candidates = slash_candidates("/he");
        assert_eq!(candidates.first().unwrap().command, "/help");
        assert!(slash_candidates("/agent explore").is_empty());
        assert!(slash_candidates("hello").is_empty());
        assert!(slash_candidates("/").len() >= 10);
        assert_eq!(slash_candidates("/the").first().unwrap().command, "/theme");
        assert_eq!(slash_candidates("/hel").first().unwrap().command, "/help");
    }
}
