//! Bundled color themes for the `ocr` TUI.
//!
//! Palettes are derived from the dark variants of OpenCode's bundled theme assets
//! (`packages/tui/src/theme/assets/*.json`) and kept in a static table so no theme
//! file is read at startup and no allocation happens while rendering.
//!
//! The active palette lives in a thread-local cell: the TUI is deliberately
//! single-threaded (`current_thread` runtime, one native process), so every render
//! helper can read the palette without threading an extra argument through the many
//! pure line builders. Each test thread starts on the default theme, which is the
//! OpenCode-inspired dark palette the UI shipped with, so pixel assertions stay
//! stable unless a theme is explicitly selected.

use ratatui::style::Color;
use std::cell::Cell;

/// Semantic colors used by the TUI renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// Near-black canvas behind everything.
    pub bg: Color,
    /// Raised surfaces: composer, user prompt cards, dialogs.
    pub raised: Color,
    /// Higher raised surface: scrollbar thumb, selected rows.
    pub raised_high: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text and captions.
    pub muted: Color,
    /// Tertiary text: placeholders, thinking, timestamps.
    pub muted_dim: Color,
    /// Accent for selection, sparkle, badges and focus.
    pub accent: Color,
    /// Warning/tool highlight.
    pub warn: Color,
    /// Additions and success.
    pub added: Color,
    /// Removals and failures.
    pub removed: Color,
    /// Dialog borders and separators.
    pub border: Color,
}

impl Palette {
    /// Default OpenCode-inspired dark palette (the palette `ocr` shipped with).
    pub const DEFAULT: Palette = Palette {
        bg: Color::Rgb(15, 15, 15),
        raised: Color::Rgb(30, 30, 30),
        raised_high: Color::Rgb(42, 42, 42),
        text: Color::Rgb(238, 238, 238),
        muted: Color::Rgb(154, 154, 154),
        muted_dim: Color::Rgb(122, 122, 130),
        accent: Color::Rgb(96, 165, 250),
        warn: Color::Rgb(245, 167, 66),
        added: Color::Rgb(79, 214, 190),
        removed: Color::Rgb(197, 59, 83),
        border: Color::Rgb(72, 72, 72),
    };
}

/// Convert a `0xRRGGBB` literal into a terminal RGB color at compile time.
const fn hex(value: u32) -> Color {
    Color::Rgb(
        ((value >> 16) & 0xff) as u8,
        ((value >> 8) & 0xff) as u8,
        (value & 0xff) as u8,
    )
}

/// Build a palette from hex literals (bg, raised, raised_high, text, muted, muted_dim,
/// accent, warn, added, removed, border).
const fn palette(colors: [u32; 11]) -> Palette {
    Palette {
        bg: hex(colors[0]),
        raised: hex(colors[1]),
        raised_high: hex(colors[2]),
        text: hex(colors[3]),
        muted: hex(colors[4]),
        muted_dim: hex(colors[5]),
        accent: hex(colors[6]),
        warn: hex(colors[7]),
        added: hex(colors[8]),
        removed: hex(colors[9]),
        border: hex(colors[10]),
    }
}

/// One bundled theme: a lowercase name selectable by `/theme` and the theme picker.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    /// Stable lowercase name (matches the upstream OpenCode theme filename).
    pub name: &'static str,
    /// Dark-mode palette.
    pub palette: Palette,
}

/// Bundled themes in picker order. Index 0 is the default.
pub static THEMES: &[Theme] = &[
    Theme {
        name: "opencode",
        palette: Palette::DEFAULT,
    },
    Theme {
        name: "tokyonight",
        palette: palette([
            0x1a1b26, 0x1e2030, 0x222436, 0xc8d3f5, 0x828bb8, 0x5a6081, 0x82aaff, 0xff966c, 0x4fd6be,
            0xc53b53, 0x737aa2,
        ]),
    },
    Theme {
        name: "gruvbox",
        palette: palette([
            0x282828, 0x3c3836, 0x504945, 0xebdbb2, 0x928374, 0x6a6057, 0x83a598, 0xfe8019, 0x98971a,
            0xcc241d, 0x665c54,
        ]),
    },
    Theme {
        name: "nord",
        palette: palette([
            0x2e3440, 0x3b4252, 0x434c5e, 0xeceff4, 0x8b95a7, 0x687080, 0x88c0d0, 0xd08770, 0xa3be8c,
            0xbf616a, 0x434c5e,
        ]),
    },
    Theme {
        name: "dracula",
        palette: palette([
            0x282a36, 0x21222c, 0x44475a, 0xf8f8f2, 0x6272a4, 0x4c577a, 0xbd93f9, 0xf1fa8c, 0x50fa7b,
            0xff5555, 0x44475a,
        ]),
    },
    Theme {
        name: "catppuccin",
        palette: palette([
            0x1e1e2e, 0x181825, 0x11111b, 0xcdd6f4, 0x9399b2, 0x676a80, 0x89b4fa, 0xf9e2af, 0xa6e3a1,
            0xf38ba8, 0x313244,
        ]),
    },
    Theme {
        name: "solarized",
        palette: palette([
            0x002b36, 0x073642, 0x073642, 0x839496, 0x586e75, 0x37555d, 0x268bd2, 0xb58900, 0x859900,
            0xdc322f, 0x073642,
        ]),
    },
    Theme {
        name: "monokai",
        palette: palette([
            0x272822, 0x1e1f1c, 0x3e3d32, 0xf8f8f2, 0x75715e, 0x575547, 0x66d9ef, 0xe6db74, 0xa6e22e,
            0xf92672, 0x3e3d32,
        ]),
    },
    Theme {
        name: "github",
        palette: palette([
            0x0d1117, 0x010409, 0x161b22, 0xc9d1d9, 0x8b949e, 0x5b626b, 0x58a6ff, 0xe3b341, 0x3fb950,
            0xf85149, 0x30363d,
        ]),
    },
    Theme {
        name: "vesper",
        palette: palette([
            0x101010, 0x101010, 0x101010, 0xffffff, 0xa0a0a0, 0x696969, 0xffc799, 0xffc799, 0x99ffe4,
            0xff8080, 0x282828,
        ]),
    },
    Theme {
        name: "kanagawa",
        palette: palette([
            0x1f1f28, 0x2a2a37, 0x363646, 0xdcd7ba, 0x727169, 0x525250, 0x7e9cd8, 0xd7a657, 0x98bb6c,
            0xe82424, 0x54546d,
        ]),
    },
    Theme {
        name: "rosepine",
        palette: palette([
            0x191724, 0x1f1d2e, 0x26233a, 0xe0def4, 0x6e6a86, 0x4e4a61, 0x9ccfd8, 0xf6c177, 0x31748f,
            0xeb6f92, 0x403d52,
        ]),
    },
    // --- the three Cody Reichenbach asked for by name -------------------------
    //
    // Black canvas with a purple accent: the default-feeling dark look, so the
    // purple reads as the brand colour rather than as one hue among many.
    Theme {
        name: "blackpurple",
        palette: palette([
            0x000000, 0x0a0a0f, 0x14141f, 0xf2f2f7, 0x9b9bb4, 0x6b6b85, 0xa855f7, 0xf0b429, 0x4ade80,
            0xf87171, 0x2a2a3a,
        ]),
    },
    // Pure green on black: every colour is #00ff00 or a dim of it, so the whole
    // terminal is one phosphor hue the way a monochrome CRT was.
    Theme {
        name: "green",
        palette: palette([
            0x000000, 0x001100, 0x002200, 0x00ff00, 0x00cc00, 0x007700, 0x00ff00, 0x88ff88, 0x00ff00,
            0xff5500, 0x005500,
        ]),
    },
    // Pure magenta on black, the same treatment in #ff00ff.
    Theme {
        name: "magenta",
        palette: palette([
            0x000000, 0x110011, 0x220022, 0xff00ff, 0xcc00cc, 0x770077, 0xff00ff, 0xff88ff, 0x00ffcc,
            0xff4444, 0x550055,
        ]),
    },
];

thread_local! {
    /// Index into [`THEMES`] for the thread currently rendering.
    static ACTIVE: Cell<usize> = const { Cell::new(0) };
}

/// Index of the default theme (`opencode`).
pub const DEFAULT_THEME_INDEX: usize = 0;

/// Names of every bundled theme, in picker order.
pub fn theme_names() -> Vec<&'static str> {
    THEMES.iter().map(|theme| theme.name).collect()
}

/// Look up a theme by name, case-insensitively, with a few friendly aliases.
pub fn find_theme(name: &str) -> Option<(usize, &'static Theme)> {
    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let aliased = match wanted.as_str() {
        "catppuccin-mocha" | "mocha" => "catppuccin",
        "rose-pine" | "rose_pine" => "rosepine",
        "tokyo-night" | "tokyo_night" => "tokyonight",
        "one-dark" => "monokai",
        "one-dark-pro" => "monokai",
        "opencode-dark" | "ocr" | "default" => "opencode",
        "black-purple" | "black_purple" | "black+purple" | "purple" | "blackpurple" => "blackpurple",
        "green-on-black" | "phosphor" | "00ff00" => "green",
        "magenta-on-black" | "ff00ff" => "magenta",
        other => other,
    };
    THEMES
        .iter()
        .position(|theme| theme.name == aliased)
        .map(|index| (index, &THEMES[index]))
}

/// Index currently installed on this thread.
pub fn active_index() -> usize {
    ACTIVE.with(Cell::get)
}

/// Theme currently installed on this thread.
pub fn active_theme() -> &'static Theme {
    &THEMES[active_index().min(THEMES.len() - 1)]
}

/// Install the theme at `index` (clamped) and return the previous index.
pub fn set_active_theme(index: usize) -> usize {
    let index = index.min(THEMES.len() - 1);
    ACTIVE.with(|cell| {
        let previous = cell.get();
        cell.set(index);
        previous
    })
}

/// Active palette for this thread (cheap: 11 small `Color` copies).
pub fn pal() -> Palette {
    active_theme().palette
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_theme_matches_shipped_colors_and_aliases_resolve() {
        let (index, theme) = find_theme("OPENCODE").unwrap();
        assert_eq!(index, DEFAULT_THEME_INDEX);
        assert_eq!(theme.palette, Palette::DEFAULT);
        assert_eq!(find_theme("catppuccin-mocha").unwrap().1.name, "catppuccin");
        assert_eq!(find_theme("rose-pine").unwrap().1.name, "rosepine");
        assert!(find_theme("not-a-theme").is_none());
        assert!(theme_names().len() >= 10);
    }

    #[test]
    fn the_three_requested_themes_exist_with_their_signature_colors() {
        // Cody Reichenbach asked for these three by name: a black + purple
        // default-feeling theme, a pure #00ff00 one and a pure #ff00ff one.
        let (_, purple) = find_theme("blackpurple").expect("blackpurple theme");
        assert_eq!(purple.palette.bg, hex(0x000000), "black canvas");
        assert_eq!(purple.palette.accent, hex(0xa855f7), "purple accent");

        let (_, green) = find_theme("green").expect("green theme");
        assert_eq!(green.palette.bg, hex(0x000000));
        assert_eq!(green.palette.accent, hex(0x00ff00), "pure green accent");
        assert_eq!(green.palette.text, hex(0x00ff00), "green text");

        let (_, magenta) = find_theme("magenta").expect("magenta theme");
        assert_eq!(magenta.palette.bg, hex(0x000000));
        assert_eq!(magenta.palette.accent, hex(0xff00ff), "pure magenta accent");
        assert_eq!(magenta.palette.text, hex(0xff00ff), "magenta text");

        // Friendly spellings resolve to the same entries.
        assert_eq!(find_theme("purple").unwrap().1.name, "blackpurple");
        assert_eq!(find_theme("black-purple").unwrap().1.name, "blackpurple");
        assert_eq!(find_theme("00ff00").unwrap().1.name, "green");
        assert_eq!(find_theme("ff00ff").unwrap().1.name, "magenta");
    }

    #[test]
    fn setting_a_theme_swaps_the_active_palette_and_restores() {
        let before = active_index();
        let previous = set_active_theme(find_theme("gruvbox").unwrap().0);
        assert_eq!(previous, before);
        assert_eq!(active_theme().name, "gruvbox");
        assert_eq!(pal().bg, hex(0x282828));
        // Clamped indices never panic and always resolve to a real theme.
        set_active_theme(usize::MAX);
        assert_eq!(active_theme().name, THEMES.last().unwrap().name);
        set_active_theme(before);
        assert_eq!(pal(), Palette::DEFAULT);
    }
}
