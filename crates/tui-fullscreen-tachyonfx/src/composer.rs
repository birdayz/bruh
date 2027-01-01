//! The composer: the inline terminal's editor and its history, laid out in
//! rows for a card.

use bruh_tui::dictation::Editor;
use bruh_tui::kit::{Input, normalize_newlines};
use unicode_width::UnicodeWidthStr;

use crate::wrap;

/// Rows the composer shows before it scrolls under the caret.
pub const MAX_ROWS: usize = 8;

#[derive(Default)]
pub struct Composer {
    input: Input,
    /// A lost child recipient: the warning must travel with this draft.
    pub confirm_root_send: bool,
    /// The text's laid out rows, for one width: a large paste is wrapped once
    /// per change, not once per frame.
    layout: Option<(usize, Vec<(usize, usize)>)>,
}

impl Composer {
    pub fn text(&self) -> &str {
        self.input.text()
    }

    pub fn is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// Change the text.
    pub fn edit<R>(&mut self, edit: impl FnOnce(&mut Input) -> R) -> R {
        self.layout = None;
        let result = edit(&mut self.input);
        if self.is_empty() {
            self.confirm_root_send = false;
        }
        result
    }

    /// Move the caret, which keeps the layout.
    pub fn go<R>(&mut self, go: impl FnOnce(&mut Input) -> R) -> R {
        go(&mut self.input)
    }

    /// Up a line, or from the first one to what was sent before. `false`
    /// when there is neither.
    pub fn up(&mut self) -> bool {
        self.go(Input::up) || {
            self.edit(Input::history_prev);
            // Nothing blank is kept in the history.
            !self.is_empty()
        }
    }

    /// Down a line, or from the last one back through the history.
    pub fn down(&mut self) {
        if !self.go(Input::down) {
            self.edit(Input::history_next);
        }
    }

    pub fn insert(&mut self, text: &str) {
        self.edit(|input| input.insert_str(text));
    }

    /// A paste: line endings normalized, tabs kept.
    pub fn paste(&mut self, text: &str) {
        self.insert(&normalize_newlines(text));
    }

    pub fn clear(&mut self) {
        self.edit(Input::clear);
    }

    /// Delete the word before the caret.
    pub fn delete_word(&mut self) {
        let cursor = self.input.cursor();
        let at = self.text()[..cursor]
            .trim_end()
            .rmatch_indices(char::is_whitespace)
            .next()
            .map_or(0, |(i, space)| i + space.len());
        self.edit(|input| input.replace_range(at..cursor, ""));
    }

    /// Rows at `width`, as byte ranges of the text.
    fn rows(&mut self, width: usize) -> &[(usize, usize)] {
        if self.layout.as_ref().is_none_or(|(w, _)| *w != width) {
            let mut rows = Vec::new();
            let mut start = 0;
            for line in self.input.text().split('\n') {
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
        let cursor = self.input.cursor();
        let rows = self.rows(width).to_vec();
        let col = self.text()[rows[row].0..cursor.max(rows[row].0)].width();
        let shown = rows[first..(first + height).min(rows.len())]
            .iter()
            .map(|(from, to)| self.text()[*from..*to].replace('\t', " "))
            .collect();
        (shown, (row - first, col.min(width)))
    }

    /// The first row shown at `width` and `height`, and the caret's row.
    fn window(&mut self, width: usize, height: usize) -> (usize, usize) {
        let cursor = self.input.cursor();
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
            let col = |at: usize| self.text()[*from..at].replace('\t', " ").width();
            placed.push((i - first, col(start), col(end)));
        }
        placed
    }
}

/// Dictation writes at the caret and rewrites its own words as they settle.
impl Editor for Composer {
    fn text(&self) -> &str {
        self.input.text()
    }

    fn cursor(&self) -> usize {
        self.input.cursor()
    }

    fn replace_range(&mut self, range: std::ops::Range<usize>, text: &str) {
        self.edit(|input| input.replace_range(range, text));
    }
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
            c.go(Input::left);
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
        c.go(Input::home);
        c.insert(">");
        assert_eq!(c.text(), "one\n>two three\nfour");
        c.go(Input::end);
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
