//! Configurable key bindings for the `ocr` TUI.
//!
//! OpenCode exposes a `keybinds` object in its config (`config/keybind.ts`) where keys are
//! command ids and values are key specs such as `"ctrl+p"`, `"shift+tab"` or `"<leader>a"`.
//! `ocr` implements the same shape for the commands the TUI actually has, with upstream's
//! defaults (leader `ctrl+x`, palette `ctrl+p`, agent cycle `shift+tab`) plus a few
//! discoverable leader bindings for the new pickers.
//!
//! A key spec is a comma-separated list of alternatives, each a whitespace-separated chord
//! sequence. `<leader>` expands to the `leader` binding. Chords are modifier names
//! (`ctrl`, `shift`, `alt`) plus a key name (`p`, `space`, `tab`, `enter`, `esc`, `up`, ...).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::BTreeMap;
use std::fmt;

/// A single normalized key (no modifiers).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyName {
    /// Printable character, lowercased for letters.
    Char(char),
    /// Space bar.
    Space,
    /// Tab key.
    Tab,
    /// Enter / Return.
    Enter,
    /// Escape.
    Esc,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Home key.
    Home,
    /// End key.
    End,
    /// Page up.
    PageUp,
    /// Page down.
    PageDown,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
}

impl fmt::Display for KeyName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeyName::Char(' ') => write!(f, "space"),
            KeyName::Char(c) => write!(f, "{c}"),
            KeyName::Space => write!(f, "space"),
            KeyName::Tab => write!(f, "tab"),
            KeyName::Enter => write!(f, "enter"),
            KeyName::Esc => write!(f, "esc"),
            KeyName::Up => write!(f, "up"),
            KeyName::Down => write!(f, "down"),
            KeyName::Left => write!(f, "left"),
            KeyName::Right => write!(f, "right"),
            KeyName::Home => write!(f, "home"),
            KeyName::End => write!(f, "end"),
            KeyName::PageUp => write!(f, "pageup"),
            KeyName::PageDown => write!(f, "pagedown"),
            KeyName::Backspace => write!(f, "backspace"),
            KeyName::Delete => write!(f, "delete"),
        }
    }
}

/// One key chord: a key plus exact modifier state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    /// Normalized key.
    pub key: KeyName,
    /// Control held.
    pub ctrl: bool,
    /// Shift held.
    pub shift: bool,
    /// Alt/Meta held.
    pub alt: bool,
}

impl fmt::Display for Chord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            write!(f, "ctrl+")?;
        }
        if self.alt {
            write!(f, "alt+")?;
        }
        if self.shift {
            write!(f, "shift+")?;
        }
        write!(f, "{}", self.key)
    }
}

impl Chord {
    /// Build a chord with no modifiers.
    pub fn plain(key: KeyName) -> Self {
        Self {
            key,
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    /// Normalize a crossterm key event so terminal quirks (BackTab, upper-case
    /// characters carrying SHIFT) map onto the same chord.
    pub fn from_event(event: &KeyEvent) -> Option<Self> {
        let mods = event.modifiers;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        let alt = mods.contains(KeyModifiers::ALT);
        let mut shift = mods.contains(KeyModifiers::SHIFT);
        let key = match event.code {
            KeyCode::Char(' ') => KeyName::Space,
            KeyCode::Char(c) => {
                if c.is_ascii_uppercase() {
                    // Many terminals report shift as an upper-case character.
                    shift = true;
                }
                KeyName::Char(c.to_ascii_lowercase())
            }
            KeyCode::Tab => KeyName::Tab,
            // crossterm reports Shift+Tab as BackTab; normalize onto tab+shift.
            KeyCode::BackTab => {
                shift = true;
                KeyName::Tab
            }
            KeyCode::Enter => KeyName::Enter,
            KeyCode::Esc => KeyName::Esc,
            KeyCode::Up => KeyName::Up,
            KeyCode::Down => KeyName::Down,
            KeyCode::Left => KeyName::Left,
            KeyCode::Right => KeyName::Right,
            KeyCode::Home => KeyName::Home,
            KeyCode::End => KeyName::End,
            KeyCode::PageUp => KeyName::PageUp,
            KeyCode::PageDown => KeyName::PageDown,
            KeyCode::Backspace => KeyName::Backspace,
            KeyCode::Delete => KeyName::Delete,
            _ => return None,
        };
        Some(Self {
            key,
            ctrl,
            shift,
            alt,
        })
    }

    /// Parse one chord such as `ctrl+p` or `shift+tab`.
    pub fn parse(spec: &str) -> Option<Self> {
        let mut parts = spec.split('+').peekable();
        let mut ctrl = false;
        let mut shift = false;
        let mut alt = false;
        let mut key: Option<KeyName> = None;
        while let Some(part) = parts.next() {
            let token = part.trim().to_lowercase();
            if token.is_empty() {
                return None;
            }
            if parts.peek().is_some() {
                match token.as_str() {
                    "ctrl" | "control" => ctrl = true,
                    "shift" => shift = true,
                    "alt" | "opt" | "option" | "meta" => alt = true,
                    _ => return None,
                }
                continue;
            }
            key = Some(match token.as_str() {
                "space" => KeyName::Space,
                "tab" => KeyName::Tab,
                "enter" | "return" | "cr" => KeyName::Enter,
                "esc" | "escape" => KeyName::Esc,
                "up" => KeyName::Up,
                "down" => KeyName::Down,
                "left" => KeyName::Left,
                "right" => KeyName::Right,
                "home" => KeyName::Home,
                "end" => KeyName::End,
                "pageup" | "pgup" => KeyName::PageUp,
                "pagedown" | "pgdn" => KeyName::PageDown,
                "backspace" | "bs" => KeyName::Backspace,
                "delete" | "del" => KeyName::Delete,
                other => {
                    let mut chars = other.chars();
                    let c = chars.next()?;
                    if chars.next().is_some() {
                        return None;
                    }
                    KeyName::Char(c)
                }
            });
        }
        Some(Self {
            key: key?,
            ctrl,
            shift,
            alt,
        })
    }
}

/// Binding ids the TUI knows how to dispatch.
pub const BINDING_DEFAULTS: &[(&str, &str)] = &[
    ("leader", "ctrl+x"),
    ("command_list", "ctrl+p"),
    ("agent.list", "<leader>a"),
    ("agent.cycle", "shift+tab"),
    ("model.list", "<leader>m"),
    ("session.list", "<leader>l"),
    ("session.new", "<leader>n"),
    ("theme.switch", "<leader>t"),
];

/// Resolved key bindings: command id -> list of chord sequences.
#[derive(Clone, Debug)]
pub struct Keybinds {
    bindings: BTreeMap<String, Vec<Vec<Chord>>>,
    specs: BTreeMap<String, String>,
}

/// Outcome of matching a chord sequence against the binding table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BindingMatch {
    /// The sequence completes this command id.
    Action(&'static str),
    /// The sequence is a prefix of at least one binding; keep waiting for a key.
    Pending,
    /// Nothing matches; the sequence should be dropped and keys handled normally.
    Miss,
}

impl Default for Keybinds {
    fn default() -> Self {
        Self::from_config(&BTreeMap::new())
    }
}

impl Keybinds {
    /// Build resolved bindings from `keybinds` config overrides on top of the defaults.
    ///
    /// Unknown ids and unparseable specs are ignored (OpenCode also ignores unknown keys).
    pub fn from_config(overrides: &BTreeMap<String, String>) -> Self {
        let mut raw: BTreeMap<String, String> = BINDING_DEFAULTS
            .iter()
            .map(|(id, spec)| (id.to_string(), spec.to_string()))
            .collect();
        for (id, spec) in overrides {
            if raw.contains_key(id) {
                raw.insert(id.clone(), spec.clone());
            }
        }
        // Expand `<leader>` once the leader binding itself is known.
        let leader = raw
            .get("leader")
            .and_then(|spec| spec.split(',').next())
            .map(str::to_string)
            .unwrap_or_else(|| "ctrl+x".to_string());
        let mut bindings = BTreeMap::new();
        let mut specs = BTreeMap::new();
        for (id, spec) in &raw {
            if id == "leader" {
                continue;
            }
            let expanded = spec.replace("<leader>", &format!("{leader} "));
            let sequences = parse_spec(&expanded);
            if sequences.is_empty() {
                continue;
            }
            specs.insert(id.clone(), expanded.trim().to_string());
            bindings.insert(id.clone(), sequences);
        }
        Self { bindings, specs }
    }

    /// Human-readable spec for a binding id (for palette badges and help).
    pub fn spec(&self, id: &str) -> Option<&str> {
        self.specs.get(id).map(String::as_str)
    }

    /// Match a chord sequence against every binding.
    pub fn classify(&self, sequence: &[Chord]) -> BindingMatch {
        if sequence.is_empty() {
            return BindingMatch::Miss;
        }
        let mut pending = false;
        for (id, sequences) in &self.bindings {
            for binding in sequences {
                if binding.as_slice() == sequence {
                    if let Some(action) = action_id(id) {
                        return BindingMatch::Action(action);
                    }
                } else if binding.len() > sequence.len() && binding[..sequence.len()] == *sequence {
                    pending = true;
                }
            }
        }
        if pending {
            BindingMatch::Pending
        } else {
            BindingMatch::Miss
        }
    }
}

/// Map a binding id to a `'static` action name so `BindingMatch` stays cheap.
fn action_id(id: &str) -> Option<&'static str> {
    BINDING_DEFAULTS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(known, _)| *known)
}

/// Parse a key spec into alternative chord sequences.
pub fn parse_spec(spec: &str) -> Vec<Vec<Chord>> {
    let mut out = Vec::new();
    for alternative in spec.split(',') {
        let chords: Vec<Chord> = alternative.split_whitespace().filter_map(Chord::parse).collect();
        if chords.is_empty() {
            continue;
        }
        // Every chord token must parse; a half-parsed binding would fire unpredictably.
        if chords.len() == alternative.split_whitespace().count() {
            out.push(chords);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chords_and_sequences_with_leader_expansion() {
        let binds = Keybinds::default();
        let chord = Chord::parse("ctrl+p").unwrap();
        assert_eq!(binds.classify(&[chord]), BindingMatch::Action("command_list"));
        // Leader expands to ctrl+x, so <leader>a is a two-chord sequence.
        let leader = Chord::parse("ctrl+x").unwrap();
        let a = Chord::parse("a").unwrap();
        assert_eq!(binds.classify(&[leader]), BindingMatch::Pending);
        assert_eq!(binds.classify(&[leader, a]), BindingMatch::Action("agent.list"));
        // Shift+Tab and a BackTab event normalize onto the same chord.
        let backtab = KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE);
        let chord = Chord::from_event(&backtab).unwrap();
        assert_eq!(chord, Chord::parse("shift+tab").unwrap());
        assert_eq!(binds.classify(&[chord]), BindingMatch::Action("agent.cycle"));
        assert_eq!(binds.classify(&[Chord::parse("z").unwrap()]), BindingMatch::Miss);
    }

    #[test]
    fn overrides_replace_defaults_and_ignore_garbage() {
        let mut overrides = BTreeMap::new();
        overrides.insert("command_list".to_string(), "ctrl+k".to_string());
        overrides.insert("agent.cycle".to_string(), "f2,ctrl+n".to_string());
        overrides.insert("unknown.id".to_string(), "ctrl+q".to_string());
        overrides.insert("model.list".to_string(), "not+a+key".to_string());
        let binds = Keybinds::from_config(&overrides);
        assert_eq!(
            binds.classify(&[Chord::parse("ctrl+k").unwrap()]),
            BindingMatch::Action("command_list")
        );
        assert_eq!(
            binds.classify(&[Chord::parse("ctrl+p").unwrap()]),
            BindingMatch::Miss
        );
        assert_eq!(
            binds.classify(&[Chord::parse("ctrl+n").unwrap()]),
            BindingMatch::Action("agent.cycle")
        );
        // Unparseable override falls back to no binding rather than a broken one.
        assert_eq!(binds.spec("model.list"), None);
        // Upper-case letters reported with SHIFT still match ctrl+shift chords.
        let event = KeyEvent::new(KeyCode::Char('K'), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let chord = Chord::from_event(&event).unwrap();
        assert_eq!(chord, Chord::parse("ctrl+shift+k").unwrap());
    }
}
