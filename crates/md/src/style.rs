//! Styled text, with no idea what a terminal is.
//!
//! A frontend renders Markdown into these and then maps them onto whatever it
//! draws with: ratatui `Line`s, ANSI escapes, a GUI's text runs. Keeping the
//! colour set a small closed enum is what makes that mapping total — there is
//! no "some other colour" case for a backend to get wrong.

use std::sync::Arc;

use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Color {
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    /// Foreground for things that are present but not the point.
    Grey,
    /// A syntax group a [`crate::Highlighter`] named for code, in Neovim's
    /// terms (`@keyword`, `@string`). The frontend's colour scheme decides
    /// what it looks like; this crate never does.
    Syntax(&'static str),
}

impl Color {
    /// A stable short name, for `sketch` and for golden files.
    pub fn name(self) -> &'static str {
        match self {
            Color::Red => "red",
            Color::Green => "green",
            Color::Yellow => "yellow",
            Color::Blue => "blue",
            Color::Magenta => "magenta",
            Color::Cyan => "cyan",
            Color::Grey => "grey",
            Color::Syntax(group) => group,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Hash)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub dim: bool,
    pub strike: bool,
    pub underline: bool,
    pub color: Option<Color>,
}

impl Style {
    pub const fn new() -> Self {
        Style {
            bold: false,
            italic: false,
            dim: false,
            strike: false,
            underline: false,
            color: None,
        }
    }

    pub const fn bold(mut self) -> Self {
        self.bold = true;
        self
    }

    pub const fn italic(mut self) -> Self {
        self.italic = true;
        self
    }

    pub const fn dim(mut self) -> Self {
        self.dim = true;
        self
    }

    pub const fn strike(mut self) -> Self {
        self.strike = true;
        self
    }

    pub const fn underline(mut self) -> Self {
        self.underline = true;
        self
    }

    pub const fn fg(mut self, color: Color) -> Self {
        self.color = Some(color);
        self
    }

    /// Nesting: `*a **b** c*` is italic, then italic *and* bold. Attributes
    /// accumulate and the inner colour wins.
    pub fn over(self, outer: Style) -> Style {
        Style {
            bold: self.bold || outer.bold,
            italic: self.italic || outer.italic,
            dim: self.dim || outer.dim,
            strike: self.strike || outer.strike,
            underline: self.underline || outer.underline,
            color: self.color.or(outer.color),
        }
    }

    pub fn is_plain(self) -> bool {
        self == Style::new()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Span {
    pub text: String,
    pub style: Style,
    pub link: Option<Arc<str>>,
}

impl Span {
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Span {
            text: text.into(),
            style,
            link: None,
        }
    }

    pub fn plain(text: impl Into<String>) -> Self {
        Span::new(text, Style::new())
    }

    pub fn with_link(mut self, link: impl Into<Arc<str>>) -> Self {
        self.link = Some(link.into());
        self
    }
}

/// One display line. Never contains a newline.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Row {
    pub spans: Vec<Span>,
}

impl Row {
    pub fn blank() -> Self {
        Row::default()
    }

    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    /// Terminal columns, not bytes and not chars.
    pub fn width(&self) -> usize {
        self.spans.iter().map(|s| s.text.width()).sum()
    }

    pub fn is_blank(&self) -> bool {
        self.text().trim().is_empty()
    }
}

impl From<Vec<Span>> for Row {
    fn from(spans: Vec<Span>) -> Self {
        Row { spans }
    }
}

/// Rows as one string, styles included, for tests and golden files.
///
/// A styled span is written innermost-last: `[b [c:cyan x]]`. Plain text is
/// written as itself, so the common case stays readable. This exists so a test
/// can assert on *everything* a row carries with one `assert_eq!` — asserting
/// on text alone is how a renderer that lost all its colour passes its tests.
pub fn sketch(rows: &[Row]) -> String {
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        for span in &row.spans {
            let s = span.style;
            let mut open = 0;
            for (flag, tag) in [
                (s.bold, "b"),
                (s.italic, "i"),
                (s.dim, "d"),
                (s.strike, "s"),
                (s.underline, "u"),
            ] {
                if flag {
                    out.push('[');
                    out.push_str(tag);
                    out.push(' ');
                    open += 1;
                }
            }
            if let Some(c) = s.color {
                out.push_str("[c:");
                out.push_str(c.name());
                out.push(' ');
                open += 1;
            }
            if let Some(link) = &span.link {
                out.push_str("[link:");
                out.push_str(link);
                out.push(' ');
                open += 1;
            }
            out.push_str(&span.text);
            for _ in 0..open {
                out.push(']');
            }
        }
    }
    out
}

/// Rows as one string, text only.
pub fn plain(rows: &[Row]) -> String {
    rows.iter().map(|r| r.text()).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sketch_nests_flags_then_colour() {
        let rows = vec![Row::from(vec![
            Span::plain("hi "),
            Span::new("there", Style::new().bold().fg(Color::Cyan)),
        ])];
        assert_eq!(sketch(&rows), "hi [b [c:cyan there]]");
    }

    #[test]
    fn a_blank_row_is_blank_and_has_no_width() {
        assert!(Row::blank().is_blank());
        assert_eq!(Row::blank().width(), 0);
        assert!(Row::from(vec![Span::plain("   ")]).is_blank());
    }

    #[test]
    fn width_is_columns_not_bytes() {
        let row = Row::from(vec![Span::plain("日本")]);
        assert_eq!(row.width(), 4);
        assert_eq!(row.text().len(), 6);
    }

    #[test]
    fn nested_styles_accumulate_and_the_inner_colour_wins() {
        let outer = Style::new().italic().fg(Color::Green);
        let inner = Style::new().bold().fg(Color::Red);
        let merged = inner.over(outer);
        assert!(merged.bold && merged.italic);
        assert_eq!(merged.color, Some(Color::Red));
    }
}
