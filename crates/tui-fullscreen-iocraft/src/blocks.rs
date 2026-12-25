//! The transcript as blocks: a message, a reasoning summary, a tool call
//! with its result, a note. Each lays itself out at a width into segments
//! (rows inside some chrome), cached until it changes or the width does.

use std::sync::Arc;
use std::time::Duration;

use bruh_core::tool::{CodeExecution, ExecutionCall, ToolPresentation};
use bruh_md::Join;
use bruh_proto::pb;
use bruh_tui::kit::{self, Palette, Places};
use iocraft::Color;
use ratatui::style::{Color as RColor, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::rows::{self, Row, Rows};

/// What a block is.
pub enum Kind {
    /// The startup card.
    Banner(Vec<Line<'static>>),
    /// A user-role message: the human's (`label` none), or a runtime,
    /// compaction or agent message, labelled.
    User {
        text: String,
        label: Option<String>,
    },
    Assistant {
        text: String,
    },
    /// `live` while it streams.
    Reasoning {
        text: String,
        ms: Option<u64>,
        live: bool,
    },
    /// The answer streaming in: Markdown laid out as it arrives.
    Live(Box<Live>),
    Tool(Box<Tool>),
    Note(Vec<Line<'static>>),
}

/// A tool call and, once it finished, its result.
#[derive(Default)]
pub struct Tool {
    pub id: String,
    pub name: String,
    pub args: String,
    pub result: Option<pb::ToolResult>,
    /// A running script's calls, as they start and finish.
    pub nested: Vec<pb::NestedCall>,
    /// A finished script's calls past what its result itemized, paged from
    /// the call log while it is expanded.
    pub paged: Vec<pb::ExecutionCall>,
    pub paging: bool,
    pub page_error: Option<String>,
}

impl Tool {
    pub fn script(&self) -> Option<CodeExecution> {
        match kit::presentation(self.result.as_ref()?)? {
            ToolPresentation::CodeExecution(report) if self.name != "tasks" => Some(*report),
            _ => None,
        }
    }

    /// Calls a finished script made that neither its result nor the pages
    /// so far hold.
    pub fn unpaged(&self) -> Option<(usize, usize)> {
        let report = self.script()?;
        let total = report.calls.len() + report.omitted.calls;
        let have = report.calls.len() + self.paged.len();
        (have < total).then_some((have, total))
    }
}

pub struct Block {
    pub kind: Kind,
    /// Opened in place: a script's calls, a tool's whole output, reasoning.
    pub expanded: bool,
    /// Bumped whenever the block changes.
    pub rev: u64,
    cache: Option<(usize, u64, Arc<Rendered>)>,
}

/// How a segment's rows are framed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Chrome {
    /// Indented by `left` columns.
    Plain { left: u16 },
    /// The human's message: a bar on the left, a tinted panel, a row of
    /// padding above and below.
    Panel { bar: Color, bg: Color },
    /// A compact card (a commit, a test run) indented by `left`.
    Card { left: u16, bar: Color, bg: Color },
}

impl Chrome {
    /// Columns before the rows start.
    pub fn left(self) -> usize {
        match self {
            Chrome::Plain { left } => left as usize,
            Chrome::Panel { .. } => 2,
            Chrome::Card { left, .. } => left as usize + 2,
        }
    }

    /// Columns kept free on the right.
    pub fn right(self) -> usize {
        match self {
            Chrome::Plain { .. } => 1,
            Chrome::Panel { .. } | Chrome::Card { .. } => 2,
        }
    }

    /// Rows of padding above and below.
    pub fn pad(self) -> usize {
        match self {
            Chrome::Panel { .. } => 1,
            _ => 0,
        }
    }

    pub fn content_width(self, width: usize) -> usize {
        width.saturating_sub(self.left() + self.right()).max(8)
    }
}

pub struct Segment {
    pub chrome: Chrome,
    pub rows: Rows,
}

impl Segment {
    pub fn height(&self) -> usize {
        self.rows.len() + 2 * self.chrome.pad()
    }
}

/// A block laid out at a width.
pub struct Rendered {
    pub segments: Vec<Segment>,
    /// Rows, padding included; the block's margin is not.
    pub height: usize,
}

/// What laying a block out reads besides the block.
pub struct Context<'a> {
    pub palette: &'a Palette,
    pub places: &'a Places,
    /// The spinner's frame.
    pub frame: usize,
}

const PANEL_BG: Color = Color::Rgb {
    r: 36,
    g: 40,
    b: 59,
};
const CARD_BG: Color = Color::Rgb {
    r: 30,
    g: 33,
    b: 48,
};
pub const ACCENT: Color = Color::Rgb {
    r: 122,
    g: 162,
    b: 247,
};
const PASS: Color = Color::Rgb {
    r: 158,
    g: 206,
    b: 106,
};
const FAIL: Color = Color::Rgb {
    r: 247,
    g: 118,
    b: 142,
};

fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

impl Block {
    pub fn new(kind: Kind) -> Self {
        Block {
            kind,
            expanded: false,
            rev: 0,
            cache: None,
        }
    }

    pub fn touch(&mut self) {
        self.rev += 1;
        self.cache = None;
    }

    pub fn tool(&self) -> Option<&Tool> {
        match &self.kind {
            Kind::Tool(tool) => Some(tool),
            _ => None,
        }
    }

    pub fn tool_mut(&mut self) -> Option<&mut Tool> {
        match &mut self.kind {
            Kind::Tool(tool) => Some(tool),
            _ => None,
        }
    }

    /// Still running: drawn with the spinner's frame.
    pub fn pending(&self) -> bool {
        self.tool().is_some_and(|tool| tool.result.is_none())
            || matches!(self.kind, Kind::Reasoning { live: true, .. })
    }

    /// Whether Enter or a click opens it in place.
    pub fn expandable(&self) -> bool {
        match &self.kind {
            Kind::Reasoning { .. } => true,
            Kind::Tool(tool) => tool.result.is_some(),
            _ => false,
        }
    }

    /// Blank rows above it, given what is above it.
    pub fn margin(&self, above: Option<&Block>) -> usize {
        match (&self.kind, above.map(|b| &b.kind)) {
            (_, None) => 0,
            (Kind::Tool(_), Some(Kind::Tool(_))) => 0,
            (Kind::Note(_), _) => 0,
            _ => 1,
        }
    }

    /// The block laid out at `width`, from cache when nothing changed.
    pub fn render(&mut self, width: usize, cx: &Context<'_>) -> Arc<Rendered> {
        if let Kind::Live(live) = &mut self.kind {
            let chrome = Chrome::Plain { left: 2 };
            let (sealed, tail) = live.rows(chrome.content_width(width), &cx.palette.markdown);
            let segments = vec![
                Segment {
                    chrome,
                    rows: sealed,
                },
                Segment { chrome, rows: tail },
            ];
            let height = segments.iter().map(Segment::height).sum();
            return Arc::new(Rendered { segments, height });
        }
        let stamp = if self.pending() {
            self.rev.wrapping_mul(31).wrapping_add(cx.frame as u64)
        } else {
            self.rev
        };
        if let Some((w, s, rendered)) = &self.cache
            && *w == width
            && *s == stamp
        {
            return rendered.clone();
        }
        let segments = self.layout(width, cx);
        let height = segments.iter().map(Segment::height).sum();
        let rendered = Arc::new(Rendered { segments, height });
        self.cache = Some((width, stamp, rendered.clone()));
        rendered
    }

    fn layout(&self, width: usize, cx: &Context<'_>) -> Vec<Segment> {
        let plain = |left: u16, rows: Vec<Row>| {
            let chrome = Chrome::Plain { left };
            Segment {
                chrome,
                rows: Arc::new(rows::wrap(rows, chrome.content_width(width))),
            }
        };
        match &self.kind {
            Kind::Banner(lines) => vec![plain(0, lines.iter().cloned().map(tool_row).collect())],
            Kind::Note(lines) => vec![plain(0, lines.iter().cloned().map(tool_row).collect())],
            Kind::User { text, label: None } => {
                let chrome = Chrome::Panel {
                    bar: ACCENT,
                    bg: PANEL_BG,
                };
                let text = kit::display_input(text);
                vec![Segment {
                    chrome,
                    rows: Arc::new(rows::prose(
                        &text,
                        chrome.content_width(width),
                        Style::default(),
                    )),
                }]
            }
            Kind::User {
                text,
                label: Some(label),
            } => {
                let chrome = Chrome::Plain { left: 2 };
                let mut out = vec![Row::new(Line::styled(
                    format!("── {label}"),
                    dim().add_modifier(Modifier::BOLD),
                ))];
                out.extend(rows::prose(
                    &kit::display_input(text),
                    chrome.content_width(width),
                    dim(),
                ));
                vec![Segment {
                    chrome,
                    rows: Arc::new(out),
                }]
            }
            Kind::Assistant { text } => {
                let chrome = Chrome::Plain { left: 2 };
                vec![Segment {
                    chrome,
                    rows: Arc::new(rows::markdown(
                        text,
                        chrome.content_width(width),
                        &cx.palette.markdown,
                    )),
                }]
            }
            Kind::Live(_) => unreachable!("laid out in render"),
            Kind::Reasoning { text, ms, live } => {
                let chrome = Chrome::Plain { left: 2 };
                let lines = text.lines().filter(|l| !l.trim().is_empty()).count();
                let took = ms
                    .filter(|ms| *ms > 0)
                    .map(|ms| {
                        format!(
                            " for {}",
                            bruh_core::fmt::duration(Duration::from_millis(ms))
                        )
                    })
                    .unwrap_or_default();
                let style = dim().add_modifier(Modifier::ITALIC);
                let glyph = if *live {
                    SPINNER[cx.frame % SPINNER.len()]
                } else if self.expanded {
                    "▾"
                } else {
                    "▸"
                };
                let verb = if *live { "Thinking…" } else { "Thought" };
                let mut out = vec![Row::new(Line::from(vec![
                    Span::styled(format!("{glyph} "), Style::default().fg(RColor::Magenta)),
                    Span::styled(
                        format!(
                            "{verb}{took} · {lines} line{}",
                            if lines == 1 { "" } else { "s" }
                        ),
                        style,
                    ),
                ]))];
                if self.expanded {
                    let mut body = rows::prose(text.trim(), chrome.content_width(width) - 2, style);
                    for row in &mut body {
                        row.line.spans.insert(0, Span::raw("  "));
                        row.copy_from = 2;
                    }
                    out.extend(body);
                }
                vec![Segment {
                    chrome,
                    rows: Arc::new(out),
                }]
            }
            Kind::Tool(tool) => self.tool_segments(tool, width, cx),
        }
    }

    fn tool_segments(&self, tool: &Tool, width: usize, cx: &Context<'_>) -> Vec<Segment> {
        let syntax = &cx.palette.markdown.syntax;
        let plain = |rows: Vec<Row>| {
            let chrome = Chrome::Plain { left: 0 };
            Segment {
                chrome,
                rows: Arc::new(rows::wrap(rows, chrome.content_width(width))),
            }
        };
        let Some(result) = &tool.result else {
            let mut out: Vec<Row> = kit::tool_running(&tool.name, &tool.args, cx.frame, cx.places)
                .into_iter()
                .map(tool_row)
                .collect();
            // A running script's calls so far: the newest few.
            let skip = tool.nested.len().saturating_sub(6);
            if skip > 0 {
                out.push(Row::tool(
                    Line::styled(format!("    … {skip} earlier calls"), dim()).into(),
                ));
            }
            for call in &tool.nested[skip..] {
                let mut rows = kit::script_call(&nested(call), cx.places);
                if !call.finished
                    && let Some(first) = rows.first_mut()
                    && let Some(glyph) = first.spans.get_mut(1)
                {
                    glyph.content = format!("  {} ", SPINNER[cx.frame % SPINNER.len()]).into();
                }
                out.extend(rows.into_iter().map(tool_row));
            }
            return vec![plain(out)];
        };
        let exchange: Vec<Row> =
            kit::tool_exchange_lines(&tool.name, &tool.args, result, syntax, cx.places)
                .into_iter()
                .map(Row::tool)
                .collect();
        let Some((heading, rest)) = exchange.split_first() else {
            return Vec::new();
        };
        let mut heading = heading.clone();
        let glyph = if self.expanded { " ▾" } else { " ▸" };
        heading
            .line
            .spans
            .push(Span::styled(glyph, Style::default().fg(RColor::DarkGray)));
        if let Some(report) = tool.script() {
            let mut segments = Vec::new();
            let mut head = vec![heading];
            if self.expanded {
                head.extend(script_calls(tool, &report, cx));
            }
            segments.push(plain(head));
            segments.extend(cards(rest, width));
            return segments;
        }
        let mut out = vec![heading];
        if self.expanded {
            // The whole output, not the first lines of it.
            let text = if result.output.is_empty() {
                "(no output)".to_string()
            } else {
                result.output.clone()
            };
            let style = if result.is_error {
                Style::default().fg(kit::ERROR)
            } else {
                Style::default()
            };
            for line in text.lines() {
                out.push(Row {
                    line: Line::from(vec![
                        Span::styled("  │ ", dim()),
                        Span::styled(line.replace('\t', "    "), style),
                    ]),
                    copy_from: 4,
                    code: true,
                    ..Default::default()
                });
            }
        } else {
            out.extend(rest.iter().cloned());
        }
        vec![plain(out)]
    }
}

pub const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The answer as it streams: rows that can no longer change, laid out once,
/// and the open tail, laid out again whenever more arrives (bruh_md's
/// streaming document, docs/specs/markdown.md).
pub struct Live {
    pub text: String,
    /// Arrived since the document last took it: given to it once per frame,
    /// not once per delta.
    pending: String,
    doc: Option<bruh_md::Doc>,
    width: usize,
    sealed: Vec<Row>,
    sealed_rows: Option<Rows>,
    tail_rows: Option<Rows>,
}

impl Live {
    pub fn new() -> Self {
        Live {
            text: String::new(),
            pending: String::new(),
            doc: None,
            width: 0,
            sealed: Vec::new(),
            sealed_rows: None,
            tail_rows: None,
        }
    }

    pub fn push(&mut self, delta: &str) {
        self.text.push_str(delta);
        self.pending.push_str(delta);
        self.tail_rows = None;
    }

    /// The rows at `width`: the sealed ones, and the tail.
    fn rows(&mut self, width: usize, palette: &bruh_tui::MarkdownPalette) -> (Rows, Rows) {
        if self.doc.is_none() || self.width != width {
            let mut doc = bruh_md::Doc::with_highlighter(width, kit::fences());
            self.sealed = rows::md_rows(doc.push(&self.text), palette);
            self.pending.clear();
            self.doc = Some(doc);
            self.width = width;
            self.sealed_rows = None;
            self.tail_rows = None;
        }
        if !self.pending.is_empty()
            && let Some(doc) = &mut self.doc
        {
            let sealed = doc.push(&std::mem::take(&mut self.pending));
            if !sealed.is_empty() {
                self.sealed.extend(rows::md_rows(sealed, palette));
                self.sealed_rows = None;
            }
        }
        let sealed = self
            .sealed_rows
            .get_or_insert_with(|| Arc::new(self.sealed.clone()))
            .clone();
        let doc = self.doc.as_ref().expect("laid out above");
        let tail = self
            .tail_rows
            .get_or_insert_with(|| Arc::new(rows::md_rows(doc.tail(), palette)))
            .clone();
        (sealed, tail)
    }
}

impl Default for Live {
    fn default() -> Self {
        Self::new()
    }
}

/// A row the inline terminal drew.
fn tool_row(line: Line<'static>) -> Row {
    Row::tool(line.into())
}

/// A running script's call, as a finished one reads.
fn nested(call: &pb::NestedCall) -> ExecutionCall {
    ExecutionCall {
        name: call.name.clone(),
        computer: None,
        arguments: call.args.clone(),
        result: String::new(),
        is_error: call.is_error,
        elapsed_ms: call.elapsed_ns.map(|ns| ns / 1_000_000),
        images: 0,
    }
}

/// An expanded script's calls, every one: the itemized ones, then what has
/// been paged in, then how many are still to come.
fn script_calls(tool: &Tool, report: &CodeExecution, cx: &Context<'_>) -> Vec<Row> {
    let total = report.calls.len() + report.omitted.calls;
    let failed = report.calls.iter().filter(|c| c.is_error).count() + report.omitted.failed;
    let mut out = vec![Row::tool(
        Line::from(vec![
            Span::styled(
                format!("  ⎿ {total} call{}", if total == 1 { "" } else { "s" }),
                dim(),
            ),
            Span::styled(
                if failed > 0 {
                    format!(" · {failed} failed")
                } else {
                    String::new()
                },
                Style::default().fg(kit::ERROR),
            ),
        ])
        .into(),
    )];
    let calls = report
        .calls
        .iter()
        .cloned()
        .chain(tool.paged.iter().map(kit::logged_call));
    for call in calls {
        out.extend(
            kit::script_call(&call, cx.places)
                .into_iter()
                .map(|mut line| {
                    line.spans.insert(0, Span::raw("  "));
                    tool_row(line)
                }),
        );
    }
    let shown = report.calls.len() + tool.paged.len();
    if shown < total {
        let note = match (&tool.page_error, tool.paging) {
            (Some(error), _) => format!("      … {} more: {error}", total - shown),
            (None, true) => format!("      … loading {} more", total - shown),
            (None, false) => format!("      … {} more", total - shown),
        };
        out.push(Row::tool(Line::styled(note, dim()).into()));
    }
    out
}

/// A script's result rows, with each commit, push and test row (and what
/// hangs under it) drawn as a compact card.
fn cards(rows: &[Row], width: usize) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut plain: Vec<Row> = Vec::new();
    let mut i = 0;
    let flush = |plain: &mut Vec<Row>, segments: &mut Vec<Segment>| {
        if !plain.is_empty() {
            let chrome = Chrome::Plain { left: 0 };
            segments.push(Segment {
                chrome,
                rows: Arc::new(rows::wrap(
                    std::mem::take(plain),
                    chrome.content_width(width),
                )),
            });
        }
    };
    while i < rows.len() {
        let text = rows[i].text();
        let body = text.trim_start_matches(|c: char| !c.is_alphanumeric());
        let card = ["Committed", "Tested", "Pushed", "Merged"]
            .iter()
            .any(|verb| body.starts_with(verb));
        if !card {
            plain.push(rows[i].clone());
            i += 1;
            continue;
        }
        flush(&mut plain, &mut segments);
        let indent = text.len() - text.trim_start().len();
        let mut card_rows = vec![rows[i].clone()];
        i += 1;
        while i < rows.len() {
            let t = rows[i].text();
            let lead = t.len() - t.trim_start().len();
            if lead > indent + 2 && !t.trim().is_empty() {
                card_rows.push(rows[i].clone());
                i += 1;
            } else {
                break;
            }
        }
        let failed = card_rows.iter().any(|row| {
            row.line
                .spans
                .iter()
                .any(|s| s.style.fg == Some(kit::ERROR) || s.style.fg == Some(RColor::Red))
        });
        // The card is its own frame: the rows lose the indent they had.
        let strip = indent;
        let card_rows: Vec<Row> = card_rows
            .into_iter()
            .map(|row| {
                let mut row = Row {
                    line: Line::from(strip_columns(&row.line, strip)),
                    links: Vec::new(),
                    copy_from: row.copy_from.saturating_sub(strip),
                    join: Join::Line,
                    code: false,
                };
                row.line.style = Style::default();
                row
            })
            .collect();
        let chrome = Chrome::Card {
            left: indent as u16,
            bar: if failed { FAIL } else { PASS },
            bg: CARD_BG,
        };
        segments.push(Segment {
            chrome,
            rows: Arc::new(rows::wrap(card_rows, chrome.content_width(width))),
        });
    }
    flush(&mut plain, &mut segments);
    segments
}

/// `line` without its first `n` columns (all spaces, by construction).
fn strip_columns(line: &Line<'static>, n: usize) -> Vec<Span<'static>> {
    let mut left = n;
    let mut out = Vec::new();
    for span in &line.spans {
        if left == 0 {
            out.push(span.clone());
            continue;
        }
        let text = span.content.as_ref();
        let spaces = text.len() - text.trim_start_matches(' ').len();
        let cut = spaces.min(left);
        left -= cut;
        let rest = &text[cut..];
        if !rest.is_empty() {
            out.push(Span::styled(rest.to_string(), span.style));
        }
    }
    out
}

/// The text a selection of `rows` copies: wrapped lines joined back, code
/// as it is, furniture left out.
pub fn copy_text<'a>(rows: impl IntoIterator<Item = (&'a Row, usize, usize)>) -> String {
    let mut out = String::new();
    let mut first = true;
    for (row, from, to) in rows {
        let from = from.max(row.copy_from);
        let piece = row.columns(from, to);
        let piece = piece.trim_end();
        if !first {
            match (row.join, row.code) {
                (Join::Line, _) => out.push('\n'),
                (Join::Space, false) => out.push(' '),
                _ => {}
            }
        }
        first = false;
        out.push_str(piece);
    }
    out
}
