//! Markdown to styled rows.
//!
//! One pass over pulldown-cmark's event stream. Two properties matter more than
//! anything cosmetic in here, because sealing depends on them:
//!
//! 1. **Every top-level block is preceded by a blank row.** Not "separated by":
//!    preceded, including the first. That is what makes `render(a) ++
//!    render(b) == render(a ++ b)` hold, and that identity is the whole basis
//!    for moving finished rows into an append-only transcript.
//! 2. **Wrapping is greedy and left to right**, so appending text can only
//!    change the last row of a block.

use crate::style::{Color, Row, Span, Style};
use crate::wrap::{hard_wrap, hard_wrap_spans, wrap};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// The theme. One place, so a frontend never invents its own.
const H12: Style = Style::new().bold().fg(Color::Magenta);
const H3: Style = Style::new().bold();
const CODE: Style = Style::new().fg(Color::Green);
const LINK: Style = Style::new().underline().fg(Color::Blue);
const URL: Style = Style::new().dim();
const BAR: Style = Style::new().dim();
const MARKER: Style = Style::new().dim();
const RULE: Style = Style::new().dim();
const RAW: Style = Style::new().dim();
const HEAD: Style = Style::new().bold();

const BULLETS: [&str; 3] = ["•", "◦", "▪"];
/// Bound container prefix depth so adversarial nesting cannot blow the stack
/// or spend O(depth * rows) cloning/clipping prefixes.
const MAX_CONTAINER_DEPTH: usize = 64;

/// What this crate asks of the parser. Commonmark plus the three GFM
/// extensions models actually emit; nothing that rewrites text (no smart
/// punctuation — a renderer that changes the words is lying about the answer).
pub fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Render a whole Markdown document at `width` columns.
pub fn render(src: &str, width: usize) -> Vec<Row> {
    render_with(src, width, None)
}

/// Syntax groups for the code in a fenced block.
///
/// The seam is names, not colours: a frontend highlights however it likes and
/// maps the groups onto its own scheme. Nothing here may depend on anything but
/// `lang` and `lines`, because rendering the same text twice has to give the
/// same rows — `Doc` verifies that before sealing, so a highlighter that
/// recolours earlier lines as later ones arrive only delays sealing.
pub trait Highlighter: Send + Sync {
    /// Per line of `lines`, the byte ranges within that line and their group.
    /// Unlisted bytes are uncoloured. `None` for a language it does not know;
    /// the block then keeps the plain code colour.
    fn highlight(&self, lang: &str, lines: &[&str]) -> Option<Groups>;
}

/// Per line, byte ranges within it and the syntax group that colours them.
pub type Groups = Vec<Vec<(Range<usize>, &'static str)>>;

/// [`render`], with fenced code coloured by `highlighter`.
pub fn render_with(src: &str, width: usize, highlighter: Option<&dyn Highlighter>) -> Vec<Row> {
    render_with_tables(src, width, highlighter, &TableLayouts::new())
}

/// How a rendered row continues its source, for a frontend that copies
/// selected rows as text: a wrapped paragraph is one line again, a code line
/// is itself, without the indent the layout gave it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowSource {
    /// How this row joins the one before it.
    pub join: Join,
    /// Columns of container prefix (indent, list marker, quote bar, code
    /// indent) this row starts with.
    pub prefix: usize,
    /// A row of a fenced or indented code block.
    pub code: bool,
}

/// How a row joins the row before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Join {
    /// A new source line.
    #[default]
    Line,
    /// The same paragraph, wrapped at a space.
    Space,
    /// The same line, broken where it did not fit (code).
    Glued,
}

/// [`render_with`], with each row's [`RowSource`].
pub fn render_with_sources(
    src: &str,
    width: usize,
    highlighter: Option<&dyn Highlighter>,
) -> Vec<(Row, RowSource)> {
    let tables = TableLayouts::new();
    let mut r = renderer(src, width, highlighter, Some(&tables), 0);
    r.render_document();
    debug_assert_eq!(r.rows.len(), r.sources.len());
    r.rows.into_iter().zip(r.sources).collect()
}

/// Column allocations keyed by the table's byte offset in its layout source.
pub(crate) type TableLayouts = BTreeMap<usize, Vec<usize>>;

/// Lay out tables from the header and their first newline-complete body row.
/// A nonzero `sample_to` includes all complete body rows ending at or before
/// that source offset, as used when rebuilding the display at a new width.
pub(crate) fn collect_table_layouts(
    src: &str,
    width: usize,
    _highlighter: Option<&dyn Highlighter>,
    sample_to: usize,
) -> TableLayouts {
    let mut r = renderer(src, width, None, None, sample_to);
    r.render_document();
    r.layouts
}

/// Render a source prefix using table allocations collected from its full
/// layout source. Tables absent from `tables` use the deterministic first row.
pub(crate) fn render_with_tables(
    src: &str,
    width: usize,
    highlighter: Option<&dyn Highlighter>,
    tables: &TableLayouts,
) -> Vec<Row> {
    let mut r = renderer(src, width, highlighter, Some(tables), 0);
    r.render_document();
    r.rows
}

fn compute_loose_lists(events: &[Event<'_>]) -> Vec<bool> {
    let mut loose = vec![false; events.len()];
    let mut stack: Vec<Option<usize>> = Vec::new();
    for (idx, ev) in events.iter().enumerate() {
        match ev {
            Event::Start(Tag::List(_)) => stack.push(Some(idx)),
            Event::Start(Tag::Item) => {
                if let Some(Some(list_idx)) = stack.last().copied()
                    && matches!(events.get(idx + 1), Some(Event::Start(Tag::Paragraph)))
                {
                    loose[list_idx] = true;
                }
                stack.push(None);
            }
            Event::Start(_) => stack.push(None),
            Event::End(_) => {
                stack.pop();
            }
            _ => {}
        }
    }
    loose
}

fn renderer<'s>(
    src: &'s str,
    width: usize,
    highlighter: Option<&'s dyn Highlighter>,
    tables: Option<&'s TableLayouts>,
    sample_to: usize,
) -> R<'s> {
    let (events, ranges): (Vec<Event<'s>>, Vec<Range<usize>>) =
        Parser::new_ext(src, options()).into_offset_iter().unzip();
    let loose_lists = compute_loose_lists(&events);
    R {
        src,
        ranges,
        ev: events,
        loose_lists,
        i: 0,
        width: width.max(1),
        rows: Vec::new(),
        sources: Vec::new(),
        pending: RowSource::default(),
        prefix: Vec::new(),
        list_depth: 0,
        highlighter,
        tables,
        sample_to,
        layouts: TableLayouts::new(),
    }
}

/// One level of container prefix — a quote bar, a list marker and its indent.
///
/// `first` is what the level contributes to the first row emitted under it,
/// `rest` to every row after. Both are the same width, so content width does
/// not depend on which one a row gets.
struct Level {
    first: Vec<Span>,
    rest: Vec<Span>,
    used: bool,
}

struct R<'s> {
    src: &'s str,
    ranges: Vec<Range<usize>>,
    tables: Option<&'s TableLayouts>,
    sample_to: usize,
    layouts: TableLayouts,
    ev: Vec<Event<'s>>,
    loose_lists: Vec<bool>,
    i: usize,
    width: usize,
    rows: Vec<Row>,
    /// Beside `rows`, one each.
    sources: Vec<RowSource>,
    /// What the next row emitted is of its source.
    pending: RowSource,
    prefix: Vec<Level>,
    list_depth: usize,
    highlighter: Option<&'s dyn Highlighter>,
}

enum Frame {
    BlockSeq {
        spacing: bool,
        top: bool,
        n: usize,
        close: Option<ContainerClose>,
    },
    List {
        start: Option<u64>,
        loose: bool,
        bullet: &'static str,
        n: u64,
        idx: usize,
    },
}

enum ContainerClose {
    BlockQuote {
        pushed_prefix: bool,
    },
    ListItem {
        pushed_prefix: bool,
        incremented_depth: bool,
    },
}

impl<'s> R<'s> {
    fn peek(&self) -> Option<&Event<'s>> {
        self.ev.get(self.i)
    }

    fn prefix_width(&self) -> usize {
        self.prefix
            .iter()
            .map(|l| {
                let w: usize = l.rest.iter().map(|s| s.text.width()).sum();
                w
            })
            .sum()
    }

    fn content_width(&self) -> usize {
        self.width.saturating_sub(self.prefix_width()).max(1)
    }

    fn row_prefix(&mut self) -> Vec<Span> {
        let mut out = Vec::new();
        for level in self.prefix.iter_mut() {
            out.extend(if level.used {
                level.rest.clone()
            } else {
                level.first.clone()
            });
            level.used = true;
        }
        out
    }

    /// Push one row, prefixed and with trailing blanks removed.
    ///
    /// The trim is not cosmetic: two renders of the same text must be equal
    /// byte for byte, and a prefix followed by nothing would otherwise carry
    /// invisible padding that a re-render at another nesting depth would not.
    ///
    /// Clipping is the last word on width. Nesting deep enough, or a terminal
    /// narrow enough, makes the prefix alone wider than the row; a row wider
    /// than the viewport is a corrupt screen rather than an untidy one.
    fn emit(&mut self, spans: Vec<Span>) {
        if self.tables.is_none() {
            return;
        }
        let mut prefix = self.row_prefix();
        // Nested deeply enough, or in a terminal narrow enough, the prefix
        // alone fills the row and the content is what gets clipped away. The
        // indent is the less interesting half: give the content two columns by
        // eating the prefix from the left.
        let content = !spans.is_empty();
        let prefix_width: usize = prefix.iter().map(|s| s.text.width()).sum();
        let allowed = self.width.saturating_sub(2);
        if content && prefix_width > allowed {
            prefix = cut_front(prefix, prefix_width - allowed);
        }
        let prefix_columns = prefix.iter().map(|s| s.text.width()).sum();
        let mut row = prefix;
        row.extend(spans);
        while let Some(last) = row.last_mut() {
            while last.text.ends_with(' ') {
                last.text.pop();
            }
            if last.text.is_empty() {
                row.pop();
            } else {
                break;
            }
        }
        self.rows.push(Row {
            spans: clip(row, self.width),
        });
        self.sources.push(RowSource {
            prefix: prefix_columns,
            ..self.pending
        });
        self.pending.join = Join::Line;
    }

    fn blank(&mut self) {
        self.emit(Vec::new());
    }

    fn emit_wrapped(&mut self, spans: Vec<Span>, base: Style) {
        if self.tables.is_none() {
            return;
        }
        let spans: Vec<Span> = spans
            .into_iter()
            .map(|s| Span {
                style: s.style.over(base),
                ..s
            })
            .collect();
        let width = self.content_width();
        for (n, row) in wrap(&spans, width).into_iter().enumerate() {
            if n > 0 {
                self.pending.join = Join::Space;
            }
            self.emit(row);
        }
    }

    /// Walk top-level and nested blocks using an explicit heap stack so
    /// deeply nested quotes or lists cannot overflow the call stack.
    ///
    /// `top` gives every block a blank row before it, `spacing` only the ones
    /// after the first — a tight list item's nested list must sit directly
    /// under its parent, a loose one's must not.
    fn render_document(&mut self) {
        let mut stack = vec![Frame::BlockSeq {
            spacing: true,
            top: true,
            n: 0,
            close: None,
        }];
        while let Some(frame) = stack.last_mut() {
            match frame {
                Frame::BlockSeq {
                    spacing,
                    top,
                    n,
                    close: _,
                } => {
                    if !matches!(self.peek(), Some(ev) if !matches!(ev, Event::End(_))) {
                        let Some(Frame::BlockSeq { close, .. }) = stack.pop() else {
                            unreachable!();
                        };
                        if let Some(close) = close {
                            self.end();
                            match close {
                                ContainerClose::BlockQuote { pushed_prefix } => {
                                    if pushed_prefix {
                                        self.prefix.pop();
                                    }
                                }
                                ContainerClose::ListItem {
                                    pushed_prefix,
                                    incremented_depth,
                                } => {
                                    if incremented_depth {
                                        self.list_depth -= 1;
                                    }
                                    if pushed_prefix {
                                        self.prefix.pop();
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    if *top || (*spacing && *n > 0) {
                        self.blank();
                    }
                    *n += 1;
                    match self.peek().cloned() {
                        Some(Event::Start(tag)) if is_block(&tag) => {
                            let tag_idx = self.i;
                            self.i += 1;
                            if self.tables.is_none()
                                && matches!(
                                    tag,
                                    Tag::Paragraph
                                        | Tag::Heading { .. }
                                        | Tag::CodeBlock(_)
                                        | Tag::HtmlBlock
                                )
                            {
                                self.skip_tag();
                            } else {
                                match tag {
                                    Tag::BlockQuote(_) => {
                                        let pushed_prefix = self.prefix.len() < MAX_CONTAINER_DEPTH;
                                        if pushed_prefix {
                                            self.prefix.push(Level {
                                                first: vec![Span::new("│ ", BAR)],
                                                rest: vec![Span::new("│ ", BAR)],
                                                used: false,
                                            });
                                        }
                                        stack.push(Frame::BlockSeq {
                                            spacing: true,
                                            top: false,
                                            n: 0,
                                            close: Some(ContainerClose::BlockQuote {
                                                pushed_prefix,
                                            }),
                                        });
                                    }
                                    Tag::List(start) => {
                                        let loose = self.loose_lists[tag_idx];
                                        let bullet =
                                            BULLETS[self.list_depth.min(BULLETS.len() - 1)];
                                        stack.push(Frame::List {
                                            start,
                                            loose,
                                            bullet,
                                            n: start.unwrap_or(0),
                                            idx: 0,
                                        });
                                    }
                                    other => self.leaf_tag(other),
                                }
                            }
                        }
                        Some(Event::Rule) => {
                            self.i += 1;
                            if self.tables.is_some() {
                                let w = self.content_width();
                                self.emit(vec![Span::new("─".repeat(w), RULE)]);
                            }
                        }
                        // A tight list item's content arrives as bare inline events. It is
                        // a paragraph in everything but the parser's bookkeeping.
                        Some(_) => {
                            if self.tables.is_none() {
                                self.skip_inline();
                            } else {
                                let segs = self.inline();
                                for seg in segs {
                                    self.emit_wrapped(seg, Style::new());
                                }
                            }
                        }
                        None => {}
                    }
                }
                Frame::List {
                    start,
                    loose,
                    bullet,
                    n,
                    idx,
                } => {
                    if matches!(self.peek(), Some(Event::Start(Tag::Item))) {
                        self.i += 1;
                        if *idx > 0 && *loose {
                            self.blank();
                        }
                        let pushed_prefix = self.prefix.len() < MAX_CONTAINER_DEPTH;
                        let incremented_depth = pushed_prefix;
                        if pushed_prefix {
                            let marker = match start {
                                Some(_) => format!("{n}. "),
                                None => format!("{bullet} "),
                            };
                            let marker_width = marker.width();
                            self.prefix.push(Level {
                                first: vec![Span::new(marker, MARKER)],
                                rest: vec![Span::plain(" ".repeat(marker_width))],
                                used: false,
                            });
                            self.list_depth += 1;
                        }
                        let loose = *loose;
                        *n += 1;
                        *idx += 1;
                        stack.push(Frame::BlockSeq {
                            spacing: loose,
                            top: false,
                            n: 0,
                            close: Some(ContainerClose::ListItem {
                                pushed_prefix,
                                incremented_depth,
                            }),
                        });
                    } else {
                        self.end();
                        stack.pop();
                    }
                }
            }
        }
    }

    fn leaf_tag(&mut self, tag: Tag<'s>) {
        match tag {
            Tag::Paragraph => {
                let segs = self.inline();
                self.end();
                for seg in segs {
                    self.emit_wrapped(seg, Style::new());
                }
            }
            Tag::Heading { level, .. } => {
                let segs = self.inline();
                self.end();
                let base = if level <= HeadingLevel::H2 { H12 } else { H3 };
                for seg in segs {
                    self.emit_wrapped(seg, base);
                }
            }
            Tag::CodeBlock(kind) => {
                let mut code = String::new();
                while let Some(Event::Text(t)) = self.peek() {
                    code.push_str(t);
                    self.i += 1;
                }
                self.end();
                // The info string's first word names the language: `rust`,
                // `rust,ignore`, `go title="x"`. Indented code has none.
                let lang = match &kind {
                    CodeBlockKind::Fenced(info) => info
                        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
                        .next()
                        .unwrap_or(""),
                    CodeBlockKind::Indented => "",
                };
                self.code(&code, lang);
            }
            Tag::Table(aligns) => self.table(&aligns),
            Tag::HtmlBlock => {
                let mut raw = String::new();
                while let Some(Event::Html(t)) = self.peek() {
                    raw.push_str(t);
                    self.i += 1;
                }
                self.end();
                let width = self.content_width();
                for line in lines(&raw) {
                    for row in hard_wrap(&sanitize(line), RAW, width) {
                        self.emit(row);
                    }
                }
            }
            // Metadata is not content; a footnote definition has no reference
            // to answer to with FOOTNOTES off. Skip the body, keep the stream
            // in step.
            _ => self.skip_tag(),
        }
    }

    fn code(&mut self, code: &str, lang: &str) {
        // An open fence with nothing after it yet has no rows at all. Emitting
        // a blank one would break the row-prefix relation the moment its first
        // line of code arrived.
        if code.is_empty() {
            return;
        }
        self.prefix.push(Level {
            first: vec![Span::plain("  ")],
            rest: vec![Span::plain("  ")],
            used: false,
        });
        let width = self.content_width();
        let lines = lines(code);
        let groups = match self.highlighter {
            Some(highlighter) if !lang.is_empty() => highlighter.highlight(lang, &lines),
            _ => None,
        }
        .filter(|groups| groups.len() == lines.len());
        for (at, line) in lines.iter().enumerate() {
            let rows = match &groups {
                Some(groups) => hard_wrap_spans(highlighted(line, &groups[at]), width),
                None => hard_wrap(&sanitize(line), CODE, width),
            };
            self.pending.code = true;
            for (n, row) in rows.into_iter().enumerate() {
                if n > 0 {
                    self.pending.join = Join::Glued;
                }
                self.emit(row);
            }
            self.pending.code = false;
        }
        self.prefix.pop();
    }

    fn table(&mut self, aligns: &[Alignment]) {
        let start = self.ranges[self.i - 1].start;
        let mut grid: Vec<Vec<Vec<Span>>> = Vec::new();
        let mut complete = Vec::new();
        let mut first_complete = false;
        while let Some(ev) = self.peek().cloned() {
            match ev {
                Event::Start(Tag::TableHead | Tag::TableRow) => {
                    let range = &self.ranges[self.i];
                    let end = self.src[range.clone()].ends_with('\n').then_some(range.end);
                    complete.push(end);
                    let needed = grid.is_empty()
                        || end.is_some_and(|end| {
                            !first_complete || (self.sample_to != 0 && end <= self.sample_to)
                        });
                    first_complete |= !grid.is_empty() && end.is_some();
                    self.i += 1;
                    if self.tables.is_none() && !needed {
                        self.skip_tag();
                        grid.push(Vec::new());
                        continue;
                    }
                    let mut cells = Vec::new();
                    while matches!(self.peek(), Some(Event::Start(Tag::TableCell))) {
                        self.i += 1;
                        let segs = self.inline();
                        self.end();
                        cells.push(segs.into_iter().flatten().collect());
                    }
                    self.end();
                    grid.push(cells);
                }
                Event::End(_) => break,
                // Nothing else is legal inside a table; step over it rather
                // than spin.
                _ => self.i += 1,
            }
        }
        self.end();
        if grid.is_empty() {
            return;
        }

        let cols = grid.iter().map(|r| r.len()).max().unwrap_or(0);
        let mut widths = vec![0usize; cols];
        let first = complete
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(r, end)| end.map(|_| r));
        let sampled = complete
            .iter()
            .skip(1)
            .any(|end| end.is_some_and(|end| self.sample_to != 0 && end <= self.sample_to));
        for (r, row) in grid.iter().enumerate() {
            let include = r == 0
                || if sampled {
                    complete[r].is_some_and(|end| end <= self.sample_to)
                } else {
                    Some(r) == first
                };
            if include {
                for (c, cell) in row.iter().enumerate() {
                    let w: usize = cell.iter().map(|s| s.text.width()).sum();
                    widths[c] = widths[c].max(w);
                }
            }
        }
        // Shrink the widest column until the table fits. Every column keeps at
        // least one column of content, so this terminates.
        let budget = self.content_width();
        let gaps = 3 * cols.saturating_sub(1);
        while widths.iter().sum::<usize>() + gaps > budget {
            let Some(worst) = widths
                .iter()
                .enumerate()
                .filter(|(_, w)| **w > 1)
                .max_by_key(|(_, w)| **w)
                .map(|(i, _)| i)
            else {
                break;
            };
            widths[worst] -= 1;
        }

        let spare = budget.saturating_sub(widths.iter().sum::<usize>() + gaps);
        let columns = cols.max(1);
        for (c, width) in widths.iter_mut().enumerate() {
            *width += spare / columns + usize::from(c < spare % columns);
        }

        if let Some(layout) = self.tables.and_then(|tables| tables.get(&start)) {
            widths.clone_from(layout);
        }
        self.layouts.insert(start, widths.clone());
        if self.tables.is_none() {
            return;
        }

        for (r, row) in grid.iter().enumerate() {
            let base = if r == 0 { HEAD } else { Style::new() };
            let mut spans = Vec::new();
            for (c, width) in widths.iter().enumerate() {
                if c > 0 {
                    spans.push(Span::new(" │ ", BAR));
                }
                let empty = Vec::new();
                let cell = row.get(c).unwrap_or(&empty);
                spans.extend(fit(cell, *width, align_of(aligns, c), base));
            }
            self.emit(spans);
            if r == 0 {
                let bar: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
                self.emit(vec![Span::new(bar.join("─┼─"), BAR)]);
            }
        }
    }

    /// Inline content up to the end of the enclosing block, split into segments
    /// at hard breaks.
    fn inline(&mut self) -> Vec<Vec<Span>> {
        let mut segs: Vec<Vec<Span>> = vec![Vec::new()];
        let mut styles: Vec<Style> = Vec::new();
        let mut links: Vec<(String, usize, usize)> = Vec::new();
        loop {
            let cur = styles.last().copied().unwrap_or_default();
            let Some(ev) = self.peek().cloned() else {
                break;
            };
            match ev {
                Event::Text(t) => push(&mut segs, &t, cur),
                Event::Code(t) => push(&mut segs, &t, CODE.over(cur)),
                Event::SoftBreak => push(&mut segs, " ", cur),
                Event::HardBreak => segs.push(Vec::new()),
                Event::InlineHtml(t) | Event::Html(t) => push(&mut segs, &t, RAW.over(cur)),
                Event::TaskListMarker(done) => {
                    push(&mut segs, if done { "☑ " } else { "☐ " }, MARKER.over(cur))
                }
                Event::FootnoteReference(id) => push(&mut segs, &format!("[^{id}]"), URL.over(cur)),
                Event::InlineMath(t) | Event::DisplayMath(t) => push(&mut segs, &t, CODE.over(cur)),
                Event::Start(tag) if !is_block(&tag) => {
                    let style = match &tag {
                        Tag::Emphasis => Style::new().italic(),
                        Tag::Strong => Style::new().bold(),
                        Tag::Strikethrough => Style::new().strike(),
                        Tag::Link { .. } => LINK,
                        Tag::Image { .. } => URL,
                        _ => Style::new(),
                    };
                    if let Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } = &tag {
                        links.push((
                            dest_url.to_string(),
                            segs.len() - 1,
                            segs.last().map(|s| s.len()).unwrap_or(0),
                        ));
                    }
                    if matches!(tag, Tag::Link { .. }) {
                        // Keep the start distinct even when adjacent text has the same style.
                        segs.last_mut()
                            .expect("one segment always exists")
                            .push(Span::new("", style.over(cur)));
                    }
                    styles.push(style.over(cur));
                }
                Event::End(end) if !is_block_end(&end) => {
                    styles.pop();
                    if matches!(end, TagEnd::Link | TagEnd::Image)
                        && let Some((dest, seg, at)) = links.pop()
                    {
                        if end == TagEnd::Link {
                            if !dest.is_empty() {
                                let dest: std::sync::Arc<str> = dest.into();
                                for (i, segment) in segs.iter_mut().enumerate().skip(seg) {
                                    let start = if i == seg { at.min(segment.len()) } else { 0 };
                                    for span in &mut segment[start..] {
                                        span.link = Some(dest.clone());
                                    }
                                }
                            }
                        } else {
                            let shown: String = segs
                                .get(seg)
                                .map(|s| {
                                    s[at.min(s.len())..]
                                        .iter()
                                        .map(|s| s.text.as_str())
                                        .collect()
                                })
                                .unwrap_or_default();
                            if !dest.is_empty() && dest != shown {
                                let style = styles.last().copied().unwrap_or_default();
                                push(&mut segs, &format!(" ({dest})"), URL.over(style));
                            }
                        }
                    }
                }
                _ => break,
            }
            self.i += 1;
        }
        segs
    }

    fn skip_inline(&mut self) {
        while let Some(event) = self.peek() {
            match event {
                Event::Start(tag) if is_block(tag) => break,
                Event::End(tag) if is_block_end(tag) => break,
                _ => self.i += 1,
            }
        }
    }

    fn skip_tag(&mut self) {
        let mut depth = 1;
        while let Some(event) = self.peek() {
            match event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth -= 1,
                _ => {}
            }
            self.i += 1;
            if depth == 0 {
                break;
            }
        }
    }

    /// Consume one `End`, which the caller has just finished the body of.
    fn end(&mut self) {
        if matches!(self.peek(), Some(Event::End(_))) {
            self.i += 1;
        }
    }
}

fn push(segs: &mut [Vec<Span>], text: &str, style: Style) {
    let text = sanitize(text);
    let seg = segs.last_mut().expect("one segment always exists");
    match seg.last_mut() {
        Some(last) if last.style == style && last.link.is_none() => last.text.push_str(&text),
        _ => seg.push(Span::new(text, style)),
    }
}

/// Make text safe to print, and honest about its width.
///
/// A model's prose is not trusted input. A tab is worth between one and eight
/// columns depending on where the row starts, so a row containing one is not
/// the width this crate measured it as; and an escape sequence in a message
/// would set colours, move the cursor or clear the screen for real. Tabs become
/// spaces at CommonMark's tab stop, a stray `\r` (the tail of a CRLF inside a
/// code block) is dropped, and every other C0 control becomes its Unicode
/// picture — one column, visible, inert.
fn sanitize(text: &str) -> Cow<'_, str> {
    if !text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\n' | '\r' => {}
            c if (c as u32) < 0x20 => {
                out.push(char::from_u32(0x2400 + c as u32).unwrap_or('\u{fffd}'))
            }
            '\u{7f}' => out.push('\u{2421}'),
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Drop `cols` columns from the front of `spans`.
fn cut_front(spans: Vec<Span>, cols: usize) -> Vec<Span> {
    let mut left = cols;
    let mut out = Vec::new();
    for span in spans {
        if left == 0 {
            out.push(span);
            continue;
        }
        let mut kept = String::new();
        for ch in span.text.chars() {
            let w = ch.to_string().width();
            if left >= w && left > 0 {
                left -= w;
                continue;
            }
            kept.push(ch);
        }
        if !kept.is_empty() {
            out.push(Span { text: kept, ..span });
        }
    }
    out
}

/// Cut spans off at `width` columns, whatever they contain.
fn clip(spans: Vec<Span>, width: usize) -> Vec<Span> {
    if spans.iter().map(|s| s.text.width()).sum::<usize>() <= width {
        return spans;
    }
    let mut out = Vec::new();
    let mut used = 0;
    for span in spans {
        let mut kept = String::new();
        for ch in span.text.chars() {
            let w = ch.to_string().width();
            if used + w > width {
                break;
            }
            kept.push(ch);
            used += w;
        }
        if !kept.is_empty() {
            out.push(Span { text: kept, ..span });
        }
        if used >= width {
            break;
        }
    }
    out
}

fn align_of(aligns: &[Alignment], c: usize) -> Alignment {
    aligns.get(c).copied().unwrap_or(Alignment::None)
}

/// One table cell, padded or truncated to exactly `width` columns.
fn fit(cell: &[Span], width: usize, align: Alignment, base: Style) -> Vec<Span> {
    let text: String = cell.iter().map(|s| s.text.as_str()).collect();
    let styled: Vec<Span> = cell
        .iter()
        .map(|s| Span {
            style: s.style.over(base),
            ..s.clone()
        })
        .collect();
    let have = text.width();
    if have > width {
        // Truncate with an ellipsis, which costs a column of its own.
        let keep = width.saturating_sub(1);
        let mut out = Vec::new();
        let mut used = 0;
        for span in styled {
            let mut kept = String::new();
            for ch in span.text.chars() {
                let w = ch.to_string().width();
                if used + w > keep {
                    break;
                }
                kept.push(ch);
                used += w;
            }
            if !kept.is_empty() {
                out.push(Span { text: kept, ..span });
            }
            if used >= keep {
                break;
            }
        }
        out.push(Span::new("…", base));
        return out;
    }
    let pad = width - have;
    let (before, after) = match align {
        Alignment::Right => (pad, 0),
        Alignment::Center => (pad / 2, pad - pad / 2),
        _ => (0, pad),
    };
    let mut out = Vec::new();
    if before > 0 {
        out.push(Span::new(" ".repeat(before), base));
    }
    out.extend(styled);
    if after > 0 {
        out.push(Span::new(" ".repeat(after), base));
    }
    out
}

/// One line of code as spans: each group's bytes in its syntax colour, the
/// rest uncoloured. A highlighted block has no single code colour to fall back
/// to — that is the colour scheme's job now, as it is in an editor.
fn highlighted(line: &str, groups: &[(Range<usize>, &'static str)]) -> Vec<Span> {
    let mut out = Vec::new();
    let mut at = 0;
    let piece = |out: &mut Vec<Span>, text: &str, style: Style| {
        if !text.is_empty() {
            out.push(Span::new(sanitize(text).into_owned(), style));
        }
    };
    for (range, group) in groups {
        // Ranges come from outside; take only ones that make sense.
        let (Some(_), Some(text)) = (line.get(at..range.start), line.get(range.clone())) else {
            continue;
        };
        piece(&mut out, &line[at..range.start], Style::new());
        piece(&mut out, text, Style::new().fg(Color::Syntax(group)));
        at = range.end;
    }
    piece(&mut out, &line[at..], Style::new());
    out
}

fn is_block(tag: &Tag<'_>) -> bool {
    matches!(
        tag,
        Tag::Paragraph
            | Tag::Heading { .. }
            | Tag::BlockQuote(_)
            | Tag::CodeBlock(_)
            | Tag::HtmlBlock
            | Tag::List(_)
            | Tag::Item
            | Tag::FootnoteDefinition(_)
            | Tag::Table(_)
            | Tag::TableHead
            | Tag::TableRow
            | Tag::TableCell
            | Tag::MetadataBlock(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
    )
}

fn is_block_end(end: &TagEnd) -> bool {
    matches!(
        end,
        TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::CodeBlock
            | TagEnd::HtmlBlock
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::FootnoteDefinition
            | TagEnd::Table
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell
            | TagEnd::MetadataBlock(_)
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
    )
}

/// Lines of a block's text, without their endings and without a trailing empty
/// one.
///
/// `\r\n`, `\n` and `\r` are all line endings in CommonMark, and a provider
/// sending CRLF is not a hypothetical: splitting on `\n` alone left the `\r`
/// in the row, where it would send the cursor back to column one.
pub(crate) fn lines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < text.len() {
        match text[at..].find(['\n', '\r']) {
            Some(i) => {
                out.push(&text[at..at + i]);
                let end = at + i + 1;
                at = if text[at + i..].starts_with('\r') && text[end..].starts_with('\n') {
                    end + 1
                } else {
                    end
                };
            }
            None => {
                out.push(&text[at..]);
                break;
            }
        }
    }
    out
}

/// Complete lines only: a trailing fragment with no ending is not a line yet.
pub(crate) fn complete_lines(text: &str) -> Vec<&str> {
    let mut out = lines(text);
    if !text.ends_with(['\n', '\r']) {
        out.pop();
    }
    out
}

/// True when `src` is a fenced code block whose fence never closes.
pub(crate) fn is_open_fence(src: &str) -> bool {
    let all = complete_lines(src);
    let Some((marker, len)) = all.first().and_then(|l| fence_open(l)) else {
        return false;
    };
    !all[1..].iter().any(|l| fence_closes(l, marker, len))
}

/// A fence opener: up to three spaces, then three or more backticks or tildes.
/// The info string of a backtick fence may not contain a backtick.
pub(crate) fn fence_open(line: &str) -> Option<(char, usize)> {
    let body = line.strip_prefix("   ").or_else(|| line.strip_prefix("  "));
    let body = body.or_else(|| line.strip_prefix(' ')).unwrap_or(line);
    let marker = body.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = body.chars().take_while(|c| *c == marker).count();
    if len < 3 {
        return None;
    }
    let info = &body[len..];
    if marker == '`' && info.contains('`') {
        return None;
    }
    Some((marker, len))
}

fn fence_closes(line: &str, marker: char, len: usize) -> bool {
    let body = line.trim_start_matches(' ');
    if line.len() - body.len() > 3 {
        return false;
    }
    let run = body.chars().take_while(|c| *c == marker).count();
    run >= len && body[run..].trim().is_empty()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::style::{plain, sketch};

    fn r(src: &str) -> String {
        sketch(&render(src, 40))
    }

    fn t(src: &str) -> String {
        plain(&render(src, 40))
    }

    /// Calls every `fn` a keyword, and knows only Rust.
    pub(crate) struct Keywords;

    impl Highlighter for Keywords {
        fn highlight(&self, lang: &str, lines: &[&str]) -> Option<Groups> {
            (lang == "rust").then(|| {
                lines
                    .iter()
                    .map(|line| {
                        line.match_indices("fn")
                            .map(|(at, _)| (at..at + 2, "@keyword"))
                            .collect()
                    })
                    .collect()
            })
        }
    }

    #[test]
    fn a_fence_in_a_known_language_carries_syntax_groups() {
        let rows = render_with("```rust,ignore\nfn a() {}\n\tfn\n```", 40, Some(&Keywords));
        assert_eq!(
            sketch(&rows),
            "\n  [c:@keyword fn] a() {}\n      [c:@keyword fn]"
        );
        // Unknown language, or no language: the plain code colour.
        for src in ["```text\nfn a\n```", "    fn a"] {
            assert_eq!(
                sketch(&render_with(src, 40, Some(&Keywords))),
                "\n  [c:green fn a]"
            );
        }
    }

    #[test]
    fn highlighted_code_hard_wraps_across_spans() {
        let rows = render_with("```rust\nabfncd\n```", 6, Some(&Keywords));
        assert_eq!(sketch(&rows), "\n  ab[c:@keyword fn]\n  cd");
    }

    #[test]
    fn a_paragraph_is_preceded_by_one_blank_row() {
        assert_eq!(t("hello"), "\nhello");
    }

    #[test]
    fn inline_emphasis_becomes_style_not_punctuation() {
        assert_eq!(
            r("plain *it* **bo** ~~no~~ `code`"),
            "\nplain [i it] [b bo] [s no] [c:green code]"
        );
    }

    #[test]
    fn nested_emphasis_accumulates() {
        assert_eq!(r("*a **b** c*"), "\n[i a ][b [i b]][i  c]");
    }

    #[test]
    fn headings_are_bold_and_the_top_two_are_coloured() {
        assert_eq!(r("# one"), "\n[b [c:magenta one]]");
        assert_eq!(r("### three"), "\n[b three]");
    }

    #[test]
    fn a_soft_break_reflows_and_a_hard_break_does_not() {
        assert_eq!(t("one\ntwo"), "\none two");
        assert_eq!(t("one  \ntwo"), "\none\ntwo");
    }

    #[test]
    fn a_paragraph_wraps_at_the_width_it_was_given() {
        let rows = render("aaaa bbbb cccc dddd", 10);
        assert_eq!(plain(&rows), "\naaaa bbbb\ncccc dddd");
    }

    #[test]
    fn a_fence_is_indented_and_coloured_and_keeps_its_spaces() {
        assert_eq!(
            r("```rust\nfn a() {\n    b();\n}\n```"),
            "\n  [c:green fn a() {]\n  [c:green     b();]\n  [c:green }]"
        );
    }

    #[test]
    fn an_empty_fence_emits_no_code_rows() {
        assert_eq!(render("```rust\n", 40).len(), 1);
    }

    #[test]
    fn a_tight_list_has_no_blank_rows_and_a_loose_one_does() {
        assert_eq!(t("- a\n- b"), "\n• a\n• b");
        assert_eq!(t("- a\n\n- b"), "\n• a\n\n• b");
    }

    #[test]
    fn list_markers_are_dim_and_the_text_is_not() {
        assert_eq!(r("- a"), "\n[d • ]a");
    }

    #[test]
    fn an_ordered_list_counts_from_where_it_started() {
        assert_eq!(
            t("9. a\n10. b\n11. c"),
            "\n9. a\n10. b\n11. c",
            "an item's indent does not change when a wider marker arrives later"
        );
    }

    #[test]
    fn nested_lists_indent_and_change_bullet() {
        assert_eq!(t("- a\n  - b\n    - c\n- d"), "\n• a\n  ◦ b\n    ▪ c\n• d");
    }

    #[test]
    fn a_wrapped_list_item_hangs_under_its_text_not_its_marker() {
        let rows = render("- aaaa bbbb cccc", 10);
        assert_eq!(plain(&rows), "\n• aaaa\n  bbbb\n  cccc");
    }

    #[test]
    fn a_quote_bars_every_row_including_blank_ones() {
        assert_eq!(t("> a\n>\n> b"), "\n│ a\n│\n│ b");
    }

    #[test]
    fn a_quoted_list_keeps_both_prefixes() {
        assert_eq!(t("> - a\n> - b"), "\n│ • a\n│ • b");
    }

    #[test]
    fn a_rule_fills_the_content_width() {
        assert_eq!(plain(&render("---", 8)), "\n────────");
    }

    #[test]
    fn a_link_keeps_its_destination_separate_from_its_label() {
        assert_eq!(
            r("see [docs](http://x) now"),
            "\nsee [u [c:blue [link:http://x docs]]] now"
        );
    }

    #[test]
    fn a_link_whose_text_is_its_url_is_not_repeated() {
        assert_eq!(r("<http://x>"), "\n[u [c:blue [link:http://x http://x]]]");
    }

    #[test]
    fn adjacent_links_do_not_share_destinations_or_unlinked_text() {
        let rows = render(
            "[empty]()[first](https://one.test)[second](https://two.test) after",
            80,
        );
        let linked: Vec<_> = rows
            .iter()
            .flat_map(|r| &r.spans)
            .filter_map(|s| s.link.as_deref().map(|link| (s.text.as_str(), link)))
            .collect();
        assert_eq!(
            linked,
            [
                ("first", "https://one.test"),
                ("second", "https://two.test")
            ]
        );
        assert_eq!(plain(&rows), "\nemptyfirstsecond after");
    }

    #[test]
    fn styled_and_hard_broken_link_labels_keep_the_complete_destination() {
        let dest =
            "https://example.com/oauth/authorize?scope=read%3Aissue%3Ajira%2Cwrite%3Aissue%3Ajira";
        let rows = render(
            &format!("[bold **words** and `code`  \nnext line]({dest}) after"),
            8,
        );
        let spans: Vec<_> = rows.iter().flat_map(|r| &r.spans).collect();
        assert!(
            spans
                .iter()
                .any(|s| s.style.bold && s.link.as_deref() == Some(dest))
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style.color == CODE.color && s.link.as_deref() == Some(dest))
        );
        for span in spans {
            if !span.text.contains("after") {
                assert_eq!(span.link.as_deref(), Some(dest), "{span:?}");
            } else {
                assert_eq!(span.link, None);
            }
        }
        assert!(!plain(&rows).contains(dest));
        assert!(rows.iter().all(|r| r.width() <= 8));
    }

    #[test]
    fn table_clipping_keeps_link_targets_but_not_on_padding_or_ellipsis() {
        let rows = render(
            "| Link | Plain |\n| --- | --- |\n| [a very long label](https://example.com) | x |",
            16,
        );
        let spans: Vec<_> = rows.iter().flat_map(|r| &r.spans).collect();
        assert!(
            spans
                .iter()
                .any(|s| s.link.as_deref() == Some("https://example.com"))
        );
        assert!(spans.iter().any(|s| s.text == "…"));
        for span in spans
            .iter()
            .filter(|s| s.text == "…" || s.text.trim().is_empty() || s.text.contains('│'))
        {
            assert_eq!(span.link, None);
        }
        assert!(rows.iter().all(|r| r.width() <= 16));
    }

    #[test]
    fn a_task_list_gets_boxes() {
        assert_eq!(t("- [ ] a\n- [x] b"), "\n• ☐ a\n• ☑ b");
    }

    #[test]
    fn a_table_is_aligned_and_ruled() {
        assert_eq!(
            t("| a | bbbb |\n|---|------|\n| 1 | 2 |"),
            format!(
                "\na{} │ bbbb\n{}┼{}\n1{} │ 2",
                " ".repeat(16),
                "─".repeat(18),
                "─".repeat(21),
                " ".repeat(16)
            ),
            "trailing padding is trimmed off the row"
        );
    }

    #[test]
    fn a_table_header_is_bold() {
        let rows = render("| a |\n|---|\n| 1 |", 20);
        assert_eq!(sketch(&rows), format!("\n[b a]\n[d {}]\n1", "─".repeat(20)));
    }

    #[test]
    fn a_table_too_wide_to_fit_is_truncated_not_overflowed() {
        let rows = render("| aaaaaa | bbbbbb |\n|---|---|\n| 1 | 2 |", 12);
        for row in &rows {
            assert!(row.width() <= 12, "{:?} is wider than 12", row.text());
        }
        assert!(plain(&rows).contains('…'));
    }

    #[test]
    fn collecting_table_layouts_skips_prose_rows_and_code_highlighting() {
        struct NeverHighlight;
        impl Highlighter for NeverHighlight {
            fn highlight(&self, _: &str, _: &[&str]) -> Option<Groups> {
                panic!("table layout collection must not highlight code")
            }
        }
        let src = "# Heading\n\n**Paragraph** with [link](/target).\n\n```rust\nfn main() {}\n```\n\n<div>raw</div>\n\n- tight **item**\n\n  | a | b |\n  |---|---|\n  | first | row |\n  | much wider body | value |\n\n> | c | d |\n> |---|---|\n> | second | row |\n";
        for sample_to in [0, src.len()] {
            let mut collected = renderer(src, 40, Some(&NeverHighlight), None, sample_to);
            collected.render_document();
            assert!(collected.rows.is_empty());
            assert_eq!(collected.i, collected.ev.len());
            assert_eq!(collected.layouts.len(), 2);
            let empty = TableLayouts::new();
            let mut rendered = renderer(src, 40, None, Some(&empty), sample_to);
            rendered.render_document();
            assert_eq!(collected.layouts, rendered.layouts);
            assert_eq!(
                collect_table_layouts(src, 40, Some(&NeverHighlight), sample_to),
                rendered.layouts
            );
        }
    }

    #[test]
    #[ignore = "offline table layout collection cost probe; no timing assertion"]
    fn table_layout_collection_cost() {
        use std::time::Instant;
        let mut src = String::from("| Name | Value |\n|---|---|\n");
        for row in 0..1000 {
            src.push_str(&format!(
                "| row_{row} with **styled** content | value_{row} |\n"
            ));
        }
        let start = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(collect_table_layouts(&src, 80, None, 0));
        }
        let collection = start.elapsed();
        let start = Instant::now();
        for _ in 0..100 {
            std::hint::black_box(render(&src, 80));
        }
        eprintln!(
            "100 × 1000-row table: collect={collection:?}, render={:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_table_samples_its_first_complete_body_row_not_later_rows() {
        let header = "| a | b |\n|---|---|\n";
        assert_eq!(collect_table_layouts(header, 40, None, 0)[&0], [19, 18]);
        let first = format!("{header}| first | row |\n");
        let expected = collect_table_layouts(&first, 40, None, 0);
        assert_eq!(expected[&0], [20, 17]);
        for tail in [
            "|",
            "| much wider unfinished | value",
            "| much wider finished | value |\n",
        ] {
            let src = format!("{first}{tail}");
            assert_eq!(collect_table_layouts(&src, 40, None, 0), expected);
            assert!(render(&src, 40).starts_with(&render(&first, 40)));
        }
        let partial = format!("{header}| much wider unfinished | value");
        assert_eq!(collect_table_layouts(&partial, 40, None, 0)[&0], [19, 18]);
    }

    #[test]
    fn a_table_resize_sample_can_size_a_shorter_source_prefix() {
        let first = "| a | b |\n|---|---|\n| first | row |\n";
        let complete = format!("{first}| much wider finished | value |\n");
        let src = format!("{complete}| enormous unfinished value | another value");
        let layouts = collect_table_layouts(&src, 40, None, src.len());
        assert_eq!(layouts[&0], [26, 11]);
        let prefix = render_with_tables(first, 40, None, &layouts);
        let whole = render_with_tables(&src, 40, None, &layouts);
        assert!(whole.starts_with(&prefix));
        assert_eq!(
            collect_table_layouts(&src, 40, None, first.len())[&0],
            [20, 17]
        );
        assert_eq!(
            collect_table_layouts(&src, 40, None, first.len() - 1)[&0],
            [20, 17],
            "an empty resize sample falls back to the first complete row"
        );
    }

    #[test]
    fn a_table_layout_uses_source_offsets_and_container_width() {
        let src = "before\n\n> | a | b |\n> |---|---|\n> | first | row |\n\n| c | d |\n|---|---|\n| next | body |\n";
        let layouts = collect_table_layouts(src, 12, None, src.len());
        let quoted = src.find("| a |").unwrap();
        let second = src.find("| c |").unwrap();
        assert_eq!(layouts.len(), 2);
        assert!(layouts[&quoted].iter().sum::<usize>() + 3 <= 10);
        assert!(layouts[&second].iter().sum::<usize>() + 3 <= 12);
        for width in [1, 2, 3, 6, 17, 80] {
            let layouts = collect_table_layouts(src, width, None, src.len());
            assert!(
                render_with_tables(src, width, None, &layouts)
                    .iter()
                    .all(|row| row.width() <= width)
            );
        }
    }

    #[test]
    fn a_table_sample_recognizes_crlf_and_keeps_inline_styles() {
        let src = "| a | b |\r\n|---|---|\r\n| **first** | 界🙂 |\r\n| later wider | value |\r\n";
        let layouts = collect_table_layouts(src, 40, None, 0);
        assert_eq!(layouts[&0], [19, 18]);
        assert!(sketch(&render_with_tables(src, 40, None, &layouts)).contains("[b first]"));
        assert_eq!(
            collect_table_layouts(&src.replace("\r\n", "\n"), 40, None, 0)[&0],
            layouts[&0]
        );
    }

    #[test]
    fn html_is_shown_as_the_raw_text_it_is() {
        assert_eq!(r("<div>\nx\n</div>"), "\n[d <div>]\n[d x]\n[d </div>]");
    }

    #[test]
    fn every_top_level_block_gets_its_own_leading_blank() {
        assert_eq!(t("a\n\nb\n\n- c"), "\na\n\nb\n\n• c");
    }

    // ---- hostile input --------------------------------------------------

    #[test]
    fn a_tab_becomes_spaces_so_the_measured_width_is_the_real_one() {
        // A tab is worth between one and eight columns depending on where the
        // row starts, so a row containing one is not the width we measured.
        let rows = render("a\tb\tc\n\n\tindented", 40);
        assert_eq!(plain(&rows), "\na    b    c\n\n  indented");
        for row in &rows {
            assert!(!row.text().contains('\t'), "{:?}", row.text());
            assert_eq!(row.width(), row.text().chars().count());
        }
    }

    #[test]
    fn an_escape_sequence_in_prose_cannot_reach_the_terminal() {
        // Model output is not trusted input: this one would set a colour, and
        // its cousins move the cursor and clear the screen.
        for src in [
            "before \x1b[31mRED\x1b[0m after",
            "```\n\x1b[2Jcode\n```",
            "<div>\x1b[2J</div>",
            "| a |\n|---|\n| \x1b[31m |\n",
            "[text](http://x/\x1b[31m)",
        ] {
            let text = plain(&render(src, 40));
            assert!(
                !text.contains('\x1b'),
                "an escape survived in {src:?}: {text:?}"
            );
            assert!(text.contains('␛'), "and it was not shown either: {text:?}");
        }
    }

    #[test]
    fn link_destinations_are_metadata_not_terminal_text() {
        let dest = "https://example.com/oauth?scopes=read%3Aissue%3Ajira%2Cwrite%3Aissue%3Ajira";
        let rows = render(&format!("[text]({dest})"), 40);
        assert_eq!(plain(&rows), "\ntext");
        assert!(
            rows.iter()
                .flat_map(|r| &r.spans)
                .any(|s| s.link.as_deref() == Some(dest))
        );
    }

    #[test]
    fn control_characters_become_visible_and_inert() {
        let text = plain(&render("bell\x07 nul\0 del\x7f", 40));
        assert_eq!(text, "\nbell␇ nul␀ del␡");
    }

    #[test]
    fn a_carriage_return_left_inside_code_is_dropped_not_printed() {
        // The tail of a CRLF, which would send the cursor back to column one.
        let rows = render("```\r\nlet x = 1;\r\n```\r\n", 40);
        assert_eq!(plain(&rows), "\n  let x = 1;");
        assert!(!plain(&rows).contains('\r'));
    }

    #[test]
    fn crlf_renders_exactly_as_lf_does() {
        let src = "# Title\n\ntext with *markup*\n\n- one\n- two\n\n```rs\nlet x = 1;\n```\n";
        assert_eq!(
            sketch(&render(&src.replace('\n', "\r\n"), 40)),
            sketch(&render(src, 40))
        );
    }

    #[test]
    fn content_survives_a_prefix_wider_than_the_row() {
        // Nested six deep in twelve columns: the indent is the less
        // interesting half, so it is what gets eaten.
        let src = "- a\n  - b\n    - c\n      - d\n        - e\n          - f\n";
        let rows = render(src, 12);
        let text = plain(&rows);
        for letter in ["a", "b", "c", "d", "e", "f"] {
            assert!(text.contains(letter), "{letter} was clipped away:\n{text}");
        }
        for row in &rows {
            assert!(row.width() <= 12, "{:?}", row.text());
        }
    }

    // ---- shapes that are easy to get wrong ------------------------------

    #[test]
    fn quotes_nest_and_hold_other_blocks() {
        assert_eq!(
            plain(&render("> > deep\n> > quote\n", 30)),
            "\n│ │ deep quote"
        );
        assert_eq!(
            plain(&render("- item\n  > quoted\n", 30)),
            "\n• item\n  │ quoted"
        );
        assert_eq!(
            plain(&render(
                "- item\n\n  | a | b |\n  |---|---|\n  | 1 | 2 |\n",
                30
            )),
            format!(
                "\n• item\n\n  a{} │ b\n  {}┼{}\n  1{} │ 2",
                " ".repeat(12),
                "─".repeat(14),
                "─".repeat(13),
                " ".repeat(12)
            )
        );
    }

    #[test]
    fn a_table_body_row_may_be_ragged() {
        // GFM: extra cells are dropped, missing ones are empty. The parser
        // decides; this pins that we render what it decided without panicking.
        assert_eq!(
            plain(&render("| a | b |\n|---|---|\n| 1 | 2 | 3 |\n| 4 |\n", 24)),
            format!(
                "\na{} │ b\n{}┼{}\n1{} │ 2\n4{} │",
                " ".repeat(10),
                "─".repeat(12),
                "─".repeat(11),
                " ".repeat(10),
                " ".repeat(10)
            )
        );
        assert_eq!(
            plain(&render("| a | b |\n|---|---|\n|  |  |\n", 24)),
            format!(
                "\na{} │ b\n{}┼{}\n{}│",
                " ".repeat(10),
                "─".repeat(12),
                "─".repeat(11),
                " ".repeat(12)
            )
        );
    }

    #[test]
    fn an_ordered_list_may_start_at_zero() {
        assert_eq!(plain(&render("0. zero\n1. one\n", 30)), "\n0. zero\n1. one");
    }

    #[test]
    fn a_nine_digit_list_marker_still_aligns() {
        assert_eq!(
            plain(&render("999999998. big\n999999999. bigger\n", 30)),
            "\n999999998. big\n999999999. bigger"
        );
    }

    #[test]
    fn a_document_of_nothing_but_whitespace_renders_nothing() {
        for src in ["", " ", "   \n\n   ", "\n\n\n", "\t\n\n\t"] {
            assert_eq!(plain(&render(src, 20)), "", "{src:?}");
        }
    }

    #[test]
    fn a_zero_width_character_does_not_stall_the_wrapper() {
        let src = "a\u{200b}b\u{200b}c".repeat(20);
        let rows = render(&src, 8);
        assert!(!rows.is_empty());
        for row in &rows {
            assert!(row.width() <= 8);
        }
    }

    #[test]
    fn lines_splits_on_every_ending_and_pairs_crlf() {
        assert_eq!(lines("a\nb\r\nc\rd"), ["a", "b", "c", "d"]);
        assert_eq!(lines("a\n"), ["a"]);
        assert_eq!(complete_lines("a\nb"), ["a"]);
        assert_eq!(complete_lines("a\r\n"), ["a"]);
        assert!(lines("").is_empty());
    }

    #[test]
    fn no_row_is_ever_wider_than_the_width() {
        let src = "# a very long heading that will not fit\n\n- item with quite a lot of text in it\n\n```\nsome code that is much too long for this\n```\n\n> quoted text that also does not fit\n\n| a | b |\n|---|---|\n| lots of text | more text |\n";
        for width in [4, 10, 20, 40] {
            for row in render(src, width) {
                assert!(
                    row.width() <= width,
                    "width {width}: {:?} is {} wide",
                    row.text(),
                    row.width()
                );
            }
        }
    }

    #[test]
    fn concatenation_holds_across_a_blank_line() {
        // The identity sealing is built on, checked directly.
        let a = "first para\n\n";
        let b = "- and a list\n";
        let mut both = render(a, 30);
        both.extend(render(b, 30));
        assert_eq!(both, render(&format!("{a}{b}"), 30));
    }

    #[test]
    fn fence_openers_and_closers_are_recognised() {
        assert!(is_open_fence("```rust\ncode\n"));
        assert!(!is_open_fence("```rust\ncode\n```\n"));
        assert!(!is_open_fence("``rust\ncode\n"));
        assert!(is_open_fence("~~~\ncode\n```\n"));
        assert!(!is_open_fence("plain text\n"));
        // A closer must not carry an info string.
        assert!(is_open_fence("```\ncode\n``` rust\n"));
    }

    #[test]
    fn deeply_nested_quotes_and_lists_do_not_overflow_stack_or_blow_up() {
        // Run on a 2 MiB thread (smaller than the main thread's 8 MiB stack)
        // to prove there is no O(depth) call-stack recursion.
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let quotes = format!("{}hello\n", "> ".repeat(12_000));
                let quote_rows = render(&quotes, 80);
                let text = plain(&quote_rows);
                assert!(text.contains('h') && text.contains('o'), "{text}");
                for row in &quote_rows {
                    assert!(row.width() <= 80);
                }
                assert!(plain(&render(&quotes, 200)).contains("hello"));

                let lists = format!("{}item\n", "- ".repeat(10_000));
                let list_rows = render(&lists, 80);
                let text = plain(&list_rows);
                assert!(text.contains('i') && text.contains('m'), "{text}");
                for row in &list_rows {
                    assert!(row.width() <= 80);
                }
                assert!(plain(&render(&lists, 200)).contains("item"));
            })
            .unwrap();
        handle.join().unwrap();
    }
}
