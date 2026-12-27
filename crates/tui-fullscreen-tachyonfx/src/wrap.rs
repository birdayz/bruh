//! Wrapping rows, keeping track of what each row shows of the text it came
//! from: a selection copies that text, not the rows.

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// A line's text, its spans joined.
pub fn text(line: &Line) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// Columns `text` takes.
pub fn width(text: &str) -> usize {
    text.width()
}

/// The spans of `line` covering bytes `from..to` of its text.
pub fn slice(line: &Line<'static>, from: usize, to: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut at = 0;
    for span in &line.spans {
        let end = at + span.content.len();
        let start = from.max(at);
        let stop = to.min(end);
        if start < stop {
            out.push(Span::styled(
                span.content[start - at..stop - at].to_string(),
                span.style,
            ));
        }
        at = end;
        if at >= to {
            break;
        }
    }
    out
}

/// Where `text` breaks into rows of `width` columns: each row's byte range
/// as shown. A break at a space drops the space (the copied text keeps it);
/// a word longer than a row is cut.
pub fn breaks(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let mut used = 0;
        let mut space = None;
        let mut cut = None;
        for (i, grapheme) in text[start..].grapheme_indices(true) {
            let at = start + i;
            let w = grapheme.width();
            if used + w > width && at > start {
                cut = Some(match space {
                    _ if grapheme == " " => (at, at + 1),
                    Some(space) if space > start => (space, space + 1),
                    _ => (at, at),
                });
                break;
            }
            if grapheme == " " {
                space = Some(at);
            }
            used += w;
        }
        match cut {
            None => {
                out.push((start, text.len()));
                return out;
            }
            Some((shown, next)) => {
                let shown = start + text[start..shown].trim_end_matches(' ').len();
                out.push((start, shown.max(start)));
                start = next;
            }
        }
    }
}

/// One logical line as rows of `width` columns. Its first `decor` bytes are
/// furniture (a gutter, a marker): repeated as blanks on every row after the
/// first, and not part of the text. Each row comes with the byte range of
/// the text (after `decor`) it shows.
pub fn wrap(
    line: &Line<'static>,
    decor: usize,
    width: usize,
) -> (usize, Vec<(Line<'static>, usize, usize)>) {
    let flat = text(line);
    let mut decor = decor.min(flat.len());
    while !flat.is_char_boundary(decor) {
        decor -= 1;
    }
    let mut decor_width = flat[..decor].width();
    if decor_width + 4 > width {
        decor = 0;
        decor_width = 0;
    }
    let content = &flat[decor..];
    let rows = breaks(content, width.saturating_sub(decor_width).max(1));
    let gutter_style = line.spans.first().map_or(Style::default(), |span| {
        Style::default().bg(span.style.bg.unwrap_or_default())
    });
    let rows = rows
        .into_iter()
        .enumerate()
        .map(|(i, (from, to))| {
            let mut spans = if i == 0 {
                slice(line, 0, decor)
            } else if decor_width > 0 {
                vec![Span::styled(" ".repeat(decor_width), gutter_style)]
            } else {
                Vec::new()
            };
            spans.extend(slice(line, decor + from, decor + to));
            let mut shown = Line::from(spans);
            shown.style = line.style;
            (shown, from, to)
        })
        .collect();
    (decor, rows)
}

/// Byte offsets in `text` of the columns `from..to`, counted from its start.
pub fn columns_to_bytes(text: &str, from: usize, to: usize) -> (usize, usize) {
    let mut col = 0;
    let mut start = None;
    let mut end = text.len();
    for (i, grapheme) in text.grapheme_indices(true) {
        if start.is_none() && col + grapheme.width() > from {
            start = Some(i);
        }
        if col >= to {
            end = i;
            break;
        }
        col += grapheme.width().max(if grapheme == "\t" { 1 } else { 0 });
    }
    let start = start.unwrap_or(text.len());
    (start, end.max(start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_break_at_spaces_and_long_words_are_cut() {
        assert_eq!(breaks("aaa bbb ccc", 7), vec![(0, 7), (8, 11)]);
        assert_eq!(breaks("abcdefghij", 4), vec![(0, 4), (4, 8), (8, 10)]);
        assert_eq!(breaks("", 4), vec![(0, 0)]);
    }

    #[test]
    fn a_wrapped_row_repeats_its_gutter_as_blanks() {
        let line = Line::from(vec![Span::raw("12 + "), Span::raw("one two three four")]);
        let (decor, rows) = wrap(&line, 5, 14);
        assert_eq!(decor, 5);
        let texts: Vec<String> = rows.iter().map(|(row, ..)| text(row)).collect();
        assert_eq!(texts, vec!["12 + one two", "     three", "     four"]);
        assert_eq!((rows[1].1, rows[1].2), (8, 13));
    }

    #[test]
    fn columns_map_to_bytes_through_wide_characters() {
        assert_eq!(columns_to_bytes("aé漢b", 2, 4), (3, 6));
        assert_eq!(columns_to_bytes("abc", 1, 99), (1, 3));
    }
}
