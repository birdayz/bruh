//! The prompt: a multi-line editor drawn under the transcript.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// What the human is writing, and where the caret is (a byte offset).
#[derive(Default, Debug, Clone)]
pub struct Composer {
    text: String,
    cursor: usize,
    history: Vec<String>,
    /// Where Up has gone in the history; `None` while editing the draft.
    recalled: Option<usize>,
    draft: String,
}

/// The composer laid out at a width: its rows, and the caret's row and
/// column.
pub struct Layout {
    pub rows: Vec<String>,
    pub caret: (usize, usize),
}

impl Composer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn insert(&mut self, s: &str) {
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &s);
        self.cursor += s.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.recalled = None;
    }

    /// Take the text to send, remembering it for Up.
    pub fn take(&mut self) -> Option<String> {
        if self.text.trim().is_empty() {
            return None;
        }
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.recalled = None;
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        Some(text)
    }

    /// Put a refused message back.
    pub fn restore(&mut self, text: &str) {
        self.text = text.to_string();
        self.cursor = self.text.len();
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
    }

    pub fn delete(&mut self) {
        let to = self.next_boundary();
        self.text.replace_range(self.cursor..to, "");
    }

    pub fn left(&mut self) {
        self.cursor = self.prev_boundary();
    }

    pub fn right(&mut self) {
        self.cursor = self.next_boundary();
    }

    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
    }

    pub fn end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i);
    }

    pub fn kill_to_start(&mut self) {
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let start = if start == self.cursor { 0 } else { start };
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    pub fn kill_to_end(&mut self) {
        let end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i);
        self.text.replace_range(self.cursor..end, "");
    }

    pub fn delete_word(&mut self) {
        let head = &self.text[..self.cursor];
        let trimmed = head.trim_end();
        let start = trimmed
            .rfind(|c: char| c.is_whitespace())
            .map_or(0, |i| i + 1);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    /// Up a row; recalls history from the first row. False when there was
    /// nowhere to go.
    pub fn up(&mut self, width: usize) -> bool {
        let layout = self.layout(width);
        if layout.caret.0 > 0 {
            self.cursor = self.offset_at(width, layout.caret.0 - 1, layout.caret.1);
            return true;
        }
        let next = match self.recalled {
            None if self.history.is_empty() => return false,
            None => {
                self.draft = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => return false,
            Some(n) => n - 1,
        };
        self.recalled = Some(next);
        self.text = self.history[next].clone();
        self.cursor = self.text.len();
        true
    }

    pub fn down(&mut self, width: usize) -> bool {
        let layout = self.layout(width);
        if layout.caret.0 + 1 < layout.rows.len() {
            self.cursor = self.offset_at(width, layout.caret.0 + 1, layout.caret.1);
            return true;
        }
        match self.recalled {
            None => false,
            Some(n) if n + 1 < self.history.len() => {
                self.recalled = Some(n + 1);
                self.text = self.history[n + 1].clone();
                self.cursor = self.text.len();
                true
            }
            Some(_) => {
                self.recalled = None;
                self.text = std::mem::take(&mut self.draft);
                self.cursor = self.text.len();
                true
            }
        }
    }

    /// The byte offset drawn at `row`, `col` of the layout at `width`.
    fn offset_at(&self, width: usize, row: usize, col: usize) -> usize {
        let mut r = 0;
        let mut c = 0;
        let mut last_on_row = 0;
        for (i, g) in self.text.grapheme_indices(true) {
            if r == row && c >= col {
                return i;
            }
            if g == "\n" {
                if r == row {
                    return i;
                }
                r += 1;
                c = 0;
                continue;
            }
            let w = g.width();
            if c + w > width {
                if r == row {
                    return last_on_row;
                }
                r += 1;
                c = 0;
            }
            if r == row {
                last_on_row = i + g.len();
            }
            c += w;
        }
        self.text.len()
    }

    /// Rows at `width` columns, broken at newlines and where a row is full.
    pub fn layout(&self, width: usize) -> Layout {
        let width = width.max(1);
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut caret = (0, 0);
        for (i, g) in self.text.grapheme_indices(true) {
            if i == self.cursor {
                caret = (rows.len() - 1, col);
            }
            if g == "\n" {
                rows.push(String::new());
                col = 0;
                continue;
            }
            let w = g.width();
            if col + w > width {
                rows.push(String::new());
                col = 0;
                if i == self.cursor {
                    caret = (rows.len() - 1, 0);
                }
            }
            rows.last_mut().unwrap().push_str(g);
            col += w;
        }
        if self.cursor >= self.text.len() {
            if col >= width {
                rows.push(String::new());
                col = 0;
            }
            caret = (rows.len() - 1, col);
        }
        Layout { rows, caret }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_wrapping() {
        let mut c = Composer::default();
        c.insert("hello world");
        c.left();
        c.backspace();
        assert_eq!(c.text(), "hello word");
        c.end();
        c.insert("\nnext");
        let layout = c.layout(4);
        // A caret after a full row is drawn on the next one.
        assert_eq!(layout.rows, ["hell", "o wo", "rd", "next", ""]);
        assert_eq!(layout.caret, (4, 0));
        assert!(c.up(4));
        assert_eq!(c.layout(4).caret.0, 3);
    }

    #[test]
    fn pasted_carriage_returns_are_newlines_and_history_recalls() {
        let mut c = Composer::default();
        c.insert("a\r\nb");
        assert_eq!(c.text(), "a\nb");
        assert_eq!(c.take().as_deref(), Some("a\nb"));
        assert!(c.is_empty());
        assert!(c.up(80));
        assert_eq!(c.text(), "a\nb");
        assert!(c.down(80));
        assert!(c.is_empty());
    }
}
