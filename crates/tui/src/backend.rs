//! A backend that is *told* where the cursor is instead of asking.
//!
//! ratatui places an inline viewport from a cursor-position report: it writes
//! `CSI 6n` and waits for the answer to come back as *input*. That single query
//! is the most fragile thing this frontend does, and it fails in two ways that
//! look like rendering bugs rather than protocol bugs.
//!
//! It races the key reader. crossterm's `EventStream` parks a thread inside the
//! global input reader while it waits for a key, holding the lock the query
//! needs — and the query takes that lock with a `try_lock_for`, so it does not
//! wait its turn, it gives up and reports a timeout it never spent.
//!
//! And worse: a query that gives up does not cancel. The terminal answers
//! anyway, the answer is parsed, nothing matches it to a waiting caller, and it
//! sits in crossterm's queue — where the *next* query finds it, before its own
//! answer arrives, and believes it. Ask twice from two different places and the
//! second one is told where the cursor was the first time. That put the viewport
//! nine rows above where it belonged, and `insert_before` then scrolled from the
//! wrong origin and drew the live region over the conversation: a tool's call
//! and result, the answer that followed it, and the turn's cost line, all gone.
//!
//! None of it is necessary. The cursor is only ever somewhere we put it, so the
//! answer is something we already know. This backend hands ratatui that answer
//! and never touches the wire.
//!
//! The one thing we genuinely cannot know is where the shell left the cursor
//! when we started. Preserve-mode resize recovery also queries where the
//! terminal reflowed it; rebuild mode resets to a known origin. Queries run
//! while our owned input reader is paused — see `TermScreen` and `Keys`.
//!
//! Size is also a snapshot. Ratatui's autoresize clears the whole screen on a
//! horizontal shrink; it must never run implicitly over durable transcript.
//! `TermScreen` detects ioctl changes and explicitly rebuilds this backend.

use crate::OutputRow;
use std::io::{self, Stdout, Write};

use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

pub struct Known {
    inner: CrosstermBackend<Output<Stdout>>,
    /// Where the cursor is, as far as anything here is concerned.
    at: Position,
    size: Size,
}

impl Known {
    /// A backend whose cursor is known to be at `at`.
    ///
    /// The caller is asserting that, and is expected to have just put it there.
    pub fn at(at: Position, size: Size) -> Self {
        Known {
            inner: CrosstermBackend::new(Output {
                sink: std::io::stdout(),
                pending: None,
            }),
            at,
            size,
        }
    }

    pub fn writer(&mut self) -> &mut impl Write {
        &mut self.inner
    }

    pub fn begin_batch(&mut self) {
        self.inner.writer_mut().begin();
    }

    /// The caller checks the independent SIGWINCH generation too, so a
    /// same-size bounce cannot validate a frame encoded against destroyed cells.
    pub fn commit_batch(&mut self, generation_valid: bool) -> io::Result<bool> {
        let valid =
            generation_valid && crossterm::terminal::size()? == (self.size.width, self.size.height);
        self.inner.writer_mut().commit(valid)
    }
}

/// A styled row with no absolute cursor addressing. Let the terminal advance
/// through wide glyphs itself: a queued row can be consumed at a different
/// width after Foot resumes its PTY reader. Coordinates here are synthetic and
/// consecutive within each link run, so we remove each run's initial CUP.
/// Inline and exit scrollback add OSC 8 here. Live fullscreen uses the same
/// link_columns mapping in a post-draw pass before diffing cells.
pub fn row(line: impl Into<OutputRow>, width: u16) -> io::Result<Vec<u8>> {
    let line = line.into();
    let targets = link_columns(&line, width as usize);
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier, Style},
        widgets::{Paragraph, Widget},
    };
    let area = Rect::new(0, 0, width, 1);
    let mut old = Buffer::empty(area);
    let mut new = Buffer::empty(area);
    // Line styles only cover occupied cells. Extend just the background to
    // unused columns, not text attributes such as underline or strikethrough.
    let style = Style {
        bg: line.style.bg,
        ..Style::default()
    };
    Paragraph::new(line.line.clone())
        .style(style)
        .render(area, &mut new);
    for (old, new) in old.content.iter_mut().zip(&new.content) {
        old.set_symbol(if new.symbol() == " " { "x" } else { " " });
    }
    let end = new
        .content
        .iter()
        .rposition(|cell| {
            cell.symbol() != " "
                || cell.bg != Color::Reset
                || cell
                    .modifier
                    .intersects(Modifier::UNDERLINED | Modifier::REVERSED | Modifier::CROSSED_OUT)
        })
        .map_or(0, |index| index + 1);
    let cells: Vec<_> = old
        .diff_iter(&new)
        .filter(|(x, _, _)| (*x as usize) < end)
        .collect();
    let mut bytes = Vec::new();
    let mut from = 0;
    while from < cells.len() {
        let target = targets[cells[from].0 as usize];
        let to = (from + 1..cells.len())
            .find(|&i| targets[cells[i].0 as usize] != target)
            .unwrap_or(cells.len());
        let mut styled = Vec::new();
        CrosstermBackend::new(&mut styled).draw(
            cells[from..to]
                .iter()
                .enumerate()
                .map(|(x, (_, _, cell))| (x as u16, 0, *cell)),
        )?;
        let prefix = b"\x1b[1;1H";
        if !styled.starts_with(prefix) {
            return Err(io::Error::other("unexpected styled-row cursor encoding"));
        }
        if let Some(target) = target {
            bytes.extend_from_slice(b"\x1b]8;;");
            bytes.extend_from_slice(target.as_bytes());
            bytes.extend_from_slice(b"\x1b\\");
        }
        bytes.extend_from_slice(&styled[prefix.len()..]);
        if target.is_some() {
            bytes.extend_from_slice(b"\x1b]8;;\x1b\\");
        }
        from = to;
    }
    Ok(bytes)
}

fn safe_target(target: &str) -> bool {
    target.len() <= 8 * 1024
        && !target.chars().any(|c| c.is_control() || c.is_whitespace())
        && target.split_once(':').is_some_and(|(scheme, rest)| {
            !rest.is_empty()
                && ["http", "https", "mailto", "file"]
                    .iter()
                    .any(|allowed| scheme.eq_ignore_ascii_case(allowed))
        })
}

/// Validated OSC 8 destinations by display column, including clipping and padding.
pub fn link_columns(row: &OutputRow, width: usize) -> Vec<Option<&str>> {
    use ratatui::layout::Alignment;
    use unicode_segmentation::UnicodeSegmentation;
    use unicode_width::UnicodeWidthStr;

    let links: Vec<_> = row
        .links
        .iter()
        .filter(|link| safe_target(&link.target))
        .collect();
    let mut columns = Vec::with_capacity(width);
    let mut at = 0;
    'spans: for span in &row.spans {
        for grapheme in span.content.graphemes(true) {
            let start = at;
            at += grapheme.len();
            if grapheme.contains(char::is_control) {
                continue;
            }
            let cells = grapheme.width();
            if cells > width {
                continue;
            }
            if columns.len() + cells > width {
                break 'spans;
            }
            let target = links
                .iter()
                .find(|link| link.range.start <= start && at <= link.range.end)
                .map(|link| link.target.as_ref());
            columns.extend(std::iter::repeat_n(target, cells));
        }
    }
    let padding = width.saturating_sub(columns.len());
    let offset = match row.alignment.unwrap_or(Alignment::Left) {
        Alignment::Left => 0,
        Alignment::Center => (width / 2).saturating_sub(columns.len() / 2),
        Alignment::Right => padding,
    };
    let mut out = vec![None; offset];
    out.extend(columns);
    out.resize(width, None);
    out
}

/// [`row`] for each line, in order. Each row costs microseconds and a resumed
/// transcript has thousands, so a long run is split across threads.
pub fn rows(lines: Vec<OutputRow>, width: u16) -> io::Result<Vec<Vec<u8>>> {
    const PER_THREAD: usize = 128;
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let threads = (*THREADS
        .get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get())))
    .min(lines.len() / PER_THREAD);
    if threads < 2 {
        return lines.into_iter().map(|line| row(line, width)).collect();
    }
    let per = lines.len().div_ceil(threads);
    let mut lines = lines.into_iter();
    let parts: Vec<Vec<_>> = (0..threads)
        .map(|_| lines.by_ref().take(per).collect())
        .collect();
    std::thread::scope(|scope| {
        let parts: Vec<_> = parts
            .into_iter()
            .map(|part| {
                scope.spawn(move || {
                    part.into_iter()
                        .map(|line| row(line, width))
                        .collect::<io::Result<Vec<_>>>()
                })
            })
            .collect();
        let mut out = Vec::new();
        for part in parts {
            out.extend(
                part.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
            );
        }
        Ok(out)
    })
}

/// A complete reset and replay, encoded without touching the terminal. History
/// uses ordinary CRLF output; live rows never scroll. ED2 precedes ED3 because
/// some terminals archive the screen when clearing it.
pub fn replay(
    history: Vec<OutputRow>,
    live: &[OutputRow],
    cursor: (u16, u16),
    size: Size,
) -> io::Result<Vec<u8>> {
    use crossterm::{cursor::*, style::Print};
    let height = live.len().min(size.height as usize).max(1);
    let mut bytes = Vec::new();
    crossterm::queue!(
        bytes,
        Hide,
        Print("\x1b]133;C\x1b\\"),
        crossterm::style::ResetColor,
        crossterm::style::SetAttribute(crossterm::style::Attribute::Reset),
        MoveTo(0, 0),
        Print("\x1b[2J\x1b[3J\x1b[?7h")
    )?;
    let padding = (size.height as usize).saturating_sub(history.len() + height);
    bytes.extend_from_slice("\r\n".repeat(padding).as_bytes());
    for row in rows(history, size.width)? {
        bytes.extend(row);
        bytes.extend_from_slice(b"\r\n");
    }
    // Reserve the live frame before painting it. The last history row must
    // scroll, not a partly painted prompt or status bar.
    bytes.extend_from_slice("\r\n".repeat(height - 1).as_bytes());
    if height > 1 {
        crossterm::queue!(bytes, MoveUp((height - 1) as u16))?;
    }
    crossterm::queue!(bytes, Print("\x1b[?7l\x1b]133;A;k=s\x1b\\"), SavePosition)?;
    for (i, line) in live.iter().take(height).enumerate() {
        if i > 0 {
            crossterm::queue!(bytes, MoveDown(1), MoveToColumn(0))?;
        }
        bytes.extend(row(line.clone(), size.width)?);
    }
    crossterm::queue!(bytes, RestorePosition)?;
    if cursor.1 > 0 {
        crossterm::queue!(bytes, MoveDown(cursor.1))?;
    }
    crossterm::queue!(bytes, MoveToColumn(cursor.0), Show)?;
    Ok(bytes)
}

/// Ratatui flushes between scrolling and drawing. During transcript insertion
/// those flushes must remain off-wire until the whole chunk has been validated.
struct Output<W> {
    sink: W,
    pending: Option<Vec<u8>>,
}

impl<W: Write> Output<W> {
    fn begin(&mut self) {
        assert!(self.pending.is_none(), "nested terminal batch");
        self.pending = Some(Vec::new());
    }

    fn commit(&mut self, valid: bool) -> io::Result<bool> {
        let bytes = self.pending.take().expect("terminal batch was started");
        if !valid {
            return Ok(false);
        }
        self.sink.write_all(&bytes)?;
        self.sink.flush()?;
        Ok(true)
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(pending) = &mut self.pending {
            pending.extend_from_slice(bytes);
            Ok(bytes.len())
        } else {
            self.sink.write(bytes)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.pending.is_some() {
            Ok(())
        } else {
            self.sink.flush()
        }
    }
}

impl Backend for Known {
    type Error = std::io::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        // Whatever it drew, it left the cursor after the last cell. Nothing
        // reads the position between a draw and the `set_cursor_position` that
        // follows it, but a backend that lied here would be a trap for the next
        // person.
        let mut last = None;
        let mut bytes = Vec::new();
        CrosstermBackend::new(&mut bytes)
            .draw(content.inspect(|(x, y, _)| last = Some((*x, *y))))?;
        // Encoding a large diff can span a resize (or a scheduling pause).
        // Do not let its old CUP coordinates erase the newly moved transcript.
        // TermScreen will rebuild the buffers at the next resize boundary.
        if self.inner.writer().pending.is_none()
            && crossterm::terminal::size()? != (self.size.width, self.size.height)
        {
            return Ok(());
        }
        std::io::Write::write_all(&mut self.inner, &bytes)?;
        if let Some((x, y)) = last {
            self.at = Position::new(x.saturating_add(1), y);
        }
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)?;
        // Newlines at the bottom of the screen scroll instead of descending, so
        // the row this ends on is not simply `y + n`. Every caller moves the
        // cursor explicitly afterwards; this only has to not be nonsense.
        self.at.x = 0;
        self.at.y = self.at.y.saturating_add(n);
        Ok(())
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    /// The whole point: answered from memory, not from the terminal.
    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        Ok(self.at)
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        let at = position.into();
        self.at = at;
        self.inner.set_cursor_position(at)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, kind: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(kind)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Backend::flush(&mut self.inner)
    }

    fn scroll_region_up(
        &mut self,
        region: std::ops::Range<u16>,
        amount: u16,
    ) -> Result<(), Self::Error> {
        self.inner.scroll_region_up(region, amount)
    }

    fn scroll_region_down(
        &mut self,
        region: std::ops::Range<u16>,
        amount: u16,
    ) -> Result<(), Self::Error> {
        // Foot's reverse scroll backs the grid into its scrollback ring,
        // erasing history above the screen. Delete the rows this move would
        // discard first: Foot advances its ring before retreating, and other
        // terminals merely clear those doomed rows early. No terminal-specific
        // detection or copying of transcript cells is needed.
        let amount = amount.min(region.end.saturating_sub(region.start));
        if amount == 0 {
            return Ok(());
        }
        if amount == region.end - region.start {
            // Nothing survives the move. Also avoids a one-row DECSTBM, which
            // real terminals reject (leaving the previous margins active).
            for row in region {
                crossterm::queue!(
                    self.inner,
                    crossterm::cursor::MoveTo(0, row),
                    crossterm::terminal::Clear(crossterm::terminal::ClearType::CurrentLine),
                )?;
            }
            return Backend::flush(&mut self.inner);
        }
        crossterm::queue!(
            self.inner,
            crossterm::style::Print(format!("\x1b[{};{}r", region.start + 1, region.end)),
            crossterm::cursor::MoveTo(0, region.end - amount),
            crossterm::style::Print(format!("\x1b[{amount}M")),
        )?;
        self.inner.scroll_region_down(region, amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_rows_are_encoded_in_order_as_one_at_a_time() {
        use ratatui::{
            style::{Color, Style},
            text::{Line, Span},
        };
        let lines: Vec<Line<'static>> = (0..1000)
            .map(|n| {
                Line::from(vec![
                    Span::styled(
                        format!("{n} 界"),
                        Style::default().fg(Color::Indexed(n as u8)),
                    ),
                    Span::raw(" ".repeat(n % 9)),
                ])
            })
            .collect();
        let expected: Vec<_> = lines
            .iter()
            .map(|line| row(line.clone(), 40).unwrap())
            .collect();
        assert_eq!(
            rows(lines.into_iter().map(Into::into).collect(), 40).unwrap(),
            expected
        );
    }

    #[test]
    fn flowing_rows_preserve_styles_and_wide_glyphs_without_cursor_addresses() {
        use ratatui::{
            style::{Color, Style},
            text::{Line, Span},
        };
        let bytes = row(
            Line::from(vec![
                Span::styled("  界é👩‍💻", Style::default().fg(Color::Blue).bold()),
                Span::raw(" tail  "),
            ]),
            30,
        )
        .unwrap();
        let encoded = String::from_utf8(bytes).unwrap();
        let text = sgr_text(&encoded);
        assert_eq!(text, "  界é👩‍💻 tail");
        assert!(encoded.contains("\x1b[1m"), "bold was lost: {encoded:?}");
        assert!(!row(Line::from(""), 80).unwrap().contains(&b'H'));
    }

    fn sgr_text(encoded: &str) -> String {
        let mut chars = encoded.chars();
        let mut text = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                assert_eq!(chars.next(), Some('['));
                loop {
                    let ch = chars.next().unwrap();
                    if ch == 'm' {
                        break;
                    }
                    assert!(
                        ch.is_ascii_digit() || ch == ';',
                        "non-SGR control: {encoded:?}"
                    );
                }
            } else {
                text.push(ch);
            }
        }
        text
    }

    #[test]
    fn row_backgrounds_fill_unused_columns_after_wrapping_without_losing_span_styles() {
        use ratatui::{
            style::{Color, Style},
            text::{Line, Span},
        };
        use unicode_width::UnicodeWidthStr;
        let background = Color::Rgb(1, 2, 3);
        let lines = [
            Line::default(),
            Line::from("short"),
            Line::from(vec![
                Span::styled("界é👩‍💻 ", Style::default().fg(Color::Green).bold()),
                Span::raw("a long line that wraps"),
            ]),
        ];
        for width in [10, 23, 80] {
            for source in &lines {
                let mut source = source.clone();
                source.style = source.style.bg(background);
                for line in crate::view::wrap_line(source, width) {
                    let text = line.to_string();
                    let encoded = String::from_utf8(row(line, width as u16).unwrap()).unwrap();
                    let shown = sgr_text(&encoded);
                    assert_eq!(shown.width(), width, "{encoded:?}");
                    assert_eq!(shown.trim_end(), text.trim_end());
                    assert!(encoded.contains("48;2;1;2;3"), "{encoded:?}");
                    if shown.contains('界') {
                        assert!(encoded.contains("\x1b[1m"), "bold lost: {encoded:?}");
                        assert!(encoded.contains("38;5;2;"), "green lost: {encoded:?}");
                    }
                }
            }
            let plain = String::from_utf8(row(Line::from("plain"), width as u16).unwrap()).unwrap();
            assert_eq!(sgr_text(&plain), "plain");
            assert!(!plain.contains("48;2;"), "background leaked: {plain:?}");
            let underlined = String::from_utf8(
                row(
                    Line::styled("plain", Style::default().underlined()),
                    width as u16,
                )
                .unwrap(),
            )
            .unwrap();
            assert_eq!(
                sgr_text(&underlined),
                "plain",
                "text attributes must not pad the row"
            );
        }
    }

    fn linked_row(label: &str, target: &str) -> OutputRow {
        OutputRow {
            line: ratatui::text::Line::from(label.to_owned()),
            links: vec![crate::LinkRange {
                range: 0..label.len(),
                target: target.into(),
            }],
        }
    }

    fn osc_text(encoded: &str) -> Vec<(Option<String>, String)> {
        let mut chars = encoded.chars();
        let mut target = None;
        let mut runs: Vec<(Option<String>, String)> = Vec::new();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                match chars.next().unwrap() {
                    '[' => loop {
                        let ch = chars.next().unwrap();
                        if ch == 'm' {
                            break;
                        }
                        assert!(
                            ch.is_ascii_digit() || ch == ';',
                            "non-SGR control: {encoded:?}"
                        );
                    },
                    ']' => {
                        let mut osc = String::new();
                        loop {
                            let ch = chars.next().unwrap();
                            if ch == '\x1b' {
                                assert_eq!(chars.next(), Some('\\'));
                                break;
                            }
                            osc.push(ch);
                        }
                        let uri = osc.strip_prefix("8;;").expect("only OSC8 in a row");
                        if uri.is_empty() {
                            assert!(target.take().is_some(), "closing an inactive link");
                        } else {
                            assert!(target.is_none(), "nested link");
                            target = Some(uri.to_owned());
                        }
                    }
                    other => panic!("unexpected escape: {other:?}"),
                }
            } else if let Some(last) = runs.last_mut().filter(|last| last.0 == target) {
                last.1.push(ch);
            } else {
                runs.push((target.clone(), ch.to_string()));
            }
        }
        assert!(target.is_none(), "hyperlink leaked beyond the row");
        runs
    }

    #[test]
    fn osc8_wraps_styled_unicode_labels_not_gutters_padding_or_other_content() {
        let target = "https://example.com/oauth?state=complete-destination&redirect_uri=https%3A%2F%2Flocalhost%2Fcallback";
        let source = format!("before [**界面** e\u{301} 👩‍💻 sign in]({target}) after");
        let rows =
            crate::view::md_lines_with_palette(&source, 15, &crate::MarkdownPalette::default());
        let mut linked = String::new();
        let mut all = String::new();
        for row in rows {
            let row = row.prepend_span(ratatui::text::Span::raw("  │ "));
            let row = crate::view::background(row, Some([1, 2, 3]));
            let encoded = String::from_utf8(self::row(row, 20).unwrap()).unwrap();
            assert!(encoded.contains("48;2;1;2;3"));
            for (uri, text) in osc_text(&encoded) {
                all.push_str(&text);
                if let Some(uri) = uri {
                    assert_eq!(uri, target);
                    assert!(!text.contains('│'));
                    linked.push_str(&text);
                }
            }
            assert!(!encoded.contains("(https://"));
        }
        assert!(all.contains("before"));
        assert!(all.contains("after"));
        assert_eq!(linked.replace(' ', ""), "界面e\u{301}👩‍💻signin");
    }

    #[test]
    fn unicode_link_columns_follow_alignment_and_clipping_without_changing_text() {
        use ratatui::layout::Alignment;
        let target = "https://example.com/complete-target";
        for alignment in [Alignment::Left, Alignment::Center, Alignment::Right] {
            for (width, label) in [
                (1, "界e\u{301}👩‍💻x"),
                (2, "界e\u{301}👩‍💻x"),
                (3, "界e\u{301}👩‍💻x"),
                (5, "界e\u{301}👩‍💻x"),
                (20, "界e\u{301}👩‍💻x"),
                (4, "a"),
                (6, "abc"),
            ] {
                let mut linked = linked_row(label, target);
                linked.line.alignment = Some(alignment);
                let plain = String::from_utf8(row(linked.line.clone(), width).unwrap()).unwrap();
                let encoded = String::from_utf8(row(linked, width).unwrap()).unwrap();
                let runs = osc_text(&encoded);
                assert_eq!(
                    runs.iter().map(|run| run.1.as_str()).collect::<String>(),
                    sgr_text(&plain)
                );
                for (uri, text) in runs {
                    if let Some(uri) = uri {
                        assert_eq!(uri, target);
                        assert!(!text.contains(' '), "alignment padding linked: {encoded:?}");
                    } else {
                        assert!(text.chars().all(|ch| ch == ' '));
                    }
                }
            }
        }
    }

    #[test]
    fn unsafe_and_oversized_targets_fall_back_to_the_same_styled_label() {
        use ratatui::style::Style;
        let mut rejected = vec![
            "javascript:alert(1)".to_owned(),
            "data:text/plain,no".into(),
            "ssh://example.com".into(),
            "relative/path".into(),
            "https:".into(),
            "https://example.com/has space".into(),
            format!("https://example.com/{}", "x".repeat(8192)),
        ];
        for ch in (0..=0x9f)
            .filter_map(char::from_u32)
            .filter(|ch| ch.is_control())
        {
            rejected.push(format!("https://example.com/{ch}injected"));
        }
        for target in rejected {
            assert!(!safe_target(&target), "{target:?}");
            let mut linked = linked_row("label", &target);
            linked.line.style = Style::new().green().bold();
            let expected = row(linked.line.clone(), 20).unwrap();
            assert_eq!(row(linked, 20).unwrap(), expected, "{target:?}");
        }
        for target in [
            "https://example.com/界?q=1&b=2",
            "HTTP://example.com",
            "mailto:test@example.com",
            "file:///tmp/test",
        ] {
            let encoded = String::from_utf8(row(linked_row("label", target), 20).unwrap()).unwrap();
            assert_eq!(
                osc_text(&encoded),
                [(Some(target.to_owned()), "label".to_owned())]
            );
        }
        let boundary = format!(
            "https://example.com/{}",
            "x".repeat(8192 - "https://example.com/".len())
        );
        assert!(safe_target(&boundary));
        let encoded = String::from_utf8(row(linked_row("label", &boundary), 20).unwrap()).unwrap();
        assert_eq!(osc_text(&encoded), [(Some(boundary), "label".to_owned())]);
    }

    #[test]
    fn adjacent_links_switch_targets_and_each_row_closes_before_the_next_row() {
        let mut first = linked_row("one", "https://one.example");
        first.line.spans.push(ratatui::text::Span::raw("two"));
        first.links.push(crate::LinkRange {
            range: 3..6,
            target: "https://two.example".into(),
        });
        let encoded = String::from_utf8(
            rows(vec![first, ratatui::text::Line::from("plain").into()], 20)
                .unwrap()
                .concat(),
        )
        .unwrap();
        assert_eq!(
            osc_text(&encoded),
            [
                (Some("https://one.example".to_owned()), "one".to_owned()),
                (Some("https://two.example".to_owned()), "two".to_owned()),
                (None, "plain".to_owned()),
            ]
        );
    }

    #[test]
    fn replay_erases_display_before_history_and_reserves_live_rows_before_painting() {
        use ratatui::text::Line;
        let bytes = replay(
            vec![Line::from("history").into()],
            &[Line::from("live").into(), Line::from("status").into()],
            (3, 0),
            Size::new(10, 4),
        )
        .unwrap();
        let encoded = String::from_utf8(bytes).unwrap();
        let reset = encoded.find("\x1b[2J\x1b[3J\x1b[?7h").unwrap();
        let history = encoded.find("history").unwrap();
        let reserve = encoded.find("\r\n\r\n\x1b[1A").unwrap();
        let save = encoded.find("\x1b7").unwrap();
        let live = encoded.find("live").unwrap();
        assert!(reset < history && history < reserve && reserve < save && save < live);
        assert!(encoded.ends_with("\x1b8\x1b[4G\x1b[?25h"));
        assert!(
            !encoded[live..].contains('\n'),
            "live frame must never scroll"
        );
        assert!(
            !encoded.contains("\x1b[6n"),
            "replay must not query placement"
        );
    }

    #[test]
    fn a_rejected_batch_never_leaks_its_clear_scroll_or_cursor_save() {
        let mut output = Output {
            sink: Vec::new(),
            pending: None,
        };
        output.write_all(b"committed transcript").unwrap();
        output.begin();
        // These are separate flushes in ratatui's insertion path. A resize
        // between scroll and draw used to discard only the draw, losing rows.
        for bytes in [b"\x1b[J".as_slice(), b"\x1b[1S", b"replacement", b"\x1b7"] {
            output.write_all(bytes).unwrap();
            output.flush().unwrap();
            assert_eq!(output.sink, b"committed transcript");
        }
        assert!(!output.commit(false).unwrap());
        assert_eq!(output.sink, b"committed transcript");
        assert!(output.pending.is_none());
    }

    #[test]
    fn a_retried_batch_commits_once_in_order_and_normal_writes_resume() {
        let mut output = Output {
            sink: Vec::new(),
            pending: None,
        };
        output.begin();
        output.write_all(b"old geometry").unwrap();
        assert!(!output.commit(false).unwrap());
        output.begin();
        for bytes in [b"clear".as_slice(), b"scroll", b"refitted rows", b"save"] {
            output.write_all(bytes).unwrap();
            output.flush().unwrap();
        }
        assert!(output.commit(true).unwrap());
        output.write_all(b"live").unwrap();
        output.flush().unwrap();
        assert_eq!(output.sink, b"clearscrollrefitted rowssavelive");
    }
}
