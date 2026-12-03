//! Width-aware wrapping of styled text.
//!
//! Wrapping happens here, at the point where Markdown becomes rows, and not in
//! the frontend: a sealed row is one that will never be redrawn, so the width
//! it was laid out at has to be the width it is measured at. A frontend that
//! re-wrapped afterwards would be deciding, after the fact, something this
//! crate already promised.

use crate::style::{Span, Style};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// One grapheme cluster with the style it inherited.
struct Cell<'a> {
    text: &'a str,
    style: Style,
    link: Option<&'a std::sync::Arc<str>>,
    width: usize,
}

fn cells<'a>(spans: &'a [Span]) -> Vec<Cell<'a>> {
    let mut out = Vec::new();
    for span in spans {
        for g in span.text.graphemes(true) {
            out.push(Cell {
                text: g,
                style: span.style,
                link: span.link.as_ref(),
                width: g.width(),
            });
        }
    }
    out
}

fn coalesce(cells: &[Cell<'_>]) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    for cell in cells {
        match out.last_mut() {
            Some(last) if last.style == cell.style && last.link.as_ref() == cell.link => {
                last.text.push_str(cell.text)
            }
            _ => out.push(Span {
                text: cell.text.to_owned(),
                style: cell.style,
                link: cell.link.cloned(),
            }),
        }
    }
    out
}

/// Break `spans` into rows no wider than `width`, at spaces where possible.
///
/// Trailing spaces at a break are dropped, and so are the spaces the break ran
/// into — a wrapped line must not start with the whitespace that caused it.
/// Greedy and left to right, which is also what makes partial sealing sound:
/// appending text can only ever change the last row.
pub fn wrap(spans: &[Span], width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    let cells = cells(spans);
    if cells.is_empty() {
        return vec![Vec::new()];
    }

    let mut rows = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        // Whitespace that a previous break ran into never starts a row.
        while start < cells.len() && cells[start].text == " " {
            start += 1;
        }
        if start >= cells.len() {
            break;
        }
        let mut used = 0;
        let mut at = start;
        // Last index a row could end at, exclusive, with the space dropped.
        let mut fold: Option<usize> = None;
        while at < cells.len() {
            let next = used + cells[at].width;
            if next > width && at > start {
                break;
            }
            used = next;
            at += 1;
            if cells.get(at).is_some_and(|c| c.text == " ") {
                fold = Some(at);
            }
            // A single glyph wider than the row: take it and move on, or
            // nothing ever fits and this loops forever.
            if used >= width {
                break;
            }
        }
        let end = if at < cells.len() && cells[at].text != " " {
            fold.unwrap_or(at)
        } else {
            at
        };
        let end = end.max(start + 1);
        rows.push(coalesce(trim_end(&cells[start..end])));
        start = end;
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    rows
}

fn trim_end<'c, 'a>(cells: &'c [Cell<'a>]) -> &'c [Cell<'a>] {
    let mut end = cells.len();
    while end > 0 && cells[end - 1].text == " " {
        end -= 1;
    }
    &cells[..end]
}

/// Break at the width and nowhere else. For code, where a space is content.
pub fn hard_wrap(text: &str, style: Style, width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    if text.width() <= width {
        return vec![vec![Span::new(text, style)]];
    }
    let mut rows = Vec::new();
    let mut row = String::new();
    let mut used = 0;
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w > width && !row.is_empty() {
            rows.push(vec![Span::new(std::mem::take(&mut row), style)]);
            used = 0;
        }
        row.push_str(g);
        used += w;
    }
    if !row.is_empty() {
        rows.push(vec![Span::new(row, style)]);
    }
    rows
}

/// [`hard_wrap`] for a row that is already several styled spans.
pub fn hard_wrap_spans(spans: Vec<Span>, width: usize) -> Vec<Vec<Span>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut row: Vec<Span> = Vec::new();
    let mut used = 0;
    for span in spans {
        let mut text = String::new();
        for g in span.text.graphemes(true) {
            let w = g.width();
            if used + w > width && (used > 0) {
                if !text.is_empty() {
                    row.push(Span {
                        text: std::mem::take(&mut text),
                        style: span.style,
                        link: span.link.clone(),
                    });
                }
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            text.push_str(g);
            used += w;
        }
        if !text.is_empty() {
            row.push(Span {
                text,
                style: span.style,
                link: span.link.clone(),
            });
        }
    }
    if !row.is_empty() || rows.is_empty() {
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::{Color, Row, plain, sketch};

    fn rows(spans: Vec<Span>, width: usize) -> Vec<Row> {
        wrap(&spans, width).into_iter().map(Row::from).collect()
    }

    #[test]
    fn breaks_at_the_last_space_that_fits() {
        let out = rows(vec![Span::plain("hello world again")], 12);
        assert_eq!(plain(&out), "hello world\nagain");
    }

    #[test]
    fn a_break_eats_the_space_it_broke_at() {
        let out = rows(vec![Span::plain("aaa bbb")], 3);
        assert_eq!(plain(&out), "aaa\nbbb");
    }

    #[test]
    fn a_word_longer_than_the_row_is_cut_rather_than_lost() {
        let out = rows(vec![Span::plain("aaaaaaa bb")], 4);
        assert_eq!(plain(&out), "aaaa\naaa\nbb");
    }

    #[test]
    fn style_survives_a_break_in_the_middle_of_it() {
        let out = rows(
            vec![
                Span::plain("say "),
                Span::new("hello world", Style::new().bold()),
            ],
            10,
        );
        assert_eq!(sketch(&out), "say [b hello]\n[b world]");
    }

    #[test]
    fn width_one_terminates() {
        let out = rows(vec![Span::plain("ab cd")], 1);
        assert_eq!(plain(&out), "a\nb\nc\nd");
    }

    #[test]
    fn wide_glyphs_are_measured_in_columns() {
        let out = rows(vec![Span::plain("日本語")], 4);
        assert_eq!(plain(&out), "日本\n語");
    }

    #[test]
    fn nothing_wraps_to_one_empty_row() {
        assert_eq!(wrap(&[], 10).len(), 1);
        assert!(wrap(&[], 10)[0].is_empty());
    }

    #[test]
    fn appending_only_ever_changes_the_last_row() {
        // The property partial sealing rests on. Grow a paragraph one word at a
        // time; every row but the last must be byte-identical to before.
        let words = "the quick brown fox jumps over the lazy dog and keeps on going";
        let mut prev: Vec<Vec<Span>> = Vec::new();
        let mut text = String::new();
        for word in words.split(' ') {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(word);
            let now = wrap(&[Span::plain(text.clone())], 13);
            let stable = prev.len().saturating_sub(1);
            assert_eq!(
                &prev[..stable],
                &now[..stable.min(now.len())],
                "rows before the last changed at {text:?}"
            );
            prev = now;
        }
    }

    #[test]
    fn wrapping_preserves_destinations_without_merging_adjacent_links() {
        let spans = vec![
            Span::plain("界e\u{301}ab").with_link("https://one.test/path?full=target"),
            Span::plain("cd").with_link("https://two.test"),
            Span::plain("ef"),
        ];
        for rows in [wrap(&spans, 3), hard_wrap_spans(spans.clone(), 3)] {
            assert!(rows.len() > 1);
            let flat: Vec<_> = rows.iter().flatten().collect();
            assert_eq!(
                flat.iter().map(|s| s.text.as_str()).collect::<String>(),
                "界e\u{301}abcdef"
            );
            for span in flat {
                let expected = if "cd".contains(&span.text) {
                    Some("https://two.test")
                } else if "ef".contains(&span.text) {
                    None
                } else {
                    Some("https://one.test/path?full=target")
                };
                assert_eq!(span.link.as_deref(), expected, "{span:?}");
            }
        }
    }

    #[test]
    fn hard_wrap_keeps_spaces_because_code_is_not_prose() {
        let out = hard_wrap("  let x = 1;", Style::new().fg(Color::Green), 8);
        let out: Vec<Row> = out.into_iter().map(Row::from).collect();
        assert_eq!(plain(&out), "  let x \n= 1;");
    }
}
