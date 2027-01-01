//! A terminal, as far as the thing under test can tell.
//!
//! Asserting on rendering means asserting on a *screen*, and a screen is not
//! what a program writes — it is what a terminal does with what a program
//! writes. `\x1b[3;1H` is not "row 3"; it is row 3 of a grid that a scroll may
//! have moved since. Checking the byte stream instead is how you convince
//! yourself a caret is in the right place while it is visibly in the wrong one.
//!
//! So this keeps the grid. Every sequence the frontend can emit is handled and
//! **anything else panics**, which is the point: a permissive emulator quietly
//! models something other than the terminal the user has, and then the tests
//! agree with each other rather than with reality. If bruh starts emitting
//! something new, a test says so.
//!
//! Scope is what crossterm and ratatui actually produce, which is a small
//! subset of VT100 plus the two DEC modes we ask for by name.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Background {
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Cell {
    ch: char,
    /// Only what a test could reasonably assert on: a foreground colour index
    /// or `None` for the default, and the three attributes this frontend sets.
    /// Markdown is the reason bold and italic are here — a heading that lost
    /// its weight would otherwise pass every test.
    fg: Option<u8>,
    bg: Option<Background>,
    dim: bool,
    bold: bool,
    italic: bool,
    /// OSC 8 target, as an index into `Vt::links`; 0 is no link.
    link: u32,
}

impl Default for Cell {
    fn default() -> Self {
        Cell {
            ch: ' ',
            fg: None,
            bg: None,
            dim: false,
            bold: false,
            italic: false,
            link: 0,
        }
    }
}

impl Cell {
    /// What of this cell's style a person can see. A blank shows only its
    /// background and link; its foreground and weight are invisible.
    fn visible(self) -> Cell {
        if self.ch == ' ' {
            Cell {
                bg: self.bg,
                link: self.link,
                ..Cell::default()
            }
        } else {
            self
        }
    }
}

struct SavedScreen {
    w: usize,
    h: usize,
    grid: Vec<Cell>,
    cx: usize,
    cy: usize,
    saved_cursor: (usize, usize),
    top: usize,
    bot: usize,
}

pub struct Vt {
    w: usize,
    h: usize,
    grid: Vec<Cell>,
    /// Zero-based, and allowed to sit one column past the right edge the way a
    /// real terminal's deferred wrap does.
    pub cx: usize,
    pub cy: usize,
    /// DECSC/DECRC, independent of the visible editor caret.
    saved_cursor: (usize, usize),
    pub visible: bool,
    /// DEC autowrap. The real frontend disables it because its rows are already
    /// physically wrapped and must not be reflowed together on resize.
    pub auto_wrap: bool,
    /// Inclusive top, exclusive bottom. DECSTBM, which ratatui uses to scroll
    /// the region above the viewport without touching the viewport.
    top: usize,
    bot: usize,
    fg: Option<u8>,
    bg: Option<Background>,
    dim: bool,
    bold: bool,
    italic: bool,
    /// The OSC 8 hyperlink being written, as an index into `links`.
    link: u32,
    /// Every hyperlink target seen, so a cell can carry an index; 0 is none.
    links: Vec<String>,
    /// Every window title set with OSC 0 or 2, in order.
    pub titles: Vec<String>,
    /// `scrollback`, row for row, with each row's visible styles: see
    /// `styled_row`.
    pub styled_scrollback: Vec<String>,
    /// Set while a synchronized update is open. Nothing is drawn differently —
    /// the point is to be able to assert that every paint is wrapped in one,
    /// and that none is left open.
    pub sync_depth: i32,
    /// DECSET is a boolean, not a nesting counter. Count redundant begins so
    /// tests catch guards whose inner end exposes an unfinished outer update.
    pub nested_sync_begins: usize,
    /// Opt-in snapshots of every externally visible grid mutation, not just
    /// the final grid of a PTY read. This catches even one-command blank frames.
    pub capture_frames: bool,
    pub frames: Vec<Vec<String>>,
    /// Everything that scrolled off the top, in order. Scrollback is where most
    /// of a session ends up, so a test that cannot see it can only check the
    /// last few rows.
    pub scrollback: Vec<String>,
    pub history_clears: usize,
    /// Foot advances its scrollback ring even for a partial forward scroll,
    /// and consumes history on a reverse scroll. Opt in to that behaviour;
    /// ordinary VT geometry alone cannot catch the resulting transcript loss.
    pub scrollback_ring: bool,
    /// Foot wraps screen-relative negative cursor positions through its ring,
    /// then clamps them to the bottom, not the top, after a height shrink.
    pub resize_clamp_to_bottom: bool,
    /// DEC private modes currently set, so a test can assert bracketed paste is
    /// actually on rather than assuming it.
    pub modes: std::collections::BTreeSet<u16>,
    /// Replies the terminal owes the program — a cursor position report, so
    /// far. Drained by the pty loop and written back to the master.
    pub replies: Vec<u8>,
    /// Cursor-position queries observed. Resize handling asks once after startup;
    /// unlike dimensions, this proves the application processed SIGWINCH.
    pub cursor_reports: usize,
    /// Whether to claim support for the kitty keyboard protocol. Off by
    /// default, because most terminals do not have it and the fallbacks are
    /// what most people will actually be using.
    pub kitty: bool,
    /// The primary grid while DEC mode 1049 has an alternate screen open.
    primary: Option<SavedScreen>,
    /// Bytes that arrived mid-sequence and have not resolved yet. A read from a
    /// pty splits wherever it likes, including inside an escape sequence.
    pending: Vec<u8>,
}

impl Vt {
    pub fn new(w: usize, h: usize) -> Self {
        Vt {
            w,
            h,
            grid: vec![Cell::default(); w * h],
            cx: 0,
            cy: 0,
            saved_cursor: (0, 0),
            visible: true,
            auto_wrap: true,
            top: 0,
            bot: h,
            fg: None,
            bg: None,
            dim: false,
            bold: false,
            italic: false,
            link: 0,
            links: vec![String::new()],
            titles: Vec::new(),
            styled_scrollback: Vec::new(),
            sync_depth: 0,
            nested_sync_begins: 0,
            capture_frames: false,
            frames: Vec::new(),
            scrollback: Vec::new(),
            history_clears: 0,
            scrollback_ring: false,
            resize_clamp_to_bottom: false,
            modes: std::collections::BTreeSet::new(),
            replies: Vec::new(),
            cursor_reports: 0,
            kitty: false,
            primary: None,
            pending: Vec::new(),
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    /// One row, trailing blanks removed.
    pub fn row(&self, y: usize) -> String {
        let mut s: String = (0..self.w)
            .map(|x| self.grid[y * self.w + x].ch)
            .filter(|ch| *ch != '\0')
            .collect();
        while s.ends_with(' ') {
            s.pop();
        }
        s
    }

    /// Every row, trailing blanks removed, blank rows kept — a blank row is a
    /// layout fact and dropping it would hide a region that grew and never
    /// shrank.
    pub fn rows(&self) -> Vec<String> {
        (0..self.h).map(|y| self.row(y)).collect()
    }

    /// One row with what a person can see of its styles: each change of
    /// colour, weight, background or hyperlink is written inline as `⟦…⟧`
    /// before the cells it applies to, and `⟦⟧` returns to the default.
    /// Trailing blanks are removed, as in `row`, unless something visible
    /// (a background or a link) is on them.
    pub fn styled_row(&self, y: usize) -> String {
        self.styled_cells(&self.grid[y * self.w..(y + 1) * self.w])
    }

    fn styled_cells(&self, cells: &[Cell]) -> String {
        let end = cells
            .iter()
            .rposition(|cell| cell.visible() != Cell::default())
            .map_or(0, |at| at + 1);
        let mut out = String::new();
        let mut current = Cell::default();
        for cell in &cells[..end] {
            if cell.ch == '\0' {
                continue;
            }
            let seen = Cell {
                ch: ' ',
                ..cell.visible()
            };
            // A blank inside a styled run does not interrupt it.
            let same = if cell.ch == ' ' {
                (seen.bg, seen.link) == (current.bg, current.link)
            } else {
                seen == current
            };
            if !same {
                current = seen;
                out.push('⟦');
                let mut parts = Vec::new();
                if let Some(fg) = seen.fg {
                    parts.push(format!("fg{fg}"));
                }
                match seen.bg {
                    Some(Background::Indexed(n)) => parts.push(format!("bg{n}")),
                    Some(Background::Rgb(r, g, b)) => {
                        parts.push(format!("bg#{r:02x}{g:02x}{b:02x}"))
                    }
                    None => {}
                }
                for (on, name) in [
                    (seen.dim, "dim"),
                    (seen.bold, "bold"),
                    (seen.italic, "italic"),
                ] {
                    if on {
                        parts.push(name.into());
                    }
                }
                if seen.link != 0 {
                    parts.push(format!("link={}", self.links[seen.link as usize]));
                }
                out.push_str(&parts.join(" "));
                out.push('⟧');
            }
            out.push(cell.ch);
        }
        out
    }

    /// `transcript`, with styles: see `styled_row`.
    pub fn styled_transcript(&self) -> Vec<String> {
        let mut all = self.styled_scrollback.clone();
        all.extend((0..self.h).map(|y| self.styled_row(y)));
        all
    }

    /// `styled_transcript`, with the primary screen an alternate screen is
    /// covering between the scrollback and the alternate screen's rows: every
    /// row the session has written, wherever it sits now. Returns the rows,
    /// the index of the cursor's row among them, and where the alternate
    /// screen's rows begin when one is open.
    pub fn styled_document(&self) -> (Vec<String>, usize, Option<usize>) {
        let mut all = self.styled_scrollback.clone();
        if let Some(primary) = &self.primary {
            all.extend(
                primary
                    .grid
                    .chunks(primary.w)
                    .take(primary.h)
                    .map(|cells| self.styled_cells(cells)),
            );
        }
        let alternate = self.primary.is_some().then_some(all.len());
        let cursor = all.len() + self.cy;
        all.extend((0..self.h).map(|y| self.styled_row(y)));
        (all, cursor, alternate)
    }

    /// The screen as a block of text, for `assert_eq!` against a literal.
    pub fn screen(&self) -> String {
        let mut out = self.rows().join("\n");
        while out.ends_with('\n') {
            out.pop();
        }
        out
    }

    /// The rows from the first non-blank one to the last, which is the part a
    /// person would call "the screen" when most of it is empty.
    pub fn trimmed(&self) -> Vec<String> {
        let rows = self.rows();
        let first = rows.iter().position(|r| !r.is_empty());
        let last = rows.iter().rposition(|r| !r.is_empty());
        match (first, last) {
            (Some(a), Some(b)) => rows[a..=b].to_vec(),
            _ => Vec::new(),
        }
    }

    /// The row the prompt is on.
    ///
    /// The last one wearing the marker, because a queued message is indented
    /// under the same shape and the prompt is always below them. `row` strips
    /// trailing blanks, so an empty prompt is `">"` and not `"> "` — a helper
    /// exists so that is stated once rather than in every test.
    pub fn prompt(&self) -> Option<usize> {
        self.rows()
            .iter()
            .rposition(|r| r == ">" || r.starts_with("> "))
    }

    /// Everything the session has shown: what scrolled off the top, then what
    /// is still on screen.
    ///
    /// Most of a session lives above the fold. A test that can only see the
    /// visible rows can only check the last few seconds of it, and would start
    /// failing the moment a script grew a step.
    pub fn transcript(&self) -> Vec<String> {
        let mut all = self.scrollback.clone();
        all.extend(self.rows());
        all
    }

    /// The status bar: the row under the prompt.
    pub fn status(&self) -> String {
        match self.prompt() {
            Some(y) if y + 1 < self.h => self.row(y + 1),
            _ => String::new(),
        }
    }

    /// The diagnostics badge at the right end of the status bar, e.g. `⚠ 1`.
    pub fn diagnostics_badge(&self) -> Option<String> {
        let status = self.status();
        let mut words = status.rsplitn(3, ' ');
        let count = words.next()?;
        let symbol = words.next()?;
        (matches!(symbol, "i" | "!" | "⚠")
            && !count.is_empty()
            && count.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("{symbol} {count}"))
    }

    /// What is typed in the prompt, without the marker.
    pub fn typed(&self) -> String {
        match self.prompt() {
            Some(y) => self
                .row(y)
                .strip_prefix('>')
                .unwrap_or_default()
                .trim_start_matches(' ')
                .to_string(),
            None => String::new(),
        }
    }

    /// Whether a cell is dim, which is how this frontend marks everything that
    /// is not the model talking.
    pub fn dim_at(&self, x: usize, y: usize) -> bool {
        self.grid[y * self.w + x].dim
    }

    pub fn fg_at(&self, x: usize, y: usize) -> Option<u8> {
        self.grid[y * self.w + x].fg
    }

    pub fn bg_at(&self, x: usize, y: usize) -> Option<Background> {
        self.grid[y * self.w + x].bg
    }

    pub fn bold_at(&self, x: usize, y: usize) -> bool {
        self.grid[y * self.w + x].bold
    }

    pub fn italic_at(&self, x: usize, y: usize) -> bool {
        self.grid[y * self.w + x].italic
    }

    /// The attributes of the first non-blank cell of a row, which is what a
    /// test asking "is that heading bold?" means.
    pub fn style_of(&self, y: usize) -> (Option<u8>, bool, bool, bool) {
        let at = (0..self.w).find(|x| self.grid[y * self.w + x].ch != ' ');
        match at {
            Some(x) => {
                let c = self.grid[y * self.w + x];
                (c.fg, c.dim, c.bold, c.italic)
            }
            None => (None, false, false, false),
        }
    }

    /// Move the live tail as terminal reflow can do when its width changes.
    ///
    /// The destination is expected to be blank; this deliberately models only
    /// the replaceable tail, not a terminal's complete logical-line reflow.
    pub fn displace_tail_up(&mut self, rows: usize, amount: usize) {
        assert!(rows <= self.h);
        assert!(amount <= self.h - rows);
        let from = self.h - rows;
        let to = from - amount;
        let tail = self.grid[from * self.w..].to_vec();
        for cell in &mut self.grid[to * self.w..] {
            *cell = Cell::default();
        }
        self.grid[to * self.w..(to + rows) * self.w].copy_from_slice(&tail);
        self.cy = self.cy.saturating_sub(amount);
        if self.saved_cursor.1 >= from {
            self.saved_cursor.1 = self.saved_cursor.1.saturating_sub(amount);
        }
    }

    /// Kitty copies a redrawable prompt relative to the active cursor, but
    /// does not move DECSC to that copied origin. Keep that distinction when
    /// testing output which was queued before the terminal consumed a resize.
    pub fn displace_redrawable_tail_up(&mut self, rows: usize, amount: usize) {
        let saved = self.saved_cursor;
        self.displace_tail_up(rows, amount);
        self.saved_cursor = saved;
    }

    fn save_screen(&self) -> SavedScreen {
        SavedScreen {
            w: self.w,
            h: self.h,
            grid: self.grid.clone(),
            cx: self.cx,
            cy: self.cy,
            saved_cursor: self.saved_cursor,
            top: self.top,
            bot: self.bot,
        }
    }

    fn restore_screen(&mut self, saved: SavedScreen) {
        self.w = saved.w;
        self.h = saved.h;
        self.grid = saved.grid;
        self.cx = saved.cx;
        self.cy = saved.cy;
        self.saved_cursor = saved.saved_cursor;
        self.top = saved.top;
        self.bot = saved.bot;
    }

    /// Grow the screen by adding rows below the existing grid.
    ///
    /// Some terminals preserve physical rows on a vertical resize instead of
    /// revealing scrollback above the cursor. The application must handle both.
    pub fn grow_below(&mut self, h: usize) {
        assert!(h >= self.h);
        if let Some(saved) = self.primary.take() {
            let alternate = self.save_screen();
            self.restore_screen(saved);
            self.grow_below(h);
            let primary = self.save_screen();
            self.restore_screen(alternate);
            self.primary = Some(primary);
        }
        let mut next = vec![Cell::default(); self.w * h];
        next[..self.grid.len()].copy_from_slice(&self.grid);
        self.grid = next;
        self.h = h;
        self.top = 0;
        self.bot = h;
    }

    /// Shrink by discarding rows below the existing grid. Some terminals do
    /// this when the cursor and all content still fit above the new bottom.
    pub fn shrink_below(&mut self, h: usize) {
        assert!(h > 0 && h <= self.h);
        if let Some(saved) = self.primary.take() {
            let alternate = self.save_screen();
            self.restore_screen(saved);
            self.shrink_below(h);
            let primary = self.save_screen();
            self.restore_screen(alternate);
            self.primary = Some(primary);
        }
        self.grid.truncate(self.w * h);
        self.h = h;
        self.top = 0;
        self.bot = h;
        self.cy = self.cy.min(h - 1);
        self.saved_cursor.1 = self.saved_cursor.1.min(h - 1);
    }

    pub fn resize(&mut self, w: usize, h: usize) {
        if let Some(saved) = self.primary.take() {
            let alternate = self.save_screen();
            self.restore_screen(saved);
            self.resize(w, h);
            let primary = self.save_screen();
            self.restore_screen(alternate);
            self.primary = Some(primary);
            self.resize_alternate(w, h);
            return;
        }
        self.resize_primary(w, h);
    }

    fn resize_alternate(&mut self, w: usize, h: usize) {
        let mut next = vec![Cell::default(); w * h];
        for y in 0..self.h.min(h) {
            for x in 0..self.w.min(w) {
                next[y * w + x] = self.grid[y * self.w + x];
            }
        }
        self.grid = next;
        self.w = w;
        self.h = h;
        self.top = 0;
        self.bot = h;
        self.cx = self.cx.min(w.saturating_sub(1));
        self.cy = self.cy.min(h.saturating_sub(1));
        self.saved_cursor.0 = self.saved_cursor.0.min(w.saturating_sub(1));
        self.saved_cursor.1 = self.saved_cursor.1.min(h.saturating_sub(1));
    }

    fn resize_primary(&mut self, w: usize, h: usize) {
        // A terminal keeps the cursor's end of the screen anchored on a vertical
        // resize. Growing reveals scrollback above it; shrinking moves rows above
        // it back into scrollback. Modelling that catches code which clears from
        // a pre-resize coordinate and erases the transcript now occupying it.
        let (old_from, new_from, moved) = if h >= self.h {
            let revealed = (h - self.h).min(self.scrollback.len());
            (0, revealed, revealed as isize)
        } else {
            // Discard unused rows below the cursor before pushing any prefix
            // into scrollback. A prior grow may have left spare rows there;
            // scrolling by the entire height delta would hide the live cursor
            // and clamp its saved origin away from the text it actually marks.
            let last_content = (0..self.h)
                .rfind(|&y| {
                    self.grid[y * self.w..(y + 1) * self.w]
                        .iter()
                        .any(|cell| cell.ch != ' ')
                })
                .unwrap_or(0);
            let removed = self
                .cy
                .max(last_content)
                .saturating_add(1)
                .saturating_sub(h);
            let rows: Vec<String> = (0..removed).map(|y| self.row(y)).collect();
            self.scrollback.extend(rows);
            let styled: Vec<String> = (0..removed).map(|y| self.styled_row(y)).collect();
            self.styled_scrollback.extend(styled);
            (removed, 0, -(removed as isize))
        };
        let restored = if moved > 0 {
            self.styled_scrollback
                .truncate(self.styled_scrollback.len().saturating_sub(moved as usize));
            self.scrollback
                .split_off(self.scrollback.len() - moved as usize)
        } else {
            Vec::new()
        };

        let mut next = vec![Cell::default(); w * h];
        for (y, row) in restored.iter().enumerate() {
            let mut x = 0;
            for ch in row.chars() {
                let width = ch.width().unwrap_or(0);
                if width == 0 || x + width > w {
                    continue;
                }
                next[y * w + x].ch = ch;
                for offset in 1..width {
                    next[y * w + x + offset].ch = '\0';
                }
                x += width;
            }
        }
        let copy = (self.h - old_from).min(h.saturating_sub(new_from));
        for y in 0..copy {
            for x in 0..self.w.min(w) {
                next[(y + new_from) * w + x] = self.grid[(y + old_from) * self.w + x];
            }
        }
        self.grid = next;
        self.w = w;
        self.h = h;
        self.top = 0;
        self.bot = h;
        self.cx = self.cx.min(w.saturating_sub(1));
        let resized_row = |row: usize| {
            if self.resize_clamp_to_bottom && (row as isize + moved) < 0 {
                h.saturating_sub(1)
            } else {
                row.saturating_add_signed(moved).min(h.saturating_sub(1))
            }
        };
        self.cy = resized_row(self.cy);
        self.saved_cursor.0 = self.saved_cursor.0.min(w.saturating_sub(1));
        self.saved_cursor.1 = resized_row(self.saved_cursor.1);
    }

    /// Feed bytes from the program. Partial sequences are held for next time.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let buf = std::mem::take(&mut self.pending);
        let mut i = 0;
        while i < buf.len() {
            match buf[i] {
                0x1b => match self.escape(&buf[i..]) {
                    // Incomplete: keep it and wait for the rest.
                    None => {
                        self.pending = buf[i..].to_vec();
                        return;
                    }
                    Some(used) => i += used,
                },
                b'\r' => {
                    self.cx = 0;
                    i += 1;
                }
                b'\n' => {
                    self.newline();
                    i += 1;
                }
                0x08 => {
                    self.cx = self.cx.saturating_sub(1);
                    i += 1;
                }
                0x07 => i += 1,
                b => {
                    // UTF-8, decoded as a unit: a character is one cell (or two
                    // for a wide one) and feeding it byte by byte would put
                    // mojibake in the grid.
                    let len = utf8_len(b);
                    if i + len > buf.len() {
                        self.pending = buf[i..].to_vec();
                        return;
                    }
                    let s = String::from_utf8_lossy(&buf[i..i + len]).to_string();
                    for ch in s.chars() {
                        self.put(ch);
                    }
                    i += len;
                }
            }
            if self.capture_frames && self.sync_depth == 0 {
                let snapshot = self.transcript();
                if self.frames.last() != Some(&snapshot) {
                    self.frames.push(snapshot);
                }
            }
        }
    }

    fn put(&mut self, ch: char) {
        let width = ch.width().unwrap_or(0);
        if width == 0 {
            return;
        }
        if !self.auto_wrap {
            self.cx = self.cx.min(self.w - 1);
            if self.cx + width > self.w {
                return;
            }
        } else if self.cx >= self.w || self.cx + width > self.w {
            self.cx = 0;
            self.newline();
        }
        let at = self.cy * self.w + self.cx;
        let cell = Cell {
            ch,
            fg: self.fg,
            bg: self.bg,
            dim: self.dim,
            bold: self.bold,
            italic: self.italic,
            link: self.link,
        };
        self.grid[at] = cell;
        for offset in 1..width {
            self.grid[at + offset] = Cell { ch: '\0', ..cell };
        }
        self.cx += width;
        if !self.auto_wrap {
            self.cx = self.cx.min(self.w - 1);
        }
    }

    fn newline(&mut self) {
        if self.cy + 1 == self.bot {
            self.scroll_up(1);
        } else if self.cy + 1 < self.h {
            self.cy += 1;
        }
    }

    /// Scroll the current region up, keeping whatever left the top of the
    /// *screen* — not of the region, since only the former is really gone.
    fn scroll_up(&mut self, n: usize) {
        for _ in 0..n {
            if (self.top == 0 || self.scrollback_ring) && self.primary.is_none() {
                self.scrollback.push(self.row(self.top));
                self.styled_scrollback.push(self.styled_row(self.top));
            }
            for y in self.top..self.bot.saturating_sub(1) {
                for x in 0..self.w {
                    self.grid[y * self.w + x] = self.grid[(y + 1) * self.w + x];
                }
            }
            let last = self.bot.saturating_sub(1);
            for x in 0..self.w {
                self.grid[last * self.w + x] = Cell::default();
            }
        }
    }

    fn scroll_down(&mut self, n: usize) {
        for _ in 0..n {
            if self.scrollback_ring && self.primary.is_none() {
                self.scrollback.pop();
                self.styled_scrollback.pop();
            }
            for y in (self.top + 1..self.bot).rev() {
                for x in 0..self.w {
                    self.grid[y * self.w + x] = self.grid[(y - 1) * self.w + x];
                }
            }
            for x in 0..self.w {
                self.grid[self.top * self.w + x] = Cell::default();
            }
        }
    }

    /// Consume one escape sequence. `None` if it is not all here yet.
    fn escape(&mut self, b: &[u8]) -> Option<usize> {
        if b.len() < 2 {
            return None;
        }
        match b[1] {
            // The browser's graphics negotiation (graphics::QUERY) has no
            // screen effect. Ignore exactly that probe, even in a split read.
            b'_' => {
                const QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[?1016$p\x1b[16t\x1b[>q\x1b[?1;1;0S\x1b[c";
                assert!(
                    b.starts_with(QUERY) || QUERY.starts_with(b),
                    "unexpected graphics sequence"
                );
                (b.len() >= QUERY.len()).then_some(QUERY.len())
            }
            b'[' => self.csi(b),
            // OSC: to the string terminator, whichever form.
            b']' => {
                let end = b.windows(2).position(|w| w == b"\x1b\\").map(|i| i + 2);
                let bel = b.iter().position(|&c| c == 0x07).map(|i| i + 1);
                let used = match (end, bel) {
                    (Some(a), Some(c)) => a.min(c),
                    (Some(a), None) => a,
                    (None, Some(c)) => c,
                    (None, None) => return None,
                };
                let terminator = if b[used - 1] == 0x07 { 1 } else { 2 };
                let body = String::from_utf8_lossy(&b[2..used - terminator]).into_owned();
                self.osc(&body);
                Some(used)
            }
            b'M' => {
                // Reverse index: up, scrolling the region down at the top.
                if self.cy == self.top {
                    self.scroll_down(1);
                } else {
                    self.cy = self.cy.saturating_sub(1);
                }
                Some(2)
            }
            b'D' => {
                self.newline();
                Some(2)
            }
            b'E' => {
                self.cx = 0;
                self.newline();
                Some(2)
            }
            // Character set selection: two more bytes, no effect on the grid.
            b'(' | b')' => (b.len() >= 3).then_some(3),
            b'7' => {
                self.saved_cursor = (self.cx, self.cy);
                Some(2)
            }
            b'8' => {
                self.cx = self.saved_cursor.0.min(self.w - 1);
                self.cy = self.saved_cursor.1.min(self.h - 1);
                Some(2)
            }
            b'=' | b'>' => Some(2),
            other => panic!("unhandled escape ESC {}", other as char),
        }
    }

    /// The two OSC strings with a visible effect: a window title, and a
    /// hyperlink over the cells written until the next one ends it.
    fn osc(&mut self, body: &str) {
        let (code, rest) = body.split_once(';').unwrap_or((body, ""));
        match code {
            "0" | "2" => self.titles.push(rest.to_string()),
            "8" => {
                let target = rest.split_once(';').map_or("", |(_, uri)| uri);
                self.link = if target.is_empty() {
                    0
                } else if let Some(at) = self.links.iter().position(|link| link == target) {
                    at as u32
                } else {
                    self.links.push(target.to_string());
                    (self.links.len() - 1) as u32
                };
            }
            _ => {}
        }
    }

    fn csi(&mut self, b: &[u8]) -> Option<usize> {
        // CSI is: parameter bytes, then intermediates, then one final byte.
        let mut end = 2;
        while end < b.len() && !(0x40..=0x7e).contains(&b[end]) {
            end += 1;
        }
        if end >= b.len() {
            return None;
        }
        let body = &b[2..end];
        let final_byte = b[end];
        let used = end + 1;

        let private = body
            .first()
            .is_some_and(|c| matches!(c, b'?' | b'<' | b'>'));
        let digits: &[u8] = if private { &body[1..] } else { body };
        let text = String::from_utf8_lossy(digits);
        let args: Vec<usize> = text
            .split(';')
            .map(|p| p.trim().parse().unwrap_or(0))
            .collect();
        let arg = |n: usize, default: usize| -> usize {
            match args.get(n) {
                Some(0) | None => default,
                Some(v) => *v,
            }
        };

        match (private, final_byte) {
            // DEC private modes. Only the ones we ask for; anything else is a
            // sequence nobody meant to send.
            (true, b'h') | (true, b'l') => {
                let on = final_byte == b'h';
                for a in &args {
                    let mode = *a as u16;
                    match mode {
                        7 => self.auto_wrap = on,
                        25 => self.visible = on,
                        2026 => {
                            if on && self.sync_depth != 0 {
                                self.nested_sync_begins += 1;
                            }
                            self.sync_depth = i32::from(on);
                        }
                        1049 => {
                            if on && self.primary.is_none() {
                                // 1049 uses the primary DECSC savepoint, not a
                                // separate hidden cursor slot.
                                self.saved_cursor = (self.cx, self.cy);
                                self.primary = Some(self.save_screen());
                                self.grid = vec![Cell::default(); self.w * self.h];
                                self.cx = 0;
                                self.cy = 0;
                                self.top = 0;
                                self.bot = self.h;
                            } else if !on && let Some(primary) = self.primary.take() {
                                self.restore_screen(primary);
                            }
                        }
                        1000..=1006 | 1015 | 2004 => {}
                        other => panic!("unhandled DEC private mode {other}"),
                    }
                    if on {
                        self.modes.insert(mode);
                    } else {
                        self.modes.remove(&mode);
                    }
                }
                Some(used)
            }
            // The kitty keyboard protocol. `CSI ? u` asks what is enabled;
            // answering at all is what tells a program the protocol exists, so
            // silence here is how a plain terminal says no.
            (true, b'u') => {
                if final_byte == b'u' && body.first() == Some(&b'?') && self.kitty {
                    self.replies.extend_from_slice(b"\x1b[?0u");
                }
                Some(used)
            }
            // Primary device attributes. Always answered, and answered
            // *promptly*: the keyboard-enhancement probe sends `CSI ? u` and
            // this together, and concludes "not supported" when this one comes
            // back alone. A terminal that never replies makes the program wait
            // out its timeout instead, which is two seconds on every start.
            (false, b'c') => {
                self.replies.extend_from_slice(b"\x1b[?1;2c");
                Some(used)
            }
            (false, b'H') | (false, b'f') => {
                self.cy = arg(0, 1).saturating_sub(1).min(self.h - 1);
                self.cx = arg(1, 1).saturating_sub(1).min(self.w - 1);
                Some(used)
            }
            (false, b'A') => {
                self.cy = self.cy.saturating_sub(arg(0, 1));
                Some(used)
            }
            (false, b'B') => {
                self.cy = (self.cy + arg(0, 1)).min(self.h - 1);
                Some(used)
            }
            (false, b'C') => {
                self.cx = (self.cx + arg(0, 1)).min(self.w - 1);
                Some(used)
            }
            (false, b'D') => {
                self.cx = self.cx.saturating_sub(arg(0, 1));
                Some(used)
            }
            (false, b'G') => {
                self.cx = arg(0, 1).saturating_sub(1).min(self.w - 1);
                Some(used)
            }
            (false, b'J') => {
                let (x, y) = (self.cx, self.cy);
                match args.first().copied().unwrap_or(0) {
                    0 => {
                        self.clear_row_from(y, x);
                        for row in y + 1..self.h {
                            self.clear_row_from(row, 0);
                        }
                    }
                    1 => {
                        for row in 0..y {
                            self.clear_row_from(row, 0);
                        }
                        self.clear_span(y, 0, x + 1);
                    }
                    3 => {
                        self.scrollback.clear();
                        self.styled_scrollback.clear();
                        self.history_clears += 1;
                    }
                    _ => {
                        for row in 0..self.h {
                            self.clear_row_from(row, 0);
                        }
                    }
                }
                Some(used)
            }
            (false, b'K') => {
                let (x, y) = (self.cx, self.cy);
                match args.first().copied().unwrap_or(0) {
                    0 => self.clear_row_from(y, x),
                    1 => self.clear_span(y, 0, x + 1),
                    _ => self.clear_row_from(y, 0),
                }
                Some(used)
            }
            (false, b'M') => {
                if (self.top..self.bot).contains(&self.cy) {
                    let top = self.top;
                    self.top = self.cy;
                    self.scroll_up(arg(0, 1).min(self.bot - self.top));
                    self.top = top;
                    self.cx = 0;
                }
                Some(used)
            }
            (false, b'S') => {
                self.scroll_up(arg(0, 1));
                Some(used)
            }
            (false, b'T') => {
                self.scroll_down(arg(0, 1));
                Some(used)
            }
            (false, b'r') => {
                let top = arg(0, 1).saturating_sub(1);
                let bot = arg(1, self.h).min(self.h);
                // A one-row region is invalid, not a way to scroll one row.
                // Real terminals ignore it, retaining the previous margins.
                if top + 1 < bot {
                    self.top = top;
                    self.bot = bot;
                    // Absolute origin mode: DECSTBM homes to the screen origin.
                    self.cx = 0;
                    self.cy = 0;
                }
                Some(used)
            }
            (false, b'm') => {
                self.sgr(&args, digits.is_empty());
                Some(used)
            }
            (false, b'n') => {
                if args.first() == Some(&6) {
                    // The cursor position report. Answering this is the whole
                    // reason a real terminal is needed: an inline viewport is
                    // placed from the reply, and a harness that does not answer
                    // is a harness the frontend refuses to start under.
                    self.cursor_reports += 1;
                    let mut reply = String::new();
                    let _ = write!(reply, "\x1b[{};{}R", self.cy + 1, self.cx + 1);
                    self.replies.extend_from_slice(reply.as_bytes());
                }
                Some(used)
            }
            // Window-title save/restore has no effect on the cell grid.
            // Title tests assert the OSC and title-stack bytes on the PTY.
            (false, b't') if args == [22, 2] || args == [23, 2] => Some(used),
            (_, f) => panic!(
                "unhandled CSI {}{}{}",
                if private { "?" } else { "" },
                text,
                f as char
            ),
        }
    }

    fn sgr(&mut self, args: &[usize], empty: bool) {
        if empty {
            self.reset_style();
            return;
        }
        let mut i = 0;
        while i < args.len() {
            match args[i] {
                0 => self.reset_style(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                // One parameter turns both weights off; that is the spec.
                22 => {
                    self.dim = false;
                    self.bold = false;
                }
                23 => self.italic = false,
                30..=37 => self.fg = Some((args[i] - 30) as u8),
                39 => self.fg = None,
                90..=97 => self.fg = Some((args[i] - 90 + 8) as u8),
                38 => {
                    // Extended colour: `5;n` for an indexed one, `2;r;g;b` for
                    // truecolour, which collapses to its red channel because
                    // nothing here uses it. The value is the argument after the
                    // form, not the form itself — reading the form was a bug
                    // that reported every colour as 5.
                    let skip = skip_extended(args, i);
                    if skip > 0 {
                        self.fg = args.get(i + 2).map(|v| *v as u8);
                    }
                    i += skip;
                }
                40..=47 => self.bg = Some(Background::Indexed((args[i] - 40) as u8)),
                49 => self.bg = None,
                100..=107 => self.bg = Some(Background::Indexed((args[i] - 100 + 8) as u8)),
                48 => {
                    self.bg = Some(match args[i + 1] {
                        5 => Background::Indexed(args[i + 2] as u8),
                        2 => {
                            Background::Rgb(args[i + 2] as u8, args[i + 3] as u8, args[i + 4] as u8)
                        }
                        form => panic!("unhandled background colour form {form}"),
                    });
                    i += skip_extended(args, i);
                }
                // Underline colour still carries arguments even when not asserted on.
                58 => i += skip_extended(args, i),
                // Everything else a style reset can legitimately contain.
                // `59` — reset the underline colour — is in here because
                // ratatui emits it on every reset, and a permissive default
                // would have hidden that rather than reporting it.
                4..=9 | 21 | 24..=29 | 50..=57 | 59..=65 | 73..=75 => {}
                other => panic!("unhandled SGR parameter {other}"),
            }
            i += 1;
        }
    }

    fn reset_style(&mut self) {
        self.fg = None;
        self.bg = None;
        self.dim = false;
        self.bold = false;
        self.italic = false;
    }

    fn clear_row_from(&mut self, y: usize, x: usize) {
        self.clear_span(y, x, self.w);
    }

    fn clear_span(&mut self, y: usize, from: usize, to: usize) {
        for x in from..to.min(self.w) {
            self.grid[y * self.w + x] = Cell::default();
        }
    }
}

/// How many extra parameters an extended-colour introducer (38, 48, 58) eats.
fn skip_extended(args: &[usize], at: usize) -> usize {
    match args.get(at + 1) {
        Some(5) => 2,
        Some(2) => 4,
        _ => 0,
    }
}

/// Length of a UTF-8 sequence from its first byte.
fn utf8_len(b: u8) -> usize {
    match b {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf7 => 4,
        // A stray continuation byte: take it alone rather than looping.
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vt(s: &str) -> Vt {
        let mut vt = Vt::new(20, 5);
        vt.feed(s.as_bytes());
        vt
    }

    #[test]
    fn backgrounds_keep_rgb_indexed_and_default_distinct() {
        let vt = vt("\x1b[48;2;1;2;3ma界\x1b[49mb\x1b[48;5;42mc\x1b[0md\x1b[44me\x1b[104mf");
        assert_eq!(vt.bg_at(0, 0), Some(Background::Rgb(1, 2, 3)));
        assert_eq!(vt.bg_at(1, 0), Some(Background::Rgb(1, 2, 3)));
        assert_eq!(vt.bg_at(2, 0), Some(Background::Rgb(1, 2, 3)));
        assert_eq!(vt.bg_at(3, 0), None);
        assert_eq!(vt.bg_at(4, 0), Some(Background::Indexed(42)));
        assert_eq!(vt.bg_at(5, 0), None);
        assert_eq!(vt.bg_at(6, 0), Some(Background::Indexed(4)));
        assert_eq!(vt.bg_at(7, 0), Some(Background::Indexed(12)));
    }

    #[test]
    fn text_lands_where_the_cursor_was_put() {
        let vt = vt("\x1b[3;5Hhello");
        assert_eq!(vt.row(2), "    hello");
        assert_eq!((vt.cx, vt.cy), (9, 2));
    }

    #[test]
    fn autowrap_off_overwrites_the_last_column_instead_of_wrapping() {
        let mut vt = Vt::new(5, 3);
        vt.feed(b"\x1b[?7labcdefgh");
        assert_eq!(vt.rows(), ["abcdh", "", ""]);
        assert_eq!((vt.cx, vt.cy), (4, 0));

        vt.feed(b"\x1b[?7h\r\nabcdefgh");
        assert_eq!(vt.rows(), ["abcdh", "abcde", "fgh"]);
    }

    #[test]
    fn wide_text_occupies_two_cells_without_growing_the_visible_string() {
        let vt = vt("a界b");
        assert_eq!(vt.row(0), "a界b");
        assert_eq!((vt.cx, vt.cy), (4, 0));
    }

    #[test]
    fn growing_restores_wide_scrollback_at_its_physical_columns() {
        let mut vt = Vt::new(6, 2);
        vt.feed("界a\r\nb\r\nc".as_bytes());
        assert_eq!(vt.scrollback, ["界a"]);
        vt.resize(6, 3);
        assert_eq!(vt.rows(), ["界a", "b", "c"]);
        assert_eq!(vt.grid[2].ch, 'a');
    }

    #[test]
    fn a_newline_at_the_bottom_scrolls_and_keeps_what_left() {
        let mut vt = Vt::new(20, 3);
        vt.feed(b"one\r\ntwo\r\nthree\r\nfour");
        assert_eq!(vt.rows(), ["two", "three", "four"]);
        assert_eq!(vt.scrollback, ["one"]);
    }

    /// The sequence ratatui uses to insert above an inline viewport: hold the
    /// region above it, scroll only that, and leave the viewport alone.
    #[test]
    fn a_scrolling_region_moves_only_its_own_rows() {
        let mut vt = Vt::new(20, 5);
        vt.feed(b"\x1b[1;1Ha\x1b[2;1Hb\x1b[3;1Hc\x1b[4;1HKEEP\x1b[5;1HALSO");
        // Region is the top three rows; scrolling it must not touch rows 4-5.
        vt.feed(b"\x1b[1;3r\x1b[1S");
        vt.feed(b"\x1b[1;6r");
        assert_eq!(vt.rows(), ["b", "c", "", "KEEP", "ALSO"]);
        assert_eq!(vt.scrollback, ["a"]);
    }

    #[test]
    fn deleting_the_doomed_rows_balances_a_reverse_scroll() {
        for ring in [false, true] {
            let mut vt = Vt::new(20, 5);
            vt.scrollback_ring = ring;
            vt.scrollback.push("history".into());
            vt.feed(b"a\r\nb\r\nc\r\ndiscard\r\nKEEP");
            vt.feed(b"\x1b[1;4r\x1b[4;1H\x1b[1M\x1b[1T\x1b[r");
            assert_eq!(vt.rows(), ["", "a", "b", "c", "KEEP"]);
            assert_eq!(vt.scrollback, ["history"]);
        }
    }

    #[test]
    fn an_unbalanced_reverse_scroll_consumes_ring_history() {
        let mut vt = Vt::new(20, 5);
        vt.scrollback_ring = true;
        vt.scrollback.push("history".into());
        vt.feed(b"a\r\nb\r\nc\r\ndiscard\r\nKEEP");
        vt.feed(b"\x1b[1;4r\x1b[1T\x1b[r");
        assert_eq!(vt.rows(), ["", "a", "b", "c", "KEEP"]);
        assert!(vt.scrollback.is_empty());
    }

    #[test]
    fn shrinking_discards_spare_rows_before_scrolling_the_cursor_away() {
        let mut vt = Vt::new(30, 20);
        vt.feed(b"\x1b[6;1H\x1b7\x1b[7;1H> ");
        vt.resize(30, 10);
        assert_eq!(vt.row(6), ">");
        assert_eq!((vt.cx, vt.cy), (2, 6));
        assert_eq!(vt.saved_cursor, (0, 5));
        assert!(vt.scrollback.is_empty());
        vt.resize(30, 4);
        assert_eq!(vt.row(3), ">");
        assert_eq!((vt.cx, vt.cy), (2, 3));
        assert_eq!(vt.saved_cursor, (0, 2));
        assert_eq!(vt.scrollback.len(), 3);
    }

    #[test]
    fn the_saved_origin_moves_with_resize_not_with_the_editor_caret() {
        let mut vt = Vt::new(20, 5);
        vt.scrollback.extend(["older".into(), "recent".into()]);
        vt.feed(b"\x1b[2;1H\x1b7\x1b[4;16H");
        vt.resize(30, 7);
        assert_eq!((vt.cx, vt.cy), (15, 5));
        // Live-row reflow can move the caret without changing the origin.
        vt.cy += 1;
        vt.feed(b"\x1b8\x1b[6n");
        assert_eq!((vt.cx, vt.cy), (0, 3));
        assert_eq!(vt.replies, b"\x1b[4;1R");
    }

    #[test]
    fn foot_clamps_an_origin_above_the_viewport_to_the_last_row() {
        for foot in [false, true] {
            let mut vt = Vt::new(20, 10);
            vt.resize_clamp_to_bottom = foot;
            vt.feed(b"\x1b[2;1H\x1b7\x1b[8;1H> draft\x1b[9;1HWAITING\x1b[8;3H");
            vt.resize(20, 4);
            assert_eq!(vt.rows(), ["", "", "> draft", "WAITING"]);
            assert_eq!(vt.cy, 2, "the active caret still fits");
            assert_eq!(vt.saved_cursor.1, if foot { 3 } else { 0 });
            vt.feed(b"\x1b8\x1b[6n");
            assert_eq!(vt.replies, if foot { b"\x1b[4;1R" } else { b"\x1b[1;1R" });
        }
    }

    #[test]
    fn a_one_row_scrolling_region_is_ignored() {
        let mut vt = Vt::new(20, 5);
        vt.feed(b"a\r\nb\r\nc\r\nd\r\ne");
        vt.feed(b"\x1b[2;4r\x1b[3;3r\x1b[1S");
        assert_eq!(vt.rows(), ["a", "c", "d", "", "e"]);
    }

    #[test]
    fn a_cursor_report_is_answered_with_where_the_cursor_is() {
        let mut vt = Vt::new(20, 5);
        vt.feed(b"\x1b[4;7H\x1b[6n");
        assert_eq!(vt.replies, b"\x1b[4;7R");
        assert_eq!(vt.cursor_reports, 1);
    }

    #[test]
    fn synchronized_updates_are_boolean_not_nested() {
        let mut vt = Vt::new(20, 5);
        vt.capture_frames = true;
        vt.feed(b"\x1b[?2026hfirst\x1b[?2026h second");
        assert!(vt.frames.is_empty());
        vt.feed(b"\x1b[?2026l");
        assert_eq!(vt.sync_depth, 0);
        assert_eq!(vt.nested_sync_begins, 1);
        assert_eq!(vt.frames.len(), 1);
        assert_eq!(vt.frames[0][0], "first second");
        vt.feed(b"!");
        assert_eq!(vt.frames.len(), 2, "the inner end exposes later writes");
        vt.feed(b"\x1b[?2026l"); // reset is idempotent, just like a real terminal
        assert_eq!(vt.sync_depth, 0);
    }

    #[test]
    fn an_alternate_screen_restores_the_primary_grid_and_cursor() {
        let mut vt = vt("primary\x1b[3;4H");
        vt.feed(b"\x1b[?1049hsecondary");
        assert_eq!(vt.row(0), "secondary");
        vt.feed(b"\x1b[?1049l");
        assert_eq!(vt.row(0), "primary");
        assert_eq!((vt.cx, vt.cy), (3, 2));
    }

    #[test]
    fn resizing_an_alternate_screen_also_resizes_the_hidden_primary() {
        let mut vt = vt("primary\x1b[3;4H\x1b[?1049hsecondary");
        vt.resize(30, 8);
        vt.feed(b"\x1b[?1049l");
        assert_eq!(vt.size(), (30, 8));
        assert_eq!(vt.row(0), "primary");
    }

    /// A read from a pty splits wherever it likes, including three bytes into a
    /// four-byte escape sequence or two bytes into an emoji.
    #[test]
    fn a_sequence_split_across_reads_still_works() {
        for at in 1..12 {
            let all = "\x1b[2;3Hok🦀".as_bytes();
            let at = at.min(all.len());
            let mut vt = Vt::new(20, 5);
            vt.feed(&all[..at]);
            vt.feed(&all[at..]);
            assert_eq!(vt.row(1), "  ok🦀", "split at {at}");
        }
    }

    #[test]
    fn dim_and_colour_are_kept_per_cell() {
        let vt = vt("\x1b[2mdim\x1b[0m\x1b[36mcyan");
        assert!(vt.dim_at(0, 0));
        assert!(!vt.dim_at(3, 0));
        assert_eq!(vt.fg_at(3, 0), Some(6));
    }

    #[test]
    fn clearing_from_the_cursor_takes_the_rest_of_the_screen() {
        let mut vt = Vt::new(20, 3);
        vt.feed(b"aaa\r\nbbb\r\nccc");
        vt.feed(b"\x1b[2;2H\x1b[J");
        assert_eq!(vt.rows(), ["aaa", "b", ""]);
    }

    /// Nothing in this suite should be silently ignoring output.
    #[test]
    #[should_panic(expected = "unhandled CSI")]
    fn an_unmodelled_sequence_is_a_failure_not_a_shrug() {
        vt("\x1b[5X");
    }
}
