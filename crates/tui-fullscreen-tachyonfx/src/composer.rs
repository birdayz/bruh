//! The composer: a multi-line editor for the next message.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::wrap;

/// Rows the composer shows before it scrolls under the caret.
pub const MAX_ROWS: usize = 8;

#[derive(Default)]
pub struct Composer {
    text: String,
    /// Byte offset of the caret.
    cursor: usize,
    /// The text's laid out rows, for one width: a large paste is wrapped once
    /// per change, not once per frame.
    layout: Option<(usize, Vec<(usize, usize)>)>,
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn changed(&mut self) {
        self.layout = None;
    }

    pub fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.changed();
    }

    /// A paste: line endings normalized, tabs kept.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        self.insert(&text);
    }

    pub fn take(&mut self) -> String {
        self.cursor = 0;
        self.changed();
        std::mem::take(&mut self.text)
    }

    pub fn clear(&mut self) {
        self.take();
    }

    fn prev_boundary(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |g| self.cursor + g.len())
    }

    pub fn backspace(&mut self) {
        let at = self.prev_boundary();
        self.text.replace_range(at..self.cursor, "");
        self.cursor = at;
        self.changed();
    }

    pub fn delete(&mut self) {
        let at = self.next_boundary();
        self.text.replace_range(self.cursor..at, "");
        self.changed();
    }

    pub fn left(&mut self) {
        self.cursor = self.prev_boundary();
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary();
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    pub fn home(&mut self) {
        self.cursor = self.line_start();
    }

    pub fn end(&mut self) {
        self.cursor = self.line_end();
    }

    /// Up a line, keeping the column; `false` on the first line.
    pub fn up(&mut self) -> bool {
        let start = self.line_start();
        if start == 0 {
            return false;
        }
        let col = self.text[start..self.cursor].width();
        let prev_start = self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = prev_start + column_byte(&self.text[prev_start..start - 1], col);
        true
    }

    /// Down a line, keeping the column; `false` on the last line.
    pub fn down(&mut self) -> bool {
        let end = self.line_end();
        if end == self.text.len() {
            return false;
        }
        let col = self.text[self.line_start()..self.cursor].width();
        let next_start = end + 1;
        let next_end = self.text[next_start..]
            .find('\n')
            .map_or(self.text.len(), |i| next_start + i);
        self.cursor = next_start + column_byte(&self.text[next_start..next_end], col);
        true
    }

    /// Delete the word before the caret.
    pub fn delete_word(&mut self) {
        let before = &self.text[..self.cursor];
        let trimmed = before.trim_end();
        let at = trimmed
            .rmatch_indices(char::is_whitespace)
            .next()
            .map_or(0, |(i, space)| i + space.len());
        self.text.replace_range(at..self.cursor, "");
        self.cursor = at;
        self.changed();
    }

    /// Rows at `width`, as byte ranges of the text.
    fn rows(&mut self, width: usize) -> &[(usize, usize)] {
        if self.layout.as_ref().is_none_or(|(w, _)| *w != width) {
            let mut rows = Vec::new();
            let mut start = 0;
            for line in self.text.split('\n') {
                for (from, to) in wrap::breaks(line, width) {
                    rows.push((start + from, start + to));
                }
                start += line.len() + 1;
            }
            self.layout = Some((width, rows));
        }
        &self.layout.as_ref().expect("laid out").1
    }

    /// How many rows the text takes at `width`, capped at [`MAX_ROWS`].
    pub fn height(&mut self, width: usize) -> usize {
        self.rows(width).len().clamp(1, MAX_ROWS)
    }

    /// The rows shown at `width`, at most `height` of them around the
    /// caret, and where the caret is among them (row, column).
    pub fn view(&mut self, width: usize, height: usize) -> (Vec<String>, (usize, usize)) {
        let (first, row) = self.window(width, height);
        let cursor = self.cursor;
        let rows = self.rows(width).to_vec();
        let col = self.text[rows[row].0..cursor.max(rows[row].0)].width();
        let shown = rows[first..(first + height).min(rows.len())]
            .iter()
            .map(|(from, to)| self.text[*from..*to].replace('\t', " "))
            .collect();
        (shown, (row - first, col.min(width)))
    }

    /// The first row shown at `width` and `height`, and the caret's row.
    fn window(&mut self, width: usize, height: usize) -> (usize, usize) {
        let cursor = self.cursor;
        let rows = self.rows(width);
        // The caret's row: the last one starting at or before it, a row
        // break between two rows of a wrapped line belonging to the later.
        let row = rows
            .iter()
            .rposition(|(from, _)| *from <= cursor)
            .unwrap_or(0);
        ((row + 1).saturating_sub(height), row)
    }

    /// Where bytes `range` of the text are drawn among the rows [`Self::view`]
    /// shows: (row, first column, last column) per row they touch.
    pub fn place(
        &mut self,
        width: usize,
        height: usize,
        range: std::ops::Range<usize>,
    ) -> Vec<(usize, usize, usize)> {
        let (first, _) = self.window(width, height);
        let rows = self.rows(width).to_vec();
        let mut placed = Vec::new();
        for (i, (from, to)) in rows.iter().enumerate().skip(first).take(height) {
            let (start, end) = (range.start.max(*from), range.end.min(*to));
            if start >= end {
                continue;
            }
            let col = |at: usize| self.text[*from..at].replace('\t', " ").width();
            placed.push((i - first, col(start), col(end)));
        }
        placed
    }
}

/// Dictation writes at the caret and rewrites its own words as they settle.
impl bruh_tui::dictation::Editor for Composer {
    fn text(&self) -> &str {
        &self.text
    }

    fn cursor(&self) -> usize {
        self.cursor
    }

    fn replace_range(&mut self, range: std::ops::Range<usize>, text: &str) {
        let mut end = range.end.min(self.text.len());
        let mut start = range.start.min(end);
        // A range from a text that has since changed under it: append.
        if !self.text.is_char_boundary(start) || !self.text.is_char_boundary(end) {
            (start, end) = (self.text.len(), self.text.len());
        }
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        self.changed();
    }
}

/// The byte offset of column `col` in `line`, or its end.
fn column_byte(line: &str, col: usize) -> usize {
    let mut w = 0;
    for (i, g) in line.grapheme_indices(true) {
        if w >= col {
            return i;
        }
        w += g.width();
    }
    line.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictation_splices_at_the_caret_and_takes_itself_back() {
        use bruh_tui::dictation::Splice;
        let mut c = Composer::default();
        c.insert("fix this please");
        for _ in 0.." please".len() {
            c.left();
        }
        let mut splice = Splice::at(&c);
        splice.show(&mut c, "und", "dann");
        assert_eq!(c.text(), "fix this und dann please");
        splice.show(&mut c, "und dann.", "");
        assert_eq!(c.text(), "fix this und dann. please");
        splice.remove(&mut c);
        assert_eq!(c.text(), "fix this please");
    }

    #[test]
    fn editing_moves_through_lines_and_pastes_normalize_line_endings() {
        let mut c = Composer::default();
        c.paste("one\r\ntwo three\r\nfour");
        assert_eq!(c.text(), "one\ntwo three\nfour");
        assert!(c.up());
        c.home();
        c.insert(">");
        assert_eq!(c.text(), "one\n>two three\nfour");
        c.end();
        c.delete_word();
        assert_eq!(c.text(), "one\n>two \nfour");
        assert_eq!(c.height(80), 3);
        let (rows, caret) = c.view(80, 2);
        assert_eq!(rows, vec!["one".to_string(), ">two ".to_string()]);
        assert_eq!(caret, (1, 5));
    }

    #[test]
    fn delete_word_respects_multibyte_spaces() {
        let mut c = Composer::default();
        c.paste("one\u{a0}two");
        c.delete_word();
        assert_eq!(c.text(), "one\u{a0}");
        c.delete_word();
        assert!(c.is_empty());
    }

    #[test]
    fn a_large_paste_shows_the_last_page() {
        let mut c = Composer::default();
        let text: String = (0..50_000).map(|i| format!("line {i}\n")).collect();
        c.paste(&text);
        assert_eq!(c.height(100), MAX_ROWS);
        let (rows, _) = c.view(100, MAX_ROWS);
        assert_eq!(rows.len(), MAX_ROWS);
        assert_eq!(rows[MAX_ROWS - 2], "line 49999");
    }
}
