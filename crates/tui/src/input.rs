//! The line editor.
//!
//! Pure: a buffer, a cursor, and a history ring. No terminal, no ratatui, so
//! every editing rule below is testable without a pty.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Display columns for one grapheme at a logical body column. Shared by
/// vertical editing and presentation, so tabs and visible controls agree.
pub fn grapheme_columns(grapheme: &str, column: usize) -> usize {
    match grapheme {
        "\t" => 4 - column % 4,
        _ if grapheme.contains(char::is_control) => grapheme.chars().count(),
        _ => grapheme.width().max(1),
    }
}

/// Clipboard transports may turn LF into CR even with bracketed paste enabled.
/// Keep one newline convention in the editor; do not otherwise change the input.
pub fn normalize_newlines(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

/// Multiline text belongs in chat, even when its first line names a command.
pub fn is_command(text: &str) -> bool {
    text.starts_with(':') && !text.contains(['\n', '\r'])
}

/// Byte offsets are used throughout, always at extended grapheme boundaries.
/// Visible characters, not individual codepoints, are the unit of editing.
#[derive(Default)]
pub struct Input {
    buf: String,
    cursor: usize,
    history: Vec<String>,
    /// Where we are while scrolling back. `None` means "editing a fresh line".
    browsing: Option<usize>,
    /// The line being edited when history browsing started, so Down returns to
    /// it rather than leaving the user stranded in the past.
    stashed: String,
    stashed_cursor: usize,
    /// Desired logical display column during a run of vertical movements.
    vertical_column: Option<usize>,
}

impl Input {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.buf
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Byte offset of the cursor.
    ///
    /// The caret's position on screen depends on how the text wraps, which is a
    /// question about the terminal's width — so the layout is worked out where
    /// the width is known and this hands over the one thing it cannot derive.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.edited();
    }

    /// Insert pasted text verbatim, newlines and all.
    ///
    /// A paste is not typing: replaying it as keystrokes would submit at the
    /// first newline and drop everything after it, which is the classic way to
    /// lose half of what someone pasted.
    pub fn insert_str(&mut self, s: &str) {
        self.buf.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.edited();
    }

    pub fn newline(&mut self) {
        self.insert('\n');
    }

    /// Replace `range` with `s` and put the caret after it. For text that
    /// arrives from elsewhere, such as dictation, and replaces itself.
    pub fn replace_range(&mut self, range: std::ops::Range<usize>, s: &str) {
        let mut end = range.end.min(self.buf.len());
        let mut start = range.start.min(end);
        // A range from a buffer that has since changed under it: append.
        if !self.buf.is_char_boundary(start) || !self.buf.is_char_boundary(end) {
            (start, end) = (self.buf.len(), self.buf.len());
        }
        self.buf.replace_range(start..end, s);
        self.cursor = start + s.len();
        self.edited();
    }

    /// Byte range of the logical line the cursor sits on.
    fn line(&self) -> (usize, usize) {
        let start = self.buf[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let end = self.buf[self.cursor..]
            .find('\n')
            .map_or(self.buf.len(), |i| self.cursor + i);
        (start, end)
    }

    /// Move up one logical line, keeping the column where it fits.
    ///
    /// `false` when there is no line above, which is how the caller knows to
    /// reach for history instead. Logical lines, not the wrapped rows on
    /// screen: the buffer does not know the terminal's width, and a cursor that
    /// moved by a number only the renderer knows would be a cursor the tests
    /// cannot check.
    pub fn up(&mut self) -> bool {
        let (start, _) = self.line();
        if start == 0 {
            return false;
        }
        let col = self.vertical_column(start);
        let above_end = start - 1;
        let above_start = self.buf[..above_end].rfind('\n').map_or(0, |i| i + 1);
        self.cursor = at_column(&self.buf, above_start, above_end, col);
        true
    }

    /// Move down one logical line. `false` when there is none.
    pub fn down(&mut self) -> bool {
        let (start, end) = self.line();
        if end == self.buf.len() {
            return false;
        }
        let col = self.vertical_column(start);
        let below_start = end + 1;
        let below_end = self.buf[below_start..]
            .find('\n')
            .map_or(self.buf.len(), |i| below_start + i);
        self.cursor = at_column(&self.buf, below_start, below_end, col);
        true
    }

    pub fn backspace(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.buf.drain(prev..self.cursor);
            self.cursor = prev;
        }
        self.edited();
    }

    pub fn delete(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.buf.drain(self.cursor..next);
        }
        self.edited();
    }

    pub fn left(&mut self) {
        if let Some(prev) = self.prev_boundary() {
            self.cursor = prev;
        }
        self.vertical_column = None;
    }

    pub fn right(&mut self) {
        if let Some(next) = self.next_boundary() {
            self.cursor = next;
        }
        self.vertical_column = None;
    }

    /// To the start of the current line, not of the buffer. On a one-line
    /// prompt these are the same thing; on a pasted paragraph they are not,
    /// and Ctrl-A jumping to the top of a block is not what anyone means by it.
    pub fn home(&mut self) {
        self.cursor = self.line().0;
        self.vertical_column = None;
    }

    /// To the end of the current line.
    pub fn end(&mut self) {
        self.cursor = self.line().1;
        self.vertical_column = None;
    }

    /// To the very end, wherever that is. What recalling a history entry wants:
    /// the caret belongs after the last character, not after the first line.
    fn jump_to_end(&mut self) {
        self.cursor = self.buf.len();
        self.vertical_column = None;
    }

    /// Delete from the cursor back to the start, as readline's Ctrl-U does.
    pub fn kill_to_start(&mut self) {
        self.buf.drain(..self.cursor);
        self.cursor = 0;
        self.vertical_column = None;
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.browsing = None;
        self.stashed.clear();
        self.stashed_cursor = 0;
        self.vertical_column = None;
    }

    /// Take the line, push it to history, and reset.
    ///
    /// Returns `None` for a blank line: submitting whitespace should not cost a
    /// provider round trip, and should not pollute history either.
    pub fn submit(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.buf);
        self.clear();
        if line.trim().is_empty() {
            return None;
        }
        // Consecutive duplicates are noise when scrolling back.
        if self.history.last() != Some(&line) {
            self.history.push(line.clone());
        }
        Some(line)
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.browsing {
            None => {
                self.stashed = std::mem::take(&mut self.buf);
                self.stashed_cursor = self.cursor;
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.browsing = Some(next);
        self.buf = self.history[next].clone();
        self.jump_to_end();
    }

    pub fn history_next(&mut self) {
        let Some(i) = self.browsing else { return };
        if i + 1 < self.history.len() {
            self.browsing = Some(i + 1);
            self.buf = self.history[i + 1].clone();
            self.jump_to_end();
        } else {
            // Past the newest entry is the line we were writing before.
            self.browsing = None;
            self.buf = std::mem::take(&mut self.stashed);
            self.cursor = self.stashed_cursor;
            self.vertical_column = None;
        }
    }

    fn prev_boundary(&self) -> Option<usize> {
        self.buf[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(at, _)| at)
    }

    fn next_boundary(&self) -> Option<usize> {
        self.buf[self.cursor..]
            .graphemes(true)
            .next()
            .map(|g| self.cursor + g.len())
    }

    /// Edits can join what used to be separate clusters on either side of the
    /// caret (a pasted combining mark, ZWJ, or deleting a separator).
    fn edited(&mut self) {
        self.vertical_column = None;
        self.cursor = self
            .buf
            .grapheme_indices(true)
            .map(|(at, _)| at)
            .find(|at| *at >= self.cursor)
            .unwrap_or(self.buf.len());
    }

    fn vertical_column(&mut self, start: usize) -> usize {
        let column = self.vertical_column.unwrap_or_else(|| {
            self.buf[start..self.cursor]
                .graphemes(true)
                .fold(0, |col, g| col + grapheme_columns(g, col))
        });
        self.vertical_column = Some(column);
        column
    }
}

/// Last grapheme boundary at or before a display column, clamped to this
/// logical line. A tab or wide glyph straddling the target is not split.
fn at_column(s: &str, start: usize, end: usize, col: usize) -> usize {
    let mut used = 0;
    for (at, g) in s[start..end].grapheme_indices(true) {
        used += grapheme_columns(g, used);
        if used > col {
            return start + at;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cursor position as a character count, which is what these tests are
    /// about. Where it lands in terminal columns is the renderer's question and
    /// is asked in `view`.
    fn col(i: &Input) -> usize {
        i.text()[..i.cursor()].chars().count()
    }

    fn typed(s: &str) -> Input {
        let mut i = Input::new();
        for c in s.chars() {
            i.insert(c);
        }
        i
    }

    #[test]
    fn pasted_whitespace_survives_submission_and_recall() {
        let text = "\n\t    nested_code()  \n\n";
        let mut i = Input::new();
        i.insert_str(text);
        assert_eq!(i.submit().as_deref(), Some(text));
        i.history_prev();
        assert_eq!(i.text(), text);
    }

    #[test]
    fn editing_pasted_graphemes_never_leaves_half_a_visible_character() {
        for glyph in ["e\u{301}", "👩‍💻", "🇩🇪", "👍🏽", "1️⃣"] {
            let mut i = Input::new();
            i.insert_str(&format!("a{glyph}z"));
            i.left();
            i.left();
            assert_eq!(i.cursor(), 1, "left split {glyph:?}");
            i.right();
            assert_eq!(i.cursor(), 1 + glyph.len(), "right split {glyph:?}");
            i.backspace();
            assert_eq!(i.text(), "az", "backspace split {glyph:?}");
            i.insert_str(glyph);
            i.left();
            i.delete();
            assert_eq!(i.text(), "az", "delete split {glyph:?}");
        }
    }

    #[test]
    fn vertical_movement_never_lands_inside_pasted_graphemes() {
        let mut i = Input::new();
        i.insert_str("e\u{301}x\nab");
        i.left();
        assert!(i.up());
        assert_eq!(i.cursor(), "e\u{301}".len());
        assert!(i.down());
        assert_eq!(&i.text()[..i.cursor()], "e\u{301}x\na");
    }

    #[test]
    fn vertical_columns_survive_tabs_wide_glyphs_and_short_lines() {
        let mut i = Input::new();
        i.insert_str("\tX\n日本X\n\n1234X");
        i.left();
        assert!(i.up());
        assert_eq!(i.cursor(), "\tX\n日本X\n".len());
        assert!(i.up());
        assert_eq!(i.cursor(), "\tX\n日本".len());
        assert!(i.up());
        assert_eq!(i.cursor(), 1);
        assert!(i.down());
        assert_eq!(i.cursor(), "\tX\n日本".len());
        i.left(); // choosing column 2 resets the remembered column 4
        assert!(i.up());
        assert_eq!(i.cursor(), 0, "cannot land inside the tab");
        assert!(i.down());
        assert_eq!(i.cursor(), "\tX\n日".len());
    }

    #[test]
    fn edits_that_join_graphemes_repair_the_caret_boundary() {
        let mut i = Input::new();
        i.insert_str("\u{301}x");
        i.home();
        i.insert('e');
        assert_eq!(i.cursor(), "e\u{301}".len());
        i.backspace();
        assert_eq!(i.text(), "x");

        i.clear();
        i.insert_str("👩X💻");
        i.left();
        i.left();
        i.delete();
        i.insert('\u{200d}');
        assert_eq!(i.text(), "👩‍💻");
        assert_eq!(i.cursor(), i.text().len());
        i.backspace();
        assert!(i.is_empty());
    }

    #[test]
    fn history_restores_the_draft_caret_not_just_its_text() {
        let mut i = Input::new();
        i.insert_str("older");
        i.submit();
        i.insert_str("paste-here");
        i.left();
        i.left();
        let cursor = i.cursor();
        i.history_prev();
        i.history_next();
        assert_eq!(i.text(), "paste-here");
        assert_eq!(i.cursor(), cursor);
    }

    #[test]
    fn types_and_reports_the_column_in_characters() {
        let i = typed("héllo");
        assert_eq!(i.text(), "héllo");
        // Five characters, six bytes. A terminal column count must be the
        // former or the cursor drifts on any non-ascii line.
        assert_eq!(col(&i), 5);
    }

    #[test]
    fn inserts_at_the_cursor_not_the_end() {
        let mut i = typed("ac");
        i.left();
        i.insert('b');
        assert_eq!(i.text(), "abc");
        assert_eq!(col(&i), 2);
    }

    #[test]
    fn backspace_removes_a_whole_character() {
        let mut i = typed("a🦀");
        i.backspace();
        assert_eq!(i.text(), "a");
        // The crab is four bytes; removing one of them would panic on the next
        // slice.
        assert_eq!(col(&i), 1);
    }

    #[test]
    fn editing_at_the_edges_is_a_no_op_not_a_panic() {
        let mut i = Input::new();
        i.backspace();
        i.delete();
        i.left();
        i.right();
        assert!(i.is_empty());
    }

    #[test]
    fn delete_takes_the_character_under_the_cursor() {
        let mut i = typed("abc");
        i.home();
        i.delete();
        assert_eq!(i.text(), "bc");
        assert_eq!(col(&i), 0);
    }

    #[test]
    fn kill_to_start_keeps_the_tail() {
        let mut i = typed("hello world");
        i.left();
        i.left();
        i.left();
        i.left();
        i.left();
        i.kill_to_start();
        assert_eq!(i.text(), "world");
        assert_eq!(col(&i), 0);
    }

    #[test]
    fn submit_preserves_content_and_clears() {
        let mut i = typed("  hi  ");
        assert_eq!(i.submit().as_deref(), Some("  hi  "));
        assert!(i.is_empty());
        assert_eq!(col(&i), 0);
    }

    #[test]
    fn a_blank_line_submits_to_nothing() {
        let mut i = typed("   ");
        assert_eq!(i.submit(), None);
        // And it must not have entered history.
        i.history_prev();
        assert!(i.is_empty());
    }

    #[test]
    fn history_walks_back_and_returns_to_the_draft() {
        let mut i = typed("first");
        i.submit();
        for c in "second".chars() {
            i.insert(c);
        }
        i.submit();
        for c in "draft".chars() {
            i.insert(c);
        }

        i.history_prev();
        assert_eq!(i.text(), "second");
        i.history_prev();
        assert_eq!(i.text(), "first");
        // Already at the oldest: stay there rather than wrapping.
        i.history_prev();
        assert_eq!(i.text(), "first");

        i.history_next();
        assert_eq!(i.text(), "second");
        i.history_next();
        assert_eq!(i.text(), "draft", "the unsent draft was lost");
    }

    #[test]
    fn history_next_without_browsing_does_nothing() {
        let mut i = typed("x");
        i.history_next();
        assert_eq!(i.text(), "x");
    }

    #[test]
    fn consecutive_duplicates_are_not_stored_twice() {
        let mut i = Input::new();
        for _ in 0..2 {
            for c in "same".chars() {
                i.insert(c);
            }
            i.submit();
        }

        i.history_prev();
        assert_eq!(i.text(), "same");
        i.history_prev();
        assert_eq!(i.text(), "same");
        i.history_next();
        // One entry, so Down goes straight back to the empty draft.
        assert!(i.is_empty());
    }

    #[test]
    fn a_newline_stays_in_the_buffer_rather_than_ending_it() {
        let mut i = typed("one");
        i.newline();
        for c in "two".chars() {
            i.insert(c);
        }
        assert_eq!(i.text(), "one\ntwo");
        assert_eq!(i.submit().as_deref(), Some("one\ntwo"));
    }

    /// A paste is not typing. Replayed as keystrokes it would submit at the
    /// first newline and lose the rest, which is most of what was pasted.
    #[test]
    fn pasted_text_arrives_whole_newlines_and_all() {
        let mut i = Input::new();
        i.insert_str("first\nsecond\nthird");
        assert_eq!(i.text(), "first\nsecond\nthird");
        assert_eq!(col(&i), 18);
    }

    #[test]
    fn up_and_down_move_between_lines_keeping_the_column() {
        let mut i = typed("hello\nworld");
        i.home();
        for _ in 0..3 {
            i.right();
        }
        assert!(i.up());
        assert_eq!(col(&i), 3, "column 3 of the first line");
        assert!(i.down());
        assert_eq!(col(&i), 9, "back to column 3 of the second");
    }

    /// The signal the caller needs: there is no line to move to, so Up means
    /// history instead. Without it a half-written paragraph is replaced by a
    /// history recall, which is not a mistake anyone makes twice quietly.
    #[test]
    fn moving_past_the_ends_says_so_instead_of_doing_nothing() {
        let mut i = typed("only one line");
        i.home();
        assert!(!i.up());
        i.end();
        assert!(!i.down());

        let mut two = typed("a\nb");
        assert!(two.up(), "there is a line above");
        assert!(!two.up(), "and only one");
    }

    /// A short line above has nowhere to put column 9, so the caret lands at
    /// its end — which is where every editor puts it.
    #[test]
    fn a_shorter_line_takes_the_caret_at_its_end() {
        let mut i = typed("ab\nlonger line");
        i.end();
        assert!(i.up());
        assert_eq!(col(&i), 2, "clamped to the end of `ab`");
    }

    /// Ctrl-A on a pasted paragraph means the start of this line. Jumping to
    /// the top of the block is not what anyone means by it.
    #[test]
    fn home_and_end_are_line_local_not_buffer_wide() {
        let mut i = typed("first\nsecond");
        i.home();
        assert_eq!(col(&i), 6, "start of the second line");
        i.end();
        assert_eq!(col(&i), 12);
    }

    /// Recalling a multi-line entry has to leave the caret after the last
    /// character, not after the first line.
    #[test]
    fn history_recall_lands_at_the_very_end() {
        let mut i = Input::new();
        i.insert_str("one\ntwo");
        i.submit();

        i.history_prev();

        assert_eq!(i.text(), "one\ntwo");
        assert_eq!(col(&i), 7);
    }
}
