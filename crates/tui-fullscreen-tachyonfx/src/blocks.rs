//! The transcript as blocks: one per message, reasoning, tool call or note,
//! each laid out to rows at a width and cached until it changes. A row knows
//! which logical line of its block it shows and which bytes of it, so a
//! selection copies text, not screen rows: a wrapped paragraph is one line,
//! a code line has no gutter.

use std::time::{Duration, Instant};

use bruh_core::tool::{ExecutionCall, ToolPresentation};
use bruh_proto::pb;
use bruh_tui::Palette;
use bruh_tui::kit::{self, Places};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::theme;
use crate::wrap;

/// A row that copies nothing: furniture.
pub const NONE: u32 = u32::MAX;

/// Markdown is laid out once more at this width to find its logical lines.
const WIDE: usize = 1_000;

/// Widest Markdown prose is laid out.
const PROSE: usize = 120;

/// A running script's latest calls shown under it.
const LIVE_CALLS: usize = 6;

/// Lines of a tool's full output shown expanded, before the rest is counted.
const EXPANDED_OUTPUT: usize = 4_000;

#[derive(Clone, Debug)]
pub struct Row {
    pub line: kit::OutputRow,
    /// Which of the block's logical lines this row shows, or [`NONE`].
    pub logical: u32,
    /// The bytes of that logical line shown here.
    pub src: (u32, u32),
    /// The column (from the content's left edge) where they start.
    pub col: u16,
    /// The row's background, gutter included.
    pub fill: Option<Color>,
    /// A glyph in the gutter's first column.
    pub bar: Option<(&'static str, Color)>,
    /// Said at the row's right edge, dim: a tool call's duration.
    pub aside: Option<String>,
}

/// A fenced code block of a message: its first row and its exact text.
#[derive(Clone, Debug)]
pub struct CodeRun {
    pub row: usize,
    pub text: String,
}

#[derive(Debug)]
pub struct Layout {
    pub width: usize,
    after_tool: bool,
    frame: usize,
    pub rows: Vec<Row>,
    pub logical: Vec<String>,
    pub runs: Vec<CodeRun>,
    /// The row a click on it toggles, for a block that expands.
    pub heading: Option<usize>,
}

impl Layout {
    /// What columns `from..to` of row `r` copy: its logical line and the
    /// byte range of it. `None` for furniture.
    pub fn piece(&self, r: usize, from: usize, to: usize) -> Option<(u32, usize, usize)> {
        let row = self.rows.get(r)?;
        if row.logical == NONE {
            return None;
        }
        let text = &self.logical[row.logical as usize];
        let start = (row.src.0 as usize).min(text.len());
        let end = (row.src.1 as usize).clamp(start, text.len());
        let shown = &text[start..end];
        let col = row.col as usize;
        if to <= col && !shown.is_empty() {
            return Some((row.logical, start, start));
        }
        let (a, b) =
            wrap::columns_to_bytes(shown, from.saturating_sub(col), to.saturating_sub(col));
        Some((row.logical, start + a, start + b))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Runtime,
    Compaction,
    Agent,
}

pub struct Nested {
    pub name: String,
    pub args: String,
    pub started: Instant,
    /// Whether it failed and how long it took, once settled.
    pub finished: Option<(bool, Option<Duration>)>,
}

pub struct Tool {
    pub name: String,
    pub args: String,
    pub result: Option<pb::ToolResult>,
    pub started: Instant,
    pub nested: Vec<Nested>,
    /// Its turn ended without a result.
    pub stopped: bool,
}

impl Tool {
    pub fn new(name: String, args: String) -> Self {
        Tool {
            name,
            args,
            result: None,
            started: Instant::now(),
            nested: Vec::new(),
            stopped: false,
        }
    }
}

pub enum Kind {
    User {
        text: String,
        turn: usize,
        origin: Option<Origin>,
        activity: Option<pb::BrowserActivity>,
    },
    Assistant {
        text: String,
        streaming: bool,
    },
    Reasoning {
        text: String,
        streaming: bool,
        ms: Option<u64>,
    },
    Tool(Box<Tool>),
    /// Rows of its own: a notice, a step's usage, a turn's footer.
    Note {
        rows: Vec<Line<'static>>,
        gap: bool,
    },
}

pub struct Block {
    /// Stable while blocks are prepended: effects find their block by it.
    pub id: u64,
    pub kind: Kind,
    pub expanded: bool,
    layout: Option<Layout>,
}

/// What laying a block out depends on besides the block.
pub struct Ctx<'a> {
    pub width: usize,
    pub places: &'a Places,
    pub palette: &'a Palette,
    /// The spinner's frame: running calls are laid out again when it moves.
    pub frame: usize,
    /// The block before is a tool call: tool cards stack without a gap.
    pub after_tool: bool,
}

impl Block {
    pub fn new(id: u64, kind: Kind) -> Self {
        Block {
            id,
            kind,
            expanded: false,
            layout: None,
        }
    }

    pub fn is_tool(&self) -> bool {
        matches!(self.kind, Kind::Tool(_))
    }

    pub fn toggleable(&self) -> bool {
        match &self.kind {
            Kind::Reasoning { text, .. } => !text.trim().is_empty(),
            Kind::Tool(tool) => tool.result.is_some(),
            _ => false,
        }
    }

    /// Drawn differently as time passes: a spinner, a clock.
    pub fn volatile(&self) -> bool {
        match &self.kind {
            Kind::Tool(tool) => tool.result.is_none() && !tool.stopped,
            Kind::Reasoning { streaming, .. } => *streaming,
            _ => false,
        }
    }

    pub fn invalidate(&mut self) {
        self.layout = None;
    }

    pub fn cached(&self) -> Option<&Layout> {
        self.layout.as_ref()
    }

    pub fn layout(&mut self, ctx: &Ctx) -> &Layout {
        let stale = match &self.layout {
            Some(layout) => {
                layout.width != ctx.width
                    || layout.after_tool != ctx.after_tool
                    || (self.volatile() && layout.frame != ctx.frame)
            }
            None => true,
        };
        if stale {
            self.layout = Some(build(self, ctx));
        }
        self.layout.as_ref().expect("laid out")
    }

    /// Rows at `width`: exact once laid out there, a guess before.
    pub fn estimate(&self, width: usize) -> usize {
        if let Some(layout) = self.layout.as_ref().filter(|l| l.width == width) {
            return layout.rows.len();
        }
        let width = width.max(10);
        let text_rows = |text: &str| text.lines().map(|l| l.len() / width + 1).sum::<usize>();
        match &self.kind {
            Kind::User { text, .. } => text_rows(text) + 3,
            Kind::Assistant { text, .. } => text_rows(text) + 1,
            Kind::Reasoning { .. } => 2,
            Kind::Tool(_) => 3,
            Kind::Note { rows, gap } => rows.len() + usize::from(*gap),
        }
    }

    /// The whole block, as its copy marker copies it: a message's Markdown
    /// source, a tool's output.
    pub fn copy_all(&self) -> String {
        match &self.kind {
            Kind::User { text, .. }
            | Kind::Assistant { text, .. }
            | Kind::Reasoning { text, .. } => text.clone(),
            Kind::Tool(tool) => match &tool.result {
                Some(result) => match bruh_tui::result::presentation(result) {
                    Some(ToolPresentation::CodeExecution(report)) => {
                        let mut out = report.source.clone();
                        if !result.output.is_empty() {
                            out.push_str("\n\n");
                            out.push_str(&result.output);
                        }
                        out
                    }
                    _ => result.output.clone(),
                },
                None => tool.args.clone(),
            },
            Kind::Note { rows, .. } => rows
                .iter()
                .map(|row| wrap::text(row).trim().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

struct Builder {
    width: usize,
    rows: Vec<Row>,
    logical: Vec<String>,
    runs: Vec<CodeRun>,
    fill: Option<Color>,
    bar: Option<(&'static str, Color)>,
}

impl Builder {
    fn new_logical(&mut self, text: String) -> u32 {
        self.logical.push(text);
        (self.logical.len() - 1) as u32
    }

    /// A blank line between blocks: copied as one.
    fn spacer(&mut self) {
        let logical = self.new_logical(String::new());
        self.rows.push(Row {
            line: kit::OutputRow::default(),
            logical,
            src: (0, 0),
            col: 0,
            fill: None,
            bar: None,
            aside: None,
        });
    }

    /// A row that copies nothing.
    fn deco(&mut self, line: Line<'static>) {
        self.rows.push(Row {
            line: line.into(),
            logical: NONE,
            src: (0, 0),
            col: 0,
            fill: self.fill,
            bar: self.bar,
            aside: None,
        });
    }

    fn mapped(&mut self, line: kit::OutputRow, logical: u32, src: (usize, usize), col: usize) {
        self.rows.push(Row {
            line,
            logical,
            src: (src.0 as u32, src.1 as u32),
            col: col as u16,
            fill: self.fill,
            bar: self.bar,
            aside: None,
        });
    }

    /// One logical line, wrapped; its first `decor` bytes are furniture.
    fn text(&mut self, line: Line<'static>, decor: usize) {
        self.text_within(line, decor, self.width);
    }

    fn text_within(&mut self, line: Line<'static>, decor: usize, width: usize) {
        let flat = wrap::text(&line);
        let (decor, rows) = wrap::wrap(&line, decor, width);
        let col = wrap::width(&flat[..decor]);
        let logical = self.new_logical(flat[decor..].trim_end().to_string());
        for (row, from, to) in rows {
            self.mapped(row.into(), logical, (from, to), col);
        }
    }
}

fn dim() -> Style {
    Style::default().fg(theme::DIM)
}

fn build(block: &Block, ctx: &Ctx) -> Layout {
    let mut b = Builder {
        width: ctx.width.max(8),
        rows: Vec::new(),
        logical: Vec::new(),
        runs: Vec::new(),
        fill: None,
        bar: None,
    };
    let mut heading = None;
    match &block.kind {
        Kind::User {
            text,
            origin: Some(Origin::Agent),
            ..
        } => {
            b.spacer();
            let (header, gutter, body) = kit::agent_parts(text, b.width, &ctx.palette.agents);
            b.deco(header);
            // Map the Markdown before adding the gutter: it isn't copied.
            let first = b.rows.len();
            let width = b.width.saturating_sub(gutter.width()).min(100);
            markdown(&mut b, body, ctx, width);
            for row in &mut b.rows[first..] {
                row.line = std::mem::take(&mut row.line).prepend_span(gutter.clone());
                row.col += gutter.width() as u16;
            }
        }
        Kind::User {
            text,
            turn,
            origin,
            activity,
        } => user(&mut b, text, *turn, *origin, activity.as_ref()),
        Kind::Assistant { text, .. } => {
            b.spacer();
            if text.trim().is_empty() {
                b.deco(Line::styled("…", dim()));
            } else {
                let width = b.width.min(PROSE);
                markdown(&mut b, text, ctx, width);
            }
        }
        Kind::Reasoning {
            text,
            streaming,
            ms,
        } => {
            b.spacer();
            heading = Some(b.rows.len());
            reasoning(&mut b, text, *streaming, *ms, block.expanded);
        }
        Kind::Tool(tool) => {
            if !ctx.after_tool {
                b.spacer();
            }
            heading = tool.result.is_some().then_some(b.rows.len());
            tool_rows(&mut b, tool, block.expanded, ctx);
        }
        Kind::Note { rows, gap } => {
            if *gap {
                b.spacer();
            }
            for row in rows {
                let row = outdent(row.clone(), 2);
                let decor = leading_spaces(&wrap::text(&row));
                b.text(row, decor);
            }
        }
    }
    Layout {
        width: ctx.width,
        after_tool: ctx.after_tool,
        frame: ctx.frame,
        rows: b.rows,
        logical: b.logical,
        runs: b.runs,
        heading,
    }
}

fn user(
    b: &mut Builder,
    text: &str,
    turn: usize,
    origin: Option<Origin>,
    activity: Option<&pb::BrowserActivity>,
) {
    b.spacer();
    let (label, accent, ink) = match origin {
        None => (format!("you · {turn}"), theme::USER, theme::TEXT),
        Some(Origin::Runtime) => ("runtime".into(), theme::DIM, theme::MUTED),
        Some(Origin::Compaction) => ("context".into(), theme::DIM, theme::MUTED),
        Some(Origin::Agent) => unreachable!("rendered as Markdown"),
    };
    b.fill = Some(theme::PANEL);
    b.bar = Some(("┃", accent));
    // The human's own words need no label; what the runtime or another
    // agent said does.
    if origin.is_some() {
        b.deco(Line::styled(label, Style::default().fg(theme::DIM)));
    }
    let _ = turn;
    let width = b.width.saturating_sub(1);
    for line in text.split('\n') {
        b.text_within(
            Line::styled(line.replace('\t', "    "), Style::default().fg(ink)),
            0,
            width,
        );
    }
    if let Some(activity) = activity {
        for line in kit::browser_activity_lines(activity) {
            b.deco(Line::styled(bruh_tui::clip_columns(&line, width), dim()));
        }
    }
    b.fill = None;
    b.bar = None;
}

fn reasoning(b: &mut Builder, text: &str, streaming: bool, ms: Option<u64>, expanded: bool) {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let glyph = if expanded { "▾ " } else { "▸ " };
    let mut head = vec![
        Span::styled(glyph, Style::default().fg(theme::MUTED)),
        Span::styled(
            if streaming { "Thinking…" } else { "Thought" },
            Style::default()
                .fg(theme::MUTED)
                .add_modifier(Modifier::ITALIC),
        ),
        Span::styled(
            format!(
                " · {} line{}",
                lines.len(),
                if lines.len() == 1 { "" } else { "s" }
            ),
            dim(),
        ),
    ];
    if let Some(ms) = ms.filter(|ms| *ms > 0) {
        head.push(Span::styled(
            format!(" · {}", bruh_core::fmt::duration(Duration::from_millis(ms))),
            dim(),
        ));
    }
    b.text(Line::from(head), glyph.len());
    let style = dim().add_modifier(Modifier::ITALIC);
    if expanded {
        for line in text.lines() {
            b.text(Line::styled(format!("  {line}"), style), 2);
        }
    } else if streaming && let Some(last) = lines.last() {
        let clipped = bruh_tui::clip_columns(last.trim(), b.width.saturating_sub(4));
        b.text(Line::styled(format!("  {clipped}"), style), 2);
    }
}

/// Markdown, each row mapped onto the logical line it shows: laid out once
/// at the width and once wide, where nothing wraps, and the two matched.
fn markdown(b: &mut Builder, text: &str, ctx: &Ctx, width: usize) {
    let mut narrow = kit::md_lines_with_palette(text, width, &ctx.palette.markdown);
    // Headings in the text's own colour, bold, not ANSI magenta.
    for row in &mut narrow {
        for span in &mut row.line.spans {
            if matches!(span.style.fg, Some(Color::Magenta | Color::LightMagenta)) {
                span.style = span.style.fg(theme::TEXT).add_modifier(Modifier::BOLD);
            }
            // The syntax palette's comment grey is too faint on the code tint.
            if span.style.fg == Some(theme::RULE) {
                span.style = span.style.fg(theme::DIM);
            }
        }
    }
    // The block's own spacer separates it; Markdown's leading blank would double it.
    let blank = narrow
        .iter()
        .take_while(|row| wrap::text(&row.line).trim().is_empty())
        .count();
    narrow.drain(..blank);
    let first = b.rows.len();
    let code = markdown_settled(b, text, narrow, width);
    for (i, code) in code.into_iter().enumerate() {
        if code && let Some(row) = b.rows.get_mut(first + i) {
            row.line.line.style = row.line.style.bg(theme::CODE);
        }
    }
}

/// Markdown rows mapped onto logical lines; which of them are fenced code.
fn markdown_settled(
    b: &mut Builder,
    text: &str,
    narrow: Vec<bruh_tui::kit::OutputRow>,
    width: usize,
) -> Vec<bool> {
    struct Logical {
        full: String,
        strip: usize,
        code: bool,
        id: Option<u32>,
    }
    let mut logical: Vec<Logical> = bruh_md::render_with(text, WIDE.max(width), None)
        .iter()
        .map(|row| {
            let full = row.text().trim_end().to_string();
            let code = row.spans.len() >= 2
                && row.spans[0].text == "  "
                && row.spans[1].style.color.is_some();
            Logical {
                strip: if code { 2 } else { 0 },
                full,
                code,
                id: None,
            }
        })
        .collect();
    let id_of = |b: &mut Builder, l: &mut Logical| -> u32 {
        *l.id.get_or_insert_with(|| {
            let text = l.full.get(l.strip..).unwrap_or("").to_string();
            b.new_logical(text)
        })
    };
    let first_row = b.rows.len();
    let mut row_logical: Vec<Option<usize>> = Vec::new();
    let mut next = 0usize;
    let mut current: Option<(usize, usize)> = None;
    for line in narrow {
        let flat = wrap::text(&line);
        let n = flat.trim_end();
        if let Some((l, off)) = current.take() {
            let decor = continuation_decor(&line).min(n.len());
            let content = &n[decor..];
            let full = &logical[l].full;
            let rest = &full[off..];
            let skip = rest.len() - rest.trim_start().len();
            if !content.is_empty() && rest[skip..].starts_with(content) {
                let start = off + skip;
                let end = start + content.len();
                let strip = logical[l].strip;
                let full_len = full.len();
                let id = id_of(b, &mut logical[l]);
                b.mapped(
                    line,
                    id,
                    (start.saturating_sub(strip), end.saturating_sub(strip)),
                    wrap::width(&n[..decor]),
                );
                row_logical.push(Some(l));
                if end < full_len {
                    current = Some((l, end));
                } else {
                    next = l + 1;
                }
                continue;
            }
            next = next.max(l + 1);
        }
        let found = (next..(next + 12).min(logical.len())).find(|&l| {
            let full = &logical[l].full;
            if n.is_empty() {
                full.is_empty()
            } else {
                full.starts_with(n)
            }
        });
        match found {
            Some(l) => {
                let strip = logical[l].strip.min(n.len());
                let full_len = logical[l].full.len();
                let id = id_of(b, &mut logical[l]);
                b.mapped(line, id, (0, n.len() - strip), wrap::width(&n[..strip]));
                row_logical.push(Some(l));
                if n.len() < full_len {
                    current = Some((l, n.len()));
                } else {
                    next = l + 1;
                }
            }
            None => {
                let len = n.len();
                let id = b.new_logical(n.to_string());
                b.mapped(line, id, (0, len), 0);
                row_logical.push(None);
            }
        }
    }
    // Fenced code: runs of code lines, blank lines inside them included.
    let mut l = 0;
    while l < logical.len() {
        if !logical[l].code {
            l += 1;
            continue;
        }
        let start = l;
        let mut end = l + 1;
        loop {
            if end < logical.len() && logical[end].code {
                end += 1;
                continue;
            }
            let mut k = end;
            while k < logical.len() && logical[k].full.is_empty() {
                k += 1;
            }
            if k > end && k < logical.len() && logical[k].code {
                end = k + 1;
                continue;
            }
            break;
        }
        let text = logical[start..end]
            .iter()
            .map(|line| line.full.get(line.strip..).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(at) = row_logical.iter().position(|r| *r == Some(start)) {
            b.runs.push(CodeRun {
                row: first_row + at,
                text,
            });
        }
        l = end;
    }
    let mut code: Vec<bool> = row_logical
        .iter()
        .map(|l| l.is_some_and(|l| logical[l].code))
        .collect();
    // Blank rows inside a block are the block's too.
    let blank: Vec<bool> = b.rows[first_row..]
        .iter()
        .map(|row| wrap::text(&row.line).trim().is_empty())
        .collect();
    for i in 0..code.len() {
        if blank[i]
            && code[..i]
                .iter()
                .rposition(|c| *c)
                .is_some_and(|p| blank[p + 1..i].iter().all(|b| *b))
            && code[i + 1..]
                .iter()
                .position(|c| *c)
                .is_some_and(|n| blank[i + 1..i + 1 + n].iter().all(|b| *b))
        {
            code[i] = true;
        }
    }
    code
}

/// The furniture leading a Markdown continuation row: its indent, a quote's bar.
fn continuation_decor(line: &Line) -> usize {
    let mut bytes = 0;
    for span in &line.spans {
        if !span.content.is_empty() && span.content.chars().all(|c| matches!(c, ' ' | '│')) {
            bytes += span.content.len();
        } else {
            break;
        }
    }
    bytes
}

fn leading_spaces(text: &str) -> usize {
    text.len() - text.trim_start_matches(' ').len()
}

/// Up to `n` leading spaces off a row: the inline terminal's indent, which
/// the gutter here replaces.
fn outdent(mut line: Line<'static>, n: usize) -> Line<'static> {
    let mut left = n;
    for span in &mut line.spans {
        if left == 0 {
            break;
        }
        let spaces = span.content.len() - span.content.trim_start_matches(' ').len();
        let take = spaces.min(left);
        if take > 0 {
            span.content = span.content[take..].to_string().into();
            left -= take;
        }
        if !span.content.is_empty() {
            break;
        }
    }
    line.spans.retain(|span| !span.content.is_empty());
    line
}

/// A tool card groups the response instead of the inline terminal's `⎿`.
/// Its background belongs to the full-screen theme, so use that theme's
/// action and error colours too, unless the user chose ANSI highlighting.
fn card_line(mut line: Line<'static>, syntax: &bruh_tui::SyntaxPalette) -> Line<'static> {
    if !syntax.uses_ansi() {
        let adapt = |style: &mut Style| match style.fg {
            // A bold agent name can also be cyan; keep its identity colour.
            Some(Color::Cyan) if !style.add_modifier.contains(Modifier::BOLD) => {
                style.fg = Some(theme::CYAN);
            }
            Some(Color::Red) => style.fg = Some(theme::ERR),
            _ => {}
        };
        adapt(&mut line.style);
        for span in &mut line.spans {
            adapt(&mut span.style);
        }
    }
    // A glyph some fonts draw two cells wide, over what follows it.
    for span in &mut line.spans {
        if span.content.contains('✎') {
            span.content = span.content.replace('✎', "± ").into();
        }
    }
    for span in &mut line.spans {
        if span.content.trim().is_empty() {
            continue;
        }
        if let Some(rest) = span.content.trim_start().strip_prefix('⎿') {
            let lead = span.content.len() - span.content.trim_start().len();
            span.content = format!("{} {rest}", " ".repeat(lead)).into();
        }
        break;
    }
    line
}

/// A span that is only a duration (`24ms`, `1.5s`, `2m 3s`), as the inline
/// terminal stamps calls after their glyph.
fn is_duration(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && t.starts_with(|c: char| c.is_ascii_digit())
        && t.ends_with(['s', 'm', 'h'])
        && t.chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '.' | ' ' | 'm' | 's' | 'h'))
}

/// A tool row without its duration, and the duration, for the right edge.
fn split_duration(mut line: Line<'static>) -> (Line<'static>, Option<String>) {
    match line.spans.iter().position(|s| is_duration(&s.content)) {
        Some(at) => {
            let span = line.spans.remove(at);
            (line, Some(span.content.trim().to_string()))
        }
        None => (line, None),
    }
}

/// One of a tool card's rows, its duration at the right edge.
fn tool_text(b: &mut Builder, line: Line<'static>) {
    let (line, elapsed) = split_duration(line);
    // A zero says nothing.
    let elapsed = elapsed.filter(|e| e != "0ms");
    let decor = decor_of(&line);
    let first = b.rows.len();
    b.text(line, decor);
    if let Some(row) = b.rows.get_mut(first) {
        row.aside = elapsed;
    }
}

/// The furniture of a tool row: a line-number gutter, a diff's sign, a
/// result's `⎿ ` or `│ `, the indent.
fn decor_of(line: &Line) -> usize {
    let spans = &line.spans;
    if let Some(first) = spans.first() {
        let gutter = first
            .content
            .trim_end_matches(' ')
            .trim_end_matches('│')
            .trim();
        let numbered = !gutter.is_empty() && gutter.chars().all(|c| c.is_ascii_digit());
        if numbered && first.content.ends_with(' ') {
            if let Some(sign) = spans.get(1)
                && matches!(sign.content.as_ref(), "+ " | "- " | "  ")
            {
                return first.content.len() + sign.content.len();
            }
            return first.content.len();
        }
        if first.content.trim().is_empty()
            && let Some(sign) = spans.get(1)
            && matches!(sign.content.as_ref(), "+ " | "- ")
            && line.style.bg.is_some()
        {
            return first.content.len() + sign.content.len();
        }
    }
    let flat = wrap::text(line);
    let lead = leading_spaces(&flat);
    let rest = &flat[lead..];
    for glyph in ["⎿ ", "│ "] {
        if let Some(after) = rest.strip_prefix(glyph) {
            return lead + glyph.len() + leading_spaces(after);
        }
    }
    lead
}

fn tool_rows(b: &mut Builder, tool: &Tool, expanded: bool, ctx: &Ctx) {
    let colour = match &tool.result {
        None if tool.stopped => theme::DIM,
        None => theme::ACCENT,
        Some(result) if result.is_error => theme::ERR,
        Some(_) => theme::mix(theme::BG, theme::OK, 0.55),
    };
    b.fill = Some(theme::CARD);
    b.bar = Some(("▎", colour));
    let syntax = &ctx.palette.markdown.syntax;
    let rows: Vec<Line<'static>> = match &tool.result {
        Some(result) => {
            kit::tool_exchange_lines(&tool.name, &tool.args, result, syntax, ctx.places)
                .into_iter()
                .map(|row| row.line)
                .collect()
        }
        None => running(tool, ctx),
    };
    let card = |line| card_line(outdent(line, 2), syntax);
    let mut rows = rows.into_iter().map(card);
    if let Some(mut head) = rows.next() {
        // A disclosure chevron replaces the action glyph, but not a failure:
        // focus recolours the rail and a colourless terminal can't show it.
        if tool.result.is_some()
            && let Some((first, rest)) = head.spans.split_first_mut()
            && first.content.trim().chars().count() == 1
            && !first.content.trim().chars().all(char::is_alphanumeric)
        {
            // The action follows the glyph and optional duration.
            if let Some(action) = rest
                .iter_mut()
                .find(|s| !s.content.trim().is_empty() && !is_duration(&s.content))
            {
                action.style = Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD);
            }
            let chevron = Span::styled(
                if expanded { "▾ " } else { "▸ " },
                Style::default().fg(theme::MUTED),
            );
            if first.content.trim() == "✘" {
                head.spans.insert(0, chevron);
            } else {
                *first = chevron;
            }
        }
        tool_text(b, head);
    }
    let report = tool
        .result
        .as_ref()
        .and_then(bruh_tui::result::presentation)
        .and_then(|presentation| match presentation {
            ToolPresentation::CodeExecution(report) => Some(report),
            _ => None,
        });
    if expanded && let Some(result) = &tool.result {
        match &report {
            Some(report) => {
                label(b, "Source");
                let source = kit::script_source(&tool.name, &tool.args)
                    .unwrap_or_else(|| report.source.clone());
                code(b, "script.ts", &source, ctx);
                let total = report.calls.len() + report.omitted.calls;
                if total > 0 {
                    label(b, "Calls");
                    for line in kit::call_rows(&report.calls, ctx.places) {
                        tool_text(b, card(line));
                    }
                    if report.omitted.calls > 0 {
                        b.text(
                            Line::styled(
                                format!("… {} more in the call log", report.omitted.calls),
                                dim(),
                            ),
                            0,
                        );
                    }
                }
                label(b, "Result");
            }
            None => {
                // The whole output in place of its excerpt.
                label(b, "Output");
                let style = if result.is_error {
                    Style::default().fg(theme::ERR)
                } else {
                    Style::default().fg(theme::MUTED)
                };
                let lines: Vec<&str> = result.output.lines().collect();
                for line in lines.iter().take(EXPANDED_OUTPUT) {
                    b.text(Line::styled(line.replace('\t', "    "), style), 0);
                }
                if lines.len() > EXPANDED_OUTPUT {
                    b.text(
                        Line::styled(
                            format!("… {} more lines", lines.len() - EXPANDED_OUTPUT),
                            dim(),
                        ),
                        0,
                    );
                }
                b.fill = None;
                b.bar = None;
                return;
            }
        }
    }
    for line in rows {
        tool_text(b, line);
    }
    b.fill = None;
    b.bar = None;
}

fn label(b: &mut Builder, text: &str) {
    b.deco(Line::default());
    b.deco(Line::styled(text.to_string(), dim()));
}

/// Source behind a line-number gutter, which copying leaves out.
fn code(b: &mut Builder, path: &str, source: &str, ctx: &Ctx) {
    let rows = kit::highlighted(path, source, &ctx.palette.markdown.syntax);
    let digits = rows.len().max(1).to_string().len();
    for (i, spans) in rows.into_iter().enumerate() {
        let gutter = format!("{:>digits$} ", i + 1);
        let decor = gutter.len();
        let mut line = vec![Span::styled(gutter, dim())];
        line.extend(
            spans
                .into_iter()
                .map(|span| Span::styled(span.content.replace('\t', "    "), span.style)),
        );
        b.text(Line::from(line), decor);
    }
}

/// A call still running: its spinner and clock, and a script's latest calls.
fn running(tool: &Tool, ctx: &Ctx) -> Vec<Line<'static>> {
    let mut heading = kit::tool_heading(&tool.name, &tool.args, ctx.places);
    heading.spans.insert(
        0,
        Span::styled(
            format!(
                "  {} ",
                if tool.stopped {
                    "■"
                } else {
                    kit::spinner(ctx.frame)
                }
            ),
            Style::default().fg(if tool.stopped {
                theme::DIM
            } else {
                theme::ACCENT
            }),
        ),
    );
    let elapsed = tool.started.elapsed().as_secs();
    if elapsed > 0 && !tool.stopped {
        heading
            .spans
            .push(Span::styled(format!(" · {elapsed}s"), dim()));
    }
    if tool.stopped {
        heading.spans.push(Span::styled(" · stopped", dim()));
    }
    let mut out = vec![heading];
    if tool.nested.is_empty() {
        if let Some(source) = kit::script_source(&tool.name, &tool.args) {
            for line in source.lines().take(4) {
                out.push(Line::styled(format!("    {line}"), dim()));
            }
        }
        return out;
    }
    let settled: Vec<ExecutionCall> = tool
        .nested
        .iter()
        .filter(|call| call.finished.is_some())
        .map(|call| {
            let (is_error, elapsed) = call.finished.unwrap_or((false, None));
            ExecutionCall {
                name: call.name.clone(),
                arguments: call.args.clone(),
                result: String::new(),
                is_error,
                computer: None,
                elapsed_ms: elapsed.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                images: 0,
            }
        })
        .collect();
    let rows = kit::call_rows(&settled, ctx.places);
    let skip = rows.len().saturating_sub(LIVE_CALLS);
    if skip > 0 {
        out.push(Line::styled(format!("    … {skip} earlier"), dim()));
    }
    out.extend(rows.into_iter().skip(skip));
    for call in tool.nested.iter().filter(|call| call.finished.is_none()) {
        let mut line = kit::tool_heading(&call.name, &call.args, ctx.places);
        line.spans.insert(
            0,
            Span::styled(
                format!("    {} ", kit::spinner(ctx.frame)),
                Style::default().fg(theme::ACCENT),
            ),
        );
        let secs = call.started.elapsed().as_secs();
        if secs > 0 {
            line.spans.push(Span::styled(format!(" · {secs}s"), dim()));
        }
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx<'a>(places: &'a Places, palette: &'a Palette, width: usize) -> Ctx<'a> {
        Ctx {
            width,
            places,
            palette,
            frame: 0,
            after_tool: false,
        }
    }

    fn copy_rows(layout: &Layout, rows: std::ops::Range<usize>) -> String {
        let mut pieces: Vec<(u32, usize, usize)> = Vec::new();
        for r in rows {
            if let Some((l, a, b)) = layout.piece(r, 0, usize::MAX) {
                match pieces.last_mut() {
                    Some(last) if last.0 == l => {
                        last.1 = last.1.min(a);
                        last.2 = last.2.max(b);
                    }
                    _ => pieces.push((l, a, b)),
                }
            }
        }
        pieces
            .iter()
            .map(|(l, a, b)| &layout.logical[*l as usize][*a..*b])
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_wrapped_paragraph_copies_as_one_line_and_code_keeps_its_indent() {
        let (places, palette) = (Places::default(), Palette::default());
        let text = "A paragraph that is long enough to wrap at a narrow width, more than once.\n\n```rust\nfn main() {\n    let x = 1;\n}\n```\n";
        let mut block = Block::new(
            0,
            Kind::Assistant {
                text: text.into(),
                streaming: false,
            },
        );
        let layout = block.layout(&ctx(&places, &palette, 30));
        assert!(layout.rows.len() > 6, "{:?}", layout.rows);
        let all = copy_rows(layout, 0..layout.rows.len());
        assert_eq!(
            all.trim(),
            "A paragraph that is long enough to wrap at a narrow width, more than once.\n\nfn main() {\n    let x = 1;\n}"
        );
        assert_eq!(layout.runs.len(), 1);
        assert_eq!(layout.runs[0].text, "fn main() {\n    let x = 1;\n}");
    }

    #[test]
    fn a_diff_row_copies_without_its_gutter_and_sign() {
        let line = Line::from(vec![
            Span::raw("12 "),
            Span::raw("+ "),
            Span::raw("    let y = 2;"),
        ])
        .style(Style::default().bg(Color::Green));
        assert_eq!(decor_of(&line), 5);
        let line = Line::from(vec![Span::raw("⎿ "), Span::raw("Note")]);
        assert_eq!(decor_of(&line), "⎿ ".len());
    }

    #[test]
    fn tool_card_labels_and_failures_follow_the_theme_but_keep_ansi_and_custom_colours() {
        let custom = Color::Rgb(45, 98, 102);
        let line = Line::from(vec![
            Span::styled("Explored", Style::default().fg(Color::Cyan)),
            Span::styled("missing", Style::default().fg(custom)),
        ])
        .style(Style::default().fg(Color::Red));
        let card = card_line(line.clone(), &bruh_tui::SyntaxPalette::default());
        assert_eq!(card.style.fg, Some(theme::ERR));
        assert_eq!(card.spans[0].style.fg, Some(theme::CYAN));
        assert_eq!(card.spans[1].style.fg, Some(custom));
        let ansi = bruh_tui::SyntaxPalette::colorscheme("ansi").unwrap();
        assert_eq!(card_line(line.clone(), &ansi), line);
    }

    #[test]
    fn the_human_s_message_wraps_inside_its_panel() {
        let (places, palette) = (Places::default(), Palette::default());
        let mut block = Block::new(
            0,
            Kind::User {
                text: "one two three four five six seven".into(),
                turn: 3,
                origin: None,
                activity: None,
            },
        );
        let layout = block.layout(&ctx(&places, &palette, 16));
        let texts: Vec<String> = layout.rows.iter().map(|r| wrap::text(&r.line)).collect();
        assert_eq!(texts[1], "one two three", "{texts:?}");
        assert_eq!(
            copy_rows(layout, 0..layout.rows.len()).trim(),
            "one two three four five six seven"
        );
        assert!(layout.rows[1].bar.is_some() && layout.rows[1].fill == Some(theme::PANEL));
    }
}
