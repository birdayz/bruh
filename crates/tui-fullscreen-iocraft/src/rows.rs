//! A row of the transcript: the inline terminal's styled line, plus what a
//! selection needs to copy it as text.

use std::sync::Arc;

use bruh_md::Join;
use bruh_tui::kit::{LinkRange, OutputRow};
use iocraft::{CanvasTextStyle, Color, Weight};
use ratatui::style::{Color as RColor, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One display row.
#[derive(Clone, Debug, Default)]
pub struct Row {
    pub line: Line<'static>,
    pub links: Vec<LinkRange>,
    /// The column the row's copyable text starts at: what is left of it is
    /// furniture (an indent, a gutter, a diff sign, a code block's margin).
    pub copy_from: usize,
    /// How this row's text joins the row before it when copied.
    pub join: Join,
    /// A row of code: copied exactly, never re-joined with a space.
    pub code: bool,
}

impl Row {
    pub fn new(line: Line<'static>) -> Self {
        Row {
            line,
            ..Default::default()
        }
    }

    /// A row the inline terminal drew, its leading indent treated as
    /// furniture.
    pub fn tool(row: OutputRow) -> Self {
        let copy_from = furniture(&row.line);
        Row {
            line: row.line,
            links: row.links,
            copy_from,
            ..Default::default()
        }
    }

    pub fn width(&self) -> usize {
        self.line.spans.iter().map(|s| s.content.width()).sum()
    }

    pub fn text(&self) -> String {
        self.line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// The text between columns `from` and `to`, whole graphemes only.
    pub fn columns(&self, from: usize, to: usize) -> String {
        let mut out = String::new();
        let mut at = 0;
        for g in self.text().graphemes(true) {
            let w = g.width();
            if at >= to {
                break;
            }
            if at >= from {
                out.push_str(g);
            }
            at += w;
        }
        out
    }

    /// The word around column `col`, as a column range.
    pub fn word_at(&self, col: usize) -> (usize, usize) {
        let text = self.text();
        let mut cells: Vec<(usize, usize, bool)> = Vec::new();
        let mut at = 0;
        for g in text.graphemes(true) {
            let w = g.width().max(1);
            let word = g
                .chars()
                .all(|c| c.is_alphanumeric() || "_-./:~@".contains(c));
            cells.push((at, at + w, word));
            at += w;
        }
        let Some(hit) = cells.iter().position(|(s, e, _)| col >= *s && col < *e) else {
            return (col, col);
        };
        let kind = cells[hit].2;
        let mut start = hit;
        while start > 0 && cells[start - 1].2 == kind {
            start -= 1;
        }
        let mut end = hit;
        while end + 1 < cells.len() && cells[end + 1].2 == kind {
            end += 1;
        }
        (cells[start].0, cells[end].1)
    }
}

/// Columns of leading furniture: indentation, the result bracket `⎿`, a
/// diff row's gutter and sign.
fn furniture(line: &Line<'static>) -> usize {
    // A diff row: tinted, `  12 ` then `+ ` then the code.
    if line.style.bg.is_some() && line.spans.len() >= 3 {
        let sign = line.spans[1].content.as_ref();
        if matches!(sign, "+ " | "- " | "  ") {
            return line.spans[0].content.width() + 2;
        }
    }
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let trimmed = text.trim_start_matches(' ');
    let mut lead = text.len() - trimmed.len();
    for bracket in ["⎿ ", "│ "] {
        if let Some(rest) = trimmed.strip_prefix(bracket) {
            let rest_trimmed = rest.trim_start_matches(' ');
            lead += bracket.width() + (rest.len() - rest_trimmed.len());
            break;
        }
    }
    lead
}

/// Rendered Markdown, each row with how it continues its source.
pub fn markdown(text: &str, width: usize, palette: &bruh_tui::MarkdownPalette) -> Vec<Row> {
    bruh_md::render_with_sources(text, width.max(1), Some(bruh_tui::kit::fences()))
        .into_iter()
        .map(|(row, source)| {
            let out = bruh_tui::kit::md_line_with_palette(row, palette);
            Row {
                line: out.line,
                links: out.links,
                // Code is copied without the block's margin; a paragraph's
                // first row keeps its marker (`• `, `1. `), its later rows
                // lose the indent that lines them up under it.
                copy_from: if source.code || source.join != Join::Line {
                    source.prefix
                } else {
                    0
                },
                join: source.join,
                code: source.code,
            }
        })
        .collect()
}

/// Rows of a streaming document: no source mapping, copied as shown.
pub fn md_rows(rows: Vec<bruh_md::Row>, palette: &bruh_tui::MarkdownPalette) -> Vec<Row> {
    rows.into_iter()
        .map(|row| {
            let out = bruh_tui::kit::md_line_with_palette(row, palette);
            Row {
                line: out.line,
                links: out.links,
                ..Default::default()
            }
        })
        .collect()
}

/// `rows`, wrapped to `width`: a continuation is the same line, glued, and
/// hangs under where the row's text started.
pub fn wrap(rows: Vec<Row>, width: usize) -> Vec<Row> {
    let width = width.max(4);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.width() <= width {
            out.push(row);
            continue;
        }
        let lead = furniture(&row.line).min(width / 2);
        let mut pieces: Vec<Vec<Span<'static>>> = vec![Vec::new()];
        let mut col = 0;
        let mut limit = width;
        for span in &row.line.spans {
            let mut piece = String::new();
            for g in span.content.graphemes(true) {
                let w = g.width();
                if col + w > limit {
                    if !piece.is_empty() {
                        pieces
                            .last_mut()
                            .unwrap()
                            .push(Span::styled(std::mem::take(&mut piece), span.style));
                    }
                    pieces.push(vec![Span::raw(" ".repeat(lead))]);
                    col = lead;
                    limit = width;
                }
                piece.push_str(g);
                col += w;
            }
            if !piece.is_empty() {
                pieces
                    .last_mut()
                    .unwrap()
                    .push(Span::styled(piece, span.style));
            }
        }
        for (n, spans) in pieces.into_iter().enumerate() {
            let mut line = Line::from(spans);
            line.style = row.line.style;
            out.push(Row {
                line,
                links: if n == 0 {
                    row.links.clone()
                } else {
                    Vec::new()
                },
                copy_from: if n == 0 { row.copy_from } else { lead },
                join: if n == 0 { row.join } else { Join::Glued },
                code: row.code,
            });
        }
    }
    out
}

/// A plain text, wrapped at `width` on words where it can be, each row
/// joined to the one before it as its source was: one row per paragraph
/// line when copied.
pub fn prose(text: &str, width: usize, style: Style) -> Vec<Row> {
    let width = width.max(1);
    let mut out = Vec::new();
    for line in text.split('\n') {
        let line = line
            .strip_suffix('\r')
            .unwrap_or(line)
            .replace('\t', "    ");
        let mut first = true;
        let mut rest: &str = &line;
        loop {
            let (head, tail) = split_at_width(rest, width);
            out.push(Row {
                line: Line::from(Span::styled(head.to_string(), style)),
                join: if first { Join::Line } else { Join::Space },
                ..Default::default()
            });
            first = false;
            if tail.is_empty() {
                break;
            }
            rest = tail;
        }
    }
    out
}

/// The longest head of `s` that fits `width`, broken after a space when
/// there is one; the tail starts at the next word.
fn split_at_width(s: &str, width: usize) -> (&str, &str) {
    if s.width() <= width {
        return (s, "");
    }
    let mut at = 0;
    let mut cut = 0;
    let mut space = None;
    for (i, g) in s.grapheme_indices(true) {
        let w = g.width();
        if at + w > width {
            break;
        }
        at += w;
        cut = i + g.len();
        if g == " " {
            space = Some(i);
        }
    }
    match space {
        Some(i) if i > 0 => (&s[..i], s[i..].trim_start_matches(' ')),
        _ if cut == 0 => {
            let g = s.graphemes(true).next().unwrap_or("");
            (&s[..g.len()], &s[g.len()..])
        }
        _ => (&s[..cut], &s[cut..]),
    }
}

/// A ratatui colour as iocraft draws it; the terminal's own for `Reset`.
pub fn color(c: RColor) -> Option<Color> {
    Some(match c {
        RColor::Reset => return None,
        RColor::Black => Color::Black,
        RColor::Red => Color::DarkRed,
        RColor::Green => Color::DarkGreen,
        RColor::Yellow => Color::DarkYellow,
        RColor::Blue => Color::DarkBlue,
        RColor::Magenta => Color::DarkMagenta,
        RColor::Cyan => Color::DarkCyan,
        RColor::Gray => Color::Grey,
        RColor::DarkGray => Color::DarkGrey,
        RColor::LightRed => Color::Red,
        RColor::LightGreen => Color::Green,
        RColor::LightYellow => Color::Yellow,
        RColor::LightBlue => Color::Blue,
        RColor::LightMagenta => Color::Magenta,
        RColor::LightCyan => Color::Cyan,
        RColor::White => Color::White,
        RColor::Rgb(r, g, b) => Color::Rgb { r, g, b },
        RColor::Indexed(n) => Color::AnsiValue(n),
    })
}

/// A ratatui style's text attributes as iocraft's canvas takes them.
pub fn text_style(style: Style) -> CanvasTextStyle {
    let mut out = CanvasTextStyle::default();
    out.color = style.fg.and_then(color);
    let m = style.add_modifier - style.sub_modifier;
    out.weight = if m.contains(Modifier::BOLD) {
        Weight::Bold
    } else if m.contains(Modifier::DIM) {
        Weight::Light
    } else {
        Weight::Normal
    };
    out.italic = m.contains(Modifier::ITALIC);
    out.underline = m.contains(Modifier::UNDERLINED);
    out.invert = m.contains(Modifier::REVERSED);
    out
}

/// Rows shared between frames and components.
pub type Rows = Arc<Vec<Row>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prose_wraps_on_words_and_joins_back_with_spaces() {
        let rows = prose("alpha beta gamma delta", 11, Style::default());
        let text: Vec<String> = rows.iter().map(Row::text).collect();
        assert_eq!(text, ["alpha beta", "gamma delta"]);
        assert_eq!(rows[1].join, Join::Space);
    }

    #[test]
    fn a_word_is_found_around_a_column() {
        let row = Row::new(Line::from("see crates/tui/src/lib.rs now"));
        assert_eq!(row.word_at(6), (4, 25));
        assert_eq!(row.columns(4, 25), "crates/tui/src/lib.rs");
    }

    #[test]
    fn markdown_code_rows_copy_without_their_margin() {
        let rows = markdown(
            "Some prose that wraps around here.\n\n```rust\nfn main() {\n    x();\n}\n```\n",
            16,
            &Default::default(),
        );
        let code: Vec<_> = rows.iter().filter(|r| r.code).collect();
        assert_eq!(code.len(), 3);
        assert_eq!(code[1].columns(code[1].copy_from, usize::MAX), "    x();");
        let wrapped: Vec<_> = rows.iter().filter(|r| r.join == Join::Space).collect();
        assert!(!wrapped.is_empty(), "the paragraph wrapped");
    }
}
