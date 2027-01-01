//! Inline markdown for the chat canvas.
//!
//! Cody Reichenbach asked (2027-01-01) for the transcript to carry the weight
//! OpenCode gives it: bold, italic, strikethrough and inline code, instead of a
//! single flat colour for every character of a model reply.
//!
//! The scope is deliberately *inline* markdown only. Block constructs (fences,
//! tables, lists) belong to the renderer that already knows about tool output
//! and diffs; this module answers one question — given a run of prose, which
//! characters are bold, italic, struck through or code — and then wraps that
//! stream to a width without dropping the styling it just worked out.
//!
//! Two properties matter for a process with a small memory budget:
//!
//! * Nothing is cached here. Spans are built from the text at render time and
//!   the caller keeps only what it draws (which for the settled transcript is
//!   the existing line cache, unchanged).
//! * A paragraph with no markup produces **one** span, exactly as before, so a
//!   plain reply costs no more than it used to. Only real markup adds spans.
//!
//! Style is *added* to the caller's base style (a selection background, a dim
//! thinking palette) rather than replacing it, so bold text inside a highlight
//! stays highlighted.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// An inline emphasis run found in the text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    Bold,
    Italic,
    Strike,
    Code,
}

/// Emphasis markers, longest first so `**` wins over `*`.
///
/// The trailing bool is "needs a word boundary": `_` and `__` must not fire
/// inside a snake_case_identifier, and `*` must not fire in `2 * 3 = 6`. Getting
/// this wrong is what makes a naive markdown parser mangle code and arithmetic.
const MARKERS: &[(&str, &[Mark], bool)] = &[
    ("***", &[Mark::Bold, Mark::Italic], false),
    ("**", &[Mark::Bold], false),
    ("__", &[Mark::Bold], true),
    ("~~", &[Mark::Strike], false),
    ("`", &[Mark::Code], false),
    ("*", &[Mark::Italic], false),
    ("_", &[Mark::Italic], true),
];

/// Add the style a mark implies to `style`.
///
/// Additive, never replacing: the base foreground (dim for thinking, normal for
/// prose) survives, which is what keeps a bold word inside a thinking block
/// looking like thinking.
fn apply(mut style: Style, mark: Mark) -> Style {
    match mark {
        Mark::Bold => style = style.add_modifier(Modifier::BOLD),
        Mark::Italic => style = style.add_modifier(Modifier::ITALIC),
        Mark::Strike => style = style.add_modifier(Modifier::CROSSED_OUT),
        Mark::Code => {
            // Inline code reads as a literal: a distinct foreground, no italics.
            style = style.fg(crate::theme::pal().warn);
        }
    }
    style
}

/// True when `chars[index]` may open the marker (word-boundary rules).
fn boundary_ok(chars: &[char], index: usize, marker: &str, needs_boundary: bool) -> bool {
    let after = index + marker.chars().count();
    if after >= chars.len() {
        return false;
    }
    // A marker followed by whitespace never opens emphasis (`* item`, `2 * 3`).
    if chars[after].is_whitespace() {
        return false;
    }
    if needs_boundary {
        // `_`/`__` only open at a word start, so snake_case survives intact.
        return index == 0 || !chars[index - 1].is_alphanumeric();
    }
    true
}

/// Find the closing occurrence of `marker` at or after `from`.
///
/// Returns the index of the first character of the closing marker, or `None`
/// when the marker is never closed (in which case the text is left literal —
/// an unmatched `*` is far more often a literal asterisk than broken markup).
fn find_close(chars: &[char], from: usize, marker: &str) -> Option<usize> {
    let len = marker.chars().count();
    let mut index = from;
    while index + len <= chars.len() {
        let matches = (0..len).all(|offset| chars[index + offset] == marker.as_bytes()[offset] as char);
        if matches && index > from {
            return Some(index);
        }
        index += 1;
    }
    None
}

/// Split `text` into styled runs, recursing into emphasis bodies.
fn push_runs(out: &mut Vec<(String, Style)>, text: &str, style: Style) {
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    let mut buffer = String::new();
    while index < chars.len() {
        let mut matched = false;
        for (marker, marks, needs_boundary) in MARKERS {
            if !boundary_ok(&chars, index, marker, *needs_boundary) {
                continue;
            }
            let marker_len = marker.chars().count();
            let opens =
                (0..marker_len).all(|offset| chars[index + offset] == marker.as_bytes()[offset] as char);
            if !opens {
                continue;
            }
            let Some(close) = find_close(&chars, index + marker_len, marker) else {
                continue;
            };
            if !buffer.is_empty() {
                out.push((std::mem::take(&mut buffer), style));
            }
            let inner: String = chars[index + marker_len..close].iter().collect();
            let mut inner_style = style;
            for mark in *marks {
                inner_style = apply(inner_style, *mark);
            }
            push_runs(out, &inner, inner_style);
            index = close + marker_len;
            matched = true;
            break;
        }
        if !matched {
            buffer.push(chars[index]);
            index += 1;
        }
    }
    if !buffer.is_empty() {
        out.push((buffer, style));
    }
}

/// Parse inline markdown into styled spans.
///
/// A paragraph with no markup yields exactly one span, so the common case costs
/// what it always did.
pub fn inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut runs: Vec<(String, Style)> = Vec::new();
    push_runs(&mut runs, text, base);
    if runs.is_empty() {
        return vec![Span::styled(text.to_string(), base)];
    }
    runs.into_iter()
        .map(|(content, style)| Span::styled(content, style))
        .collect()
}

/// One styled character, the unit wrapping works on.
type StyledChar = (char, Style);

/// Flatten spans into styled characters.
fn flatten(text: &str, base: Style) -> Vec<StyledChar> {
    let mut out = Vec::new();
    for span in inline_spans(text, base) {
        for ch in span.content.chars() {
            out.push((ch, span.style));
        }
    }
    out
}

/// Split styled characters into words on runs of spaces.
fn into_words(chars: &[StyledChar]) -> Vec<Vec<StyledChar>> {
    let mut words = Vec::new();
    let mut current = Vec::new();
    for (ch, style) in chars {
        if ch.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push((*ch, *style));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Group styled characters into spans, merging runs of equal style.
fn to_spans(chars: &[StyledChar]) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buffer = String::new();
    let mut style: Option<Style> = None;
    for (ch, this_style) in chars {
        match style {
            Some(current) if current == *this_style => buffer.push(*ch),
            Some(current) => {
                spans.push(Span::styled(std::mem::take(&mut buffer), current));
                buffer.push(*ch);
                style = Some(*this_style);
            }
            None => {
                buffer.push(*ch);
                style = Some(*this_style);
            }
        }
    }
    if let Some(current) = style {
        if !buffer.is_empty() {
            spans.push(Span::styled(buffer, current));
        }
    }
    spans
}

/// Word-wrap `width` characters wide, honouring the styles carried by each word.
///
/// `first_prefix` is prepended to the first emitted line only (the `thinking ·`
/// label); `indent` starts every continuation line so a wrapped block stays
/// visually aligned under its own first line instead of falling back to the
/// left margin.
pub fn wrap_markdown(
    text: &str,
    width: usize,
    base: Style,
    first_prefix: Option<(&str, Style)>,
    indent: &str,
) -> Vec<Line<'static>> {
    let width = width.max(8);
    let indent_width = indent.width();
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut first = true;

    for paragraph in text.split('\n') {
        let prefix_width = if first {
            first_prefix.map(|(label, _)| label.width()).unwrap_or(0)
        } else {
            indent_width
        };
        let available = width.saturating_sub(prefix_width).max(4);
        let words = into_words(&flatten(paragraph, base));

        let mut spans: Vec<Span<'static>> = Vec::new();
        if first {
            if let Some((label, style)) = first_prefix {
                spans.push(Span::styled(label.to_string(), style));
            }
        } else if indent_width > 0 {
            spans.push(Span::raw(indent.to_string()));
        }

        if words.is_empty() {
            lines.push(Line::from(spans));
            first = false;
            continue;
        }

        let mut current: Vec<StyledChar> = Vec::new();
        let mut used = 0usize;
        for word in words {
            let word_width: usize = word
                .iter()
                .map(|(ch, _)| UnicodeWidthChar::width(*ch).unwrap_or(0))
                .sum();
            if current.is_empty() {
                current.extend(word);
                used = word_width;
                continue;
            }
            if used + 1 + word_width > available {
                spans.extend(to_spans(&current));
                lines.push(Line::from(std::mem::take(&mut spans)));
                if indent_width > 0 {
                    spans.push(Span::raw(indent.to_string()));
                }
                current = word;
                used = word_width;
            } else {
                current.push((' ', base));
                current.extend(word);
                used += 1 + word_width;
            }
        }
        spans.extend(to_spans(&current));
        lines.push(Line::from(spans));
        first = false;
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain() -> Style {
        Style::default()
    }

    /// Concatenated text of a styled line, for assertions that only care about content.
    fn text_of(line: &Line<'static>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn plain_text_is_a_single_span() {
        // The common case must not pay for markup it does not have.
        let spans = inline_spans("just some prose", plain());
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].content, "just some prose");
    }

    #[test]
    fn bold_italic_strike_and_code_are_styled() {
        let spans = inline_spans("a **bold** b *ital* c ~~gone~~ d `code` e", plain());
        let content: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(content, "a bold b ital c gone d code e");

        let find = |needle: &str| {
            spans
                .iter()
                .find(|s| s.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("missing span {needle:?}"))
        };
        assert!(find("bold").style.add_modifier.contains(Modifier::BOLD));
        assert!(find("ital").style.add_modifier.contains(Modifier::ITALIC));
        assert!(find("gone").style.add_modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(find("code").style.fg, Some(crate::theme::pal().warn));
    }

    #[test]
    fn snake_case_and_arithmetic_stay_literal() {
        // `_` inside an identifier and `*` used as multiplication must not open
        // emphasis: mangling these is the classic markdown-parser bug.
        let spans = inline_spans("let my_value = 2 * 3 = 6", plain());
        let content: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(content, "let my_value = 2 * 3 = 6");
        assert!(spans
            .iter()
            .all(|s| !s.style.add_modifier.contains(Modifier::ITALIC)));
    }

    #[test]
    fn an_unclosed_marker_is_left_literal() {
        let spans = inline_spans("a * b and ** c", plain());
        let content: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(content, "a * b and ** c");
    }

    #[test]
    fn bold_italic_nests() {
        let spans = inline_spans("**bold with *ital* inside**", plain());
        let content: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(content, "bold with ital inside");
        let ital = spans
            .iter()
            .find(|s| s.content.as_ref() == "ital")
            .expect("italic run");
        assert!(ital.style.add_modifier.contains(Modifier::ITALIC));
        assert!(ital.style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn wrapping_keeps_the_styling_and_the_width() {
        let lines = wrap_markdown(
            "alpha **beta** gamma ~~delta~~ epsilon zeta eta theta",
            16,
            plain(),
            None,
            "",
        );
        assert!(lines.len() > 1, "the text must actually wrap");
        for line in &lines {
            assert!(text_of(line).width() <= 16, "line too wide: {:?}", text_of(line));
        }
        // The bold word survived the wrap with its modifier intact.
        let bold: Option<&Span<'static>> = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.as_ref() == "beta");
        assert!(bold
            .expect("beta span")
            .style
            .add_modifier
            .contains(Modifier::BOLD));
    }

    #[test]
    fn the_prefix_lands_on_the_first_line_and_the_indent_on_the_rest() {
        let lines = wrap_markdown(
            "one two three four five six seven eight",
            22,
            plain(),
            Some(("thinking · ", plain())),
            "           ",
        );
        assert!(text_of(&lines[0]).starts_with("thinking · "));
        assert!(text_of(&lines[1]).starts_with("           "));
        assert!(!text_of(&lines[1]).starts_with("thinking"));
        for line in &lines {
            assert!(text_of(line).width() <= 22, "line too wide: {:?}", text_of(line));
        }
    }

    #[test]
    fn blank_paragraphs_become_empty_lines_not_skipped() {
        let lines = wrap_markdown("first\n\nsecond", 20, plain(), None, "  ");
        assert_eq!(lines.len(), 3);
        assert_eq!(text_of(&lines[0]).trim(), "first");
        assert_eq!(text_of(&lines[1]).trim(), "");
        assert_eq!(text_of(&lines[2]).trim(), "second");
    }
}
