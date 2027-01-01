//! Turning events into lines.
//!
//! Pure, so the formatting rules are testable without a terminal. `lib.rs` owns
//! the terminal and calls in here; nothing in this file knows what a viewport
//! is.

pub use crate::command::Places;
use crate::entry::{self, Kind, Origin, Role};
pub use crate::syntax::SyntaxPalette;
use crate::{OutputRow, output::LinkRange};
use bruh_core::fmt::abbrev;
use bruh_core::tool::{Diff, PresentationKind, ToolPresentation};
use bruh_proto::pb::TaskTally as Tally;
use bruh_proto::pb::{self, Phase};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::path::Path;
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const USER: Color = Color::Cyan;
pub const TOOL: Color = Color::Cyan;
pub const ERROR: Color = Color::Red;

/// Semantic colours for the status bar and conversation.
///
/// RGB rather than ratatui types so the application can project live config
/// into this frontend without depending on its rendering library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Palette {
    pub status: StatusPalette,
    pub state: StatePalette,
    pub markdown: MarkdownPalette,
    pub turns: TurnPalette,
    pub agents: AgentPalette,
}

/// Agents' colours: the root's, and a pool each other agent takes one from by
/// its name, so the same agent is the same colour in every view and session.
///
/// They come from the colour scheme, so agents match the code around them;
/// `palette.agents` in config replaces either part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPalette {
    root: Color,
    pool: Vec<Color>,
}

/// The groups the root's colour is taken from, the first a scheme defines.
const AGENT_ROOT_GROUPS: &[&str] = &["@operator", "@string.escape"];

/// The groups the pool is taken from, in order; repeats are dropped.
const AGENT_POOL_GROUPS: &[&str] = &[
    "@keyword",
    "@variable.parameter",
    "@string",
    "@function",
    "@variable.builtin",
    "@number",
    "@type",
    "@property",
];

impl Default for AgentPalette {
    fn default() -> Self {
        Self::scheme(&SyntaxPalette::default())
    }
}

impl AgentPalette {
    /// The accents of a scheme, after its configured highlight overrides: the
    /// root takes the operator colour, the pool the other accents. The root's
    /// colour is kept out of the pool so no agent is mistaken for it.
    pub fn scheme(syntax: &SyntaxPalette) -> Self {
        let fg = |group: &&str| syntax.get(group).fg;
        let root = AGENT_ROOT_GROUPS.iter().find_map(fg).unwrap_or(Color::Cyan);
        let mut pool = Vec::new();
        for colour in AGENT_POOL_GROUPS.iter().filter_map(fg) {
            if colour != root && !pool.contains(&colour) {
                pool.push(colour);
            }
        }
        Self { root, pool }
    }

    /// Replace the root's colour.
    pub fn set_root(&mut self, colour: [u8; 3]) {
        self.root = rgb(colour);
    }

    /// Replace the pool. An empty one leaves agents uncoloured.
    pub fn set_pool(&mut self, pool: impl IntoIterator<Item = [u8; 3]>) {
        self.pool = pool.into_iter().map(rgb).collect();
    }

    /// The same name always gets the same colour; an empty pool leaves agents
    /// in the terminal's default colour.
    pub fn colour(&self, name: &str) -> Color {
        if name == crate::agents::ROOT {
            return self.root;
        }
        if self.pool.is_empty() {
            return Color::Reset;
        }
        let hash = name.bytes().fold(0xcbf29ce484222325u64, |h, b| {
            (h ^ b as u64).wrapping_mul(0x100000001b3)
        });
        self.pool[(hash % self.pool.len() as u64) as usize]
    }

    pub fn style(&self, name: &str) -> Style {
        Style::default()
            .fg(self.colour(name))
            .add_modifier(Modifier::BOLD)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnPalette {
    pub user: Vec<[u8; 3]>,
    pub bruh: Vec<[u8; 3]>,
}

impl Default for TurnPalette {
    fn default() -> Self {
        Self {
            user: vec![[36, 40, 59], [24, 57, 51], [61, 36, 54]],
            bruh: vec![[20, 24, 39], [18, 35, 22], [44, 24, 30]],
        }
    }
}

#[derive(Clone, Copy)]
struct TurnColours {
    user: Option<[u8; 3]>,
    bruh: Option<[u8; 3]>,
}

impl TurnPalette {
    fn select(&self, turn: usize, previous: Option<[u8; 3]>) -> TurnColours {
        let user = pick_background(&self.user, turn, previous);
        TurnColours {
            user,
            bruh: pick_background(&self.bruh, turn, user.or(previous)),
        }
    }
}

/// Rotate preferences, but skip near-matches to the neighboring shaded block.
/// A pool of similar colours cannot guarantee separation; use its best option.
fn pick_background(pool: &[[u8; 3]], turn: usize, previous: Option<[u8; 3]>) -> Option<[u8; 3]> {
    if pool.is_empty() {
        return None;
    }
    let start = turn.saturating_sub(1) % pool.len();
    let Some(previous) = previous else {
        return Some(pool[start]);
    };
    let previous = oklab(previous);
    let mut best = (pool[start], -1.0);
    for offset in 0..pool.len() {
        let colour = pool[(start + offset) % pool.len()];
        let distance: f64 = oklab(colour)
            .into_iter()
            .zip(previous)
            .map(|(a, b)| (a - b).powi(2))
            .sum();
        // Euclidean Oklab distance: a modest visible difference, not a text
        // contrast/accessibility guarantee. Compare squared distances.
        if distance >= 0.06_f64.powi(2) {
            return Some(colour);
        }
        if distance > best.1 {
            best = (colour, distance);
        }
    }
    Some(best.0)
}

/// sRGB -> linear RGB -> Oklab, so hue and lightness both affect similarity.
fn oklab([r, g, b]: [u8; 3]) -> [f64; 3] {
    let linear = |channel: u8| {
        let value = f64::from(channel) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    let (r, g, b) = (linear(r), linear(g), linear(b));
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    [
        0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s,
        1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s,
        0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s,
    ]
}

/// Keep padding out of source: the backend fills the physical row after layout.
/// A line that already has a row background keeps it: a diff row's tint is
/// the whole point of that row.
pub fn background(line: impl Into<OutputRow>, colour: Option<[u8; 3]>) -> OutputRow {
    let mut line = line.into();
    if let Some(colour) = colour
        && line.style.bg.is_none()
    {
        line.line.style = line.style.bg(rgb(colour));
    }
    line
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkdownPalette {
    /// `None` preserves the terminal's own ANSI green.
    pub code: Option<[u8; 3]>,
    /// Colours for code: fenced blocks in replies, and edit and write results.
    /// Shared, because every committed Markdown entry keeps its palette.
    pub syntax: std::sync::Arc<SyntaxPalette>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusPalette {
    pub background: [u8; 3],
    pub foreground: [u8; 3],
    pub model_background: [u8; 3],
    pub effort_background: [u8; 3],
    pub segment_foreground: [u8; 3],
}

impl Default for StatusPalette {
    fn default() -> Self {
        // Tokyo Night's restrained blue-greys keep the full-width bar distinct
        // without turning it into the brightest thing on screen. Only the
        // current phase gets a saturated accent.
        Self {
            background: [36, 40, 59],
            foreground: [169, 177, 214],
            model_background: [61, 89, 161],
            effort_background: [65, 72, 104],
            segment_foreground: [192, 202, 245],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatePalette {
    pub waiting: StateStylePalette,
    pub provider: StateStylePalette,
    pub tool_call: StateStylePalette,
}

impl Default for StatePalette {
    fn default() -> Self {
        let foreground = [26, 27, 38];
        Self {
            waiting: StateStylePalette {
                background: [158, 206, 106],
                foreground,
            },
            provider: StateStylePalette {
                background: [224, 175, 104],
                foreground,
            },
            tool_call: StateStylePalette {
                background: [187, 154, 247],
                foreground,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateStylePalette {
    pub background: [u8; 3],
    pub foreground: [u8; 3],
}

fn rgb([red, green, blue]: [u8; 3]) -> Color {
    Color::Rgb(red, green, blue)
}

/// How much of a durable tool result both live and resumed history show.
pub const TOOL_OUTPUT_LINES: usize = 3;
pub(crate) const TOOL_OUTPUT_COLUMNS: usize = 120;

pub(crate) fn dim() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}

/// What the status bar shows, as the terminal last heard it: the root's
/// phase and settings from its status, the session's counters from its cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub phase: Phase,
    pub provider: bruh_core::provider::ProviderId,
    pub model: String,
    /// Selected reasoning effort, or `default` when the provider chooses.
    pub effort: String,
    /// Size of the last prompt sent. A level: assigned, never summed.
    pub context: u64,
    /// The model's window, when we know it. `None` renders a raw count rather
    /// than a fabricated percentage.
    pub window: Option<u64>,
    /// Whole-prompt input accumulated across the session.
    pub input: u64,
    /// Output accumulated across the session.
    pub output: u64,
}

impl Status {
    pub fn new(provider: bruh_core::provider::ProviderId, model: impl Into<String>) -> Self {
        Status {
            phase: Phase::Idle,
            provider,
            model: model.into(),
            effort: "default".into(),
            context: 0,
            window: None,
            input: 0,
            output: 0,
        }
    }

    /// Seed or refresh the session counters from the session's cost.
    pub fn with_cost(mut self, cost: &pb::Cost) -> Self {
        self.set_cost(cost);
        self
    }

    pub fn set_cost(&mut self, cost: &pb::Cost) {
        self.context = cost.context;
        self.input = crate::tokens::input(cost);
        self.output = cost.output;
    }

    /// How full the window is, when there is a window to be full of.
    pub fn fill(&self) -> Option<u64> {
        match self.window {
            Some(w) if w > 0 => Some(self.context * 100 / w),
            _ => None,
        }
    }
}

/// The phase as the protocol says it, an unknown or unset one read as idle.
pub fn phase(phase: Option<Phase>) -> Phase {
    match phase {
        Some(phase @ (Phase::AwaitingProvider | Phase::RunningTools | Phase::CheckingStop)) => {
            phase
        }
        _ => Phase::Idle,
    }
}

/// A finished item, as it should appear in scrollback.
///
/// `width` is the terminal's, because assistant prose is Markdown and Markdown
/// has to be laid out at a width to become rows. Everything else here ignores
/// it and lets `emit` wrap.
///
/// Returns nothing for items that were already shown while streaming or that
/// carry nothing a reader wants — an empty vector means "print nothing", not
/// "print a blank line".
#[cfg(test)]
pub fn item_lines(item: &pb::Entry, show_reasoning: bool, width: usize) -> Vec<OutputRow> {
    item_lines_with_palette(item, show_reasoning, width, &MarkdownPalette::default())
}

/// Browser activity the host attached to a human message, without the
/// model-facing repro data. The renderer adds its own styling and gutter.
pub fn browser_activity_lines(activity: &pb::BrowserActivity) -> Vec<String> {
    let steps = activity.total as usize;
    let mut lines = vec![format!(
        "⌁ {steps} browser step{} in {}'s browser",
        if steps == 1 { "" } else { "s" },
        activity.agent
    )];
    lines.extend(activity.steps.iter().map(|step| format!("  · {step}")));
    let more = steps.saturating_sub(activity.steps.len());
    if more > 0 {
        lines.push(format!("  · … and {more} more"));
    }
    lines
}

pub fn item_lines_with_palette(
    item: &pb::Entry,
    show_reasoning: bool,
    width: usize,
    palette: &MarkdownPalette,
) -> Vec<OutputRow> {
    match &item.kind {
        Some(Kind::Message(message)) if entry::role(message) == Role::User => {
            let text = &with_attachments(message);
            let mut out = vec![Line::default()];
            // What the human did in a browser rides along as data for the
            // model; they see a summary of it, not the JSON. Only on the
            // human's own messages, as the web UI does.
            let activity = entry::origin(message)
                .is_none()
                .then(|| message.browser_activity.as_option())
                .flatten();
            // A submitted paste keeps the same wrapping and continuation
            // indent as its editor, but has no live caret or row limit.
            let (rows, _) = prompt_rows(text, 0, width, usize::MAX);
            for row in rows {
                let text = row.to_string();
                let (prefix, body) = text.split_at(MARK.len());
                out.push(Line::from(vec![
                    Span::styled(prefix.to_string(), Style::default().fg(USER)),
                    Span::raw(body.to_string()),
                ]));
            }
            if let Some(activity) = activity {
                for line in browser_activity_lines(activity) {
                    out.push(Line::from(vec![
                        Span::raw(" ".repeat(MARK.len())),
                        Span::styled(clip_columns(&line, width.saturating_sub(MARK.len())), dim()),
                    ]));
                }
            }
            out
        }
        Some(Kind::Message(message)) => {
            return md_lines_with_palette(&message.text, width, palette);
        }
        Some(Kind::Reasoning(reasoning)) if show_reasoning && !reasoning.text.trim().is_empty() => {
            let mut out = vec![Line::default()];
            out.extend(
                reasoning
                    .text
                    .lines()
                    .map(|line| assistant_line(line, true)),
            );
            out
        }
        Some(Kind::ToolCall(call)) => vec![tool_start(&call.name, &call.args)],
        Some(Kind::ToolResult(result)) => result_lines(result, &Places::default(), &palette.syntax),
        _ => Vec::new(),
    }
    .into_iter()
    .map(Into::into)
    .collect()
}

/// A message's text with what was attached to it (an upload from the
/// browser), one line each after it.
fn with_attachments(message: &pb::Message) -> String {
    if message.attachments.is_empty() {
        return message.text.clone();
    }
    let attached = message
        .attachments
        .iter()
        .map(|attachment| {
            format!(
                "Attachment: {} ({}, {} {})",
                attachment.name,
                attachment.media_type,
                attachment.size,
                if attachment.size == 1 {
                    "byte"
                } else {
                    "bytes"
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    if message.text.is_empty() {
        attached
    } else {
        format!("{}\n\n{attached}", message.text)
    }
}

/// One line of assistant output, shared by incremental and resumed rendering.
pub fn assistant_line(text: &str, reasoning: bool) -> Line<'static> {
    if reasoning {
        Line::styled(text.to_string(), dim())
    } else {
        Line::from(text.to_string())
    }
}

/// A whole Markdown document, laid out at `width`.
///
/// The same renderer the live stream uses, so a message looks identical whether
/// it was watched arriving, reprinted from an item, or replayed from a session
/// file. There is no second implementation to drift.
pub fn md_lines_with_palette(
    text: &str,
    width: usize,
    palette: &MarkdownPalette,
) -> Vec<OutputRow> {
    bruh_md::render_with(text, width.max(1), Some(&crate::highlight::FENCES))
        .into_iter()
        .map(|row| md_line_with_palette(row, palette))
        .collect()
}

/// One rendered Markdown row, as ratatui draws it.
///
/// The whole mapping from the crate's backend-neutral styles onto this
/// frontend's. A GUI would write its own twenty lines here and share
/// everything else.
pub fn md_line_with_palette(row: bruh_md::Row, palette: &MarkdownPalette) -> OutputRow {
    let mut out = OutputRow::default();
    let mut at = 0;
    for span in row.spans {
        let end = at + span.text.len();
        if let Some(target) = span.link {
            out.links.push(LinkRange {
                range: at..end,
                target,
            });
        }
        out.line
            .spans
            .push(Span::styled(span.text, md_style(span.style, palette)));
        at = end;
    }
    out
}

fn md_style(style: bruh_md::Style, palette: &MarkdownPalette) -> Style {
    let mut out = Style::default();
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    if style.dim {
        out = out.add_modifier(Modifier::DIM);
    }
    if style.strike {
        out = out.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.underline {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if let Some(bruh_md::Color::Syntax(group)) = style.color {
        return palette.syntax.get(group).patch(out);
    }
    if let Some(color) = style.color {
        out = out.fg(match color {
            bruh_md::Color::Red => Color::Red,
            bruh_md::Color::Green => palette.code.map_or(Color::Green, rgb),
            bruh_md::Color::Yellow => Color::Yellow,
            bruh_md::Color::Blue => Color::Blue,
            bruh_md::Color::Magenta => Color::Magenta,
            bruh_md::Color::Cyan => Color::Cyan,
            bruh_md::Color::Grey => Color::DarkGray,
            bruh_md::Color::Syntax(_) => unreachable!("handled above"),
        });
    }
    out
}

/// Append-only conversation chrome, shared by streamed and restored history.
/// Human input, not a provider request, advances the number.
#[derive(Clone, Default)]
pub struct Conversation {
    pub turn: usize,
    /// Who the assistant is, when it is another agent rather than bruh.
    pub speaker: Option<String>,
    assistant_visible: bool,
    /// Section separators may repeat; the numbered heading belongs to the human turn.
    heading_turn: Option<usize>,
    colours: Option<TurnColours>,
    last_background: Option<[u8; 3]>,
}

impl Conversation {
    /// The chrome for another agent's conversation, headed by its name.
    pub fn of(speaker: &str) -> Self {
        Self {
            speaker: Some(speaker.to_string()),
            ..Self::default()
        }
    }

    pub fn seed(&mut self, items: &[pb::Entry], human_turns: usize) {
        self.turn = human_turns.saturating_sub(
            items
                .iter()
                .filter(|item| entry::is_human_input(item))
                .count(),
        );
        self.colours = None;
        self.last_background = None;
        self.heading_turn = None;
        self.break_section();
    }

    fn pin_colours(&mut self, palette: &Palette) -> TurnColours {
        *self.colours.get_or_insert_with(|| TurnColours {
            user: None,
            bruh: pick_background(&palette.turns.bruh, self.turn, self.last_background),
        })
    }

    pub fn bruh_background(&self, palette: &Palette) -> Option<[u8; 3]> {
        self.colours.map_or_else(
            || pick_background(&palette.turns.bruh, self.turn, self.last_background),
            |colours| colours.bruh,
        )
    }

    pub fn start_bruh(&mut self, palette: &Palette) -> Option<[u8; 3]> {
        let colour = self.pin_colours(palette).bruh;
        self.last_background = colour.or(self.last_background);
        colour
    }

    pub fn bruh_lines(
        &mut self,
        lines: Vec<impl Into<OutputRow>>,
        palette: &Palette,
    ) -> Vec<OutputRow> {
        if lines.is_empty() {
            return Vec::new();
        }
        let colour = self.start_bruh(palette);
        lines
            .into_iter()
            .map(|line| background(line, colour))
            .collect()
    }

    pub fn break_section(&mut self) {
        self.assistant_visible = false;
    }

    pub fn assistant_heading(&mut self, palette: &Palette) -> Vec<OutputRow> {
        if self.assistant_visible {
            return Vec::new();
        }
        self.assistant_visible = true;
        if self.heading_turn == Some(self.turn) {
            return self.bruh_lines(vec![Line::default()], palette);
        }
        self.heading_turn = Some(self.turn);
        let name = self
            .speaker
            .as_deref()
            .map_or_else(|| "BRUH".into(), str::to_uppercase);
        let label = if self.turn == 0 {
            name
        } else {
            format!("{name} · {}", self.turn)
        };
        self.bruh_lines(
            vec![
                Line::default(),
                Line::styled(label, dim().add_modifier(Modifier::BOLD)),
            ],
            palette,
        )
    }

    pub fn item_lines(
        &mut self,
        item: &pb::Entry,
        show_reasoning: bool,
        width: usize,
        palette: &Palette,
    ) -> Vec<OutputRow> {
        if let Some(message) = entry::message(item)
            && entry::role(message) == Role::User
            && entry::origin(message) == Some(Origin::Agent)
        {
            self.break_section();
            return agent_message(&message.text, width, &palette.markdown, &palette.agents);
        }
        let mut lines = item_lines_with_palette(item, show_reasoning, width, &palette.markdown);
        match &item.kind {
            Some(Kind::Message(message)) if entry::role(message) == Role::User => {
                let origin = entry::origin(message);
                self.break_section();
                let label = match origin {
                    None => {
                        self.turn += 1;
                        let colours = palette.turns.select(self.turn, self.last_background);
                        self.last_background = colours.user.or(self.last_background);
                        self.colours = Some(colours);
                        format!("YOU · {}", self.turn)
                    }
                    Some(Origin::Runtime) => "RUNTIME".into(),
                    Some(Origin::Compaction) => "CONTEXT".into(),
                    Some(_) => "AGENT".into(),
                };
                let heading = clip_columns(&format!("── {label}"), width);
                if origin.is_none() {
                    let mut panel = Style::default().fg(rgb(palette.status.segment_foreground));
                    if let Some(colour) = self.pin_colours(palette).user {
                        panel = panel.bg(rgb(colour));
                    }
                    for line in lines.iter_mut().skip(1) {
                        line.line.style = panel;
                    }
                    lines.insert(
                        1,
                        Line::styled(heading, panel.fg(USER).add_modifier(Modifier::BOLD)).into(),
                    );
                    lines.push(Line::styled("", panel).into());
                    lines.remove(0); // Background and heading replace the blank separator.
                } else {
                    for line in lines.iter_mut().skip(1) {
                        line.line.style = dim();
                        for span in &mut line.line.spans {
                            span.style = dim();
                        }
                    }
                    lines.insert(1, Line::styled(heading, dim()).into());
                }
            }
            Some(Kind::Message(message)) if !message.text.trim().is_empty() => {
                lines = self.bruh_lines(lines, palette);
                let mut heading = self.assistant_heading(palette);
                heading.append(&mut lines);
                lines = heading;
            }
            Some(Kind::Reasoning(_)) if !lines.is_empty() => {
                lines = self.bruh_lines(lines, palette);
                let mut heading = self.assistant_heading(palette);
                heading.append(&mut lines);
                lines = heading;
            }
            Some(Kind::ToolCall(_) | Kind::ToolResult(_)) => {
                self.break_section();
                lines = self.bruh_lines(lines, palette);
            }
            _ => {}
        }
        lines
    }

    /// Project retained history once, seeded by the complete journal count.
    /// Compaction may have removed earlier human inputs, but not their numbers.
    #[cfg(test)]
    pub fn history_lines(
        &mut self,
        items: &[pb::Entry],
        human_turns: usize,
        show_reasoning: bool,
        width: usize,
        palette: &Palette,
    ) -> Vec<OutputRow> {
        self.history_lines_at(
            items,
            human_turns,
            show_reasoning,
            width,
            palette,
            &Places::default(),
        )
    }

    /// [`Self::history_lines`], with paths shown relative to `places`.
    pub fn history_lines_at(
        &mut self,
        items: &[pb::Entry],
        human_turns: usize,
        show_reasoning: bool,
        width: usize,
        palette: &Palette,
        places: &Places,
    ) -> Vec<OutputRow> {
        self.seed(items, human_turns);
        let mut tools = ToolTranscript::new(places.clone());
        let mut out = Vec::new();
        for item in items {
            if entry::is_tool(item) {
                self.break_section();
                out.extend(self.bruh_lines(tools.push(item, &palette.markdown.syntax), palette));
            } else {
                out.extend(self.item_lines(item, show_reasoning, width, palette));
            }
        }
        out.extend(self.bruh_lines(tools.finish(), palette));
        // A later run is a new visible section, even if history ended in prose.
        self.break_section();
        out
    }
}

#[cfg(test)]
pub fn history_lines(items: &[pb::Entry], show_reasoning: bool, width: usize) -> Vec<OutputRow> {
    Conversation::default().history_lines(items, 0, show_reasoning, width, &Palette::default())
}

pub fn step_usage(
    usage: &pb::StepUsage,
    elapsed: Duration,
    ttft: Option<Duration>,
) -> Line<'static> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled("step", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!(" · {}", crate::tokens::step(usage, elapsed, ttft))),
    ])
    .style(dim())
}

pub fn turn_footer(label: &str, cost: &pb::Cost, tools: usize, elapsed: Duration) -> Line<'static> {
    let mut text = format!(
        "  {label} · {tools} {} · {}",
        if tools == 1 { "tool" } else { "tools" },
        bruh_core::fmt::duration(elapsed),
    );
    if cost.steps > 0 {
        text.push_str(&format!(" · {}", crate::tokens::turn(cost)));
    }
    Line::styled(text, dim())
}

/// Stateful projection of durable tool items into append-only request/response
/// pairs. Live events are first converted to the same `Item`s and fed here, so
/// resume has no second matching or rendering implementation to drift from.
#[derive(Default)]
pub struct ToolTranscript {
    /// Calls without results yet: id, tool, arguments, and when it was seen.
    pending: Vec<(String, String, String, std::time::Instant)>,
    /// What each running script has called so far, by its call ID.
    nested: std::collections::HashMap<String, Vec<LiveCall>>,
    pub(crate) outputs: Vec<std::sync::Arc<crate::outputs::Output>>,
    places: Places,
    /// Tests pin "now" so a running call's timer does not depend on how long
    /// the test itself takes.
    #[cfg(test)]
    now: Option<std::time::Instant>,
}

/// One call a running script made, as far as it has got.
struct LiveCall {
    name: String,
    args: String,
    started: std::time::Instant,
    /// Whether it failed, and how long it took, once it has settled.
    finished: Option<(bool, Option<Duration>)>,
}

/// When `call` started, on this process's clock: from the host's stamp (a
/// wall-clock time, so a call already running when the terminal attached
/// counts from its start), else now, when the terminal first sees it.
fn started_at(call: &pb::ToolCall) -> std::time::Instant {
    let now = std::time::Instant::now();
    let Some(started) = call
        .started_at_ms
        .and_then(|ms| std::time::UNIX_EPOCH.checked_add(Duration::from_millis(ms)))
    else {
        return now;
    };
    let running = std::time::SystemTime::now()
        .duration_since(started)
        .unwrap_or_default();
    now.checked_sub(running).unwrap_or(now)
}

/// Calls of a running script shown under it; earlier ones are counted.
const LIVE_CALLS: usize = 6;

/// Source lines of a running script once it is calling things.
const LIVE_SOURCE_LINES: usize = 3;

impl ToolTranscript {
    pub fn new(places: Places) -> Self {
        ToolTranscript {
            pending: Vec::new(),
            nested: std::collections::HashMap::new(),
            outputs: Vec::new(),
            places,
            #[cfg(test)]
            now: None,
        }
    }

    /// How long a call seen at `started` has been running.
    fn running_time(&self, started: std::time::Instant) -> Duration {
        #[cfg(test)]
        if let Some(now) = self.now {
            return now.saturating_duration_since(started);
        }
        started.elapsed()
    }

    /// Where the session is, as its calls are drawn now.
    pub(crate) fn places(&self) -> &Places {
        &self.places
    }

    /// The session moved. Calls already shown keep the rows they were drawn
    /// with; later ones are shown relative to the new directory.
    pub fn set_places(&mut self, places: Places) {
        self.places = places;
    }

    pub fn push(&mut self, item: &pb::Entry, syntax: &SyntaxPalette) -> Vec<OutputRow> {
        match &item.kind {
            Some(Kind::ToolCall(call)) => {
                self.pending.push((
                    call.id.clone(),
                    call.name.clone(),
                    call.args.clone(),
                    started_at(call),
                ));
                Vec::new()
            }
            Some(Kind::ToolResult(result)) => self.push_result(result, syntax),
            _ => Vec::new(),
        }
    }

    /// A call's result: with its call, the whole exchange; without one, the
    /// result on its own.
    pub fn push_result(
        &mut self,
        result: &pb::ToolResult,
        syntax: &SyntaxPalette,
    ) -> Vec<OutputRow> {
        let id = &result.id;
        let at = self.pending.iter().position(|(call_id, ..)| call_id == id);
        let (name, args) = at.map_or((id.as_str(), ""), |at| {
            let (_, name, args, _) = &self.pending[at];
            (name.as_str(), args.as_str())
        });
        self.outputs.push(output(name, args, result));
        let Some(at) = at else {
            // A result with no call to pair it with. Show it on its own
            // rather than lose it; nothing here is Markdown, so there is no
            // width to lay it out at.
            return result_lines(result, &self.places, syntax)
                .into_iter()
                .map(Into::into)
                .collect();
        };
        let (_, name, args, _) = self.pending.remove(at);
        self.nested.remove(id);
        tool_exchange_lines(&name, &args, result, syntax, &self.places)
    }

    /// Calls still executing, for the TUI's replaceable live region. They are
    /// deliberately not committed to scrollback: completion replaces the
    /// spinner with a durable success/failure mark while keeping parallel
    /// request/result pairs adjacent.
    ///
    /// Each counts up how long it has been running, right after its spinner
    /// where a long command line cannot push it out of view.
    #[cfg(test)]
    pub fn pending_lines(&self, frame: usize, width: usize) -> Vec<Line<'static>> {
        self.pending_lines_within(frame, width, usize::MAX)
    }

    /// [`Self::pending_lines`] in at most `budget` rows where it can be
    /// fitted: a running script gives up its source first (its heading says
    /// how long it is, and Ctrl-R shows it), then its earlier calls, down to
    /// the latest one. What still does not fit is the caller's to crop.
    pub fn pending_lines_within(
        &self,
        frame: usize,
        width: usize,
        budget: usize,
    ) -> Vec<Line<'static>> {
        let mut fitted = self.layout(frame, width, None, LIVE_CALLS);
        if fitted.len() <= budget || !self.pending.iter().any(|(_, name, ..)| name == "script") {
            return fitted;
        }
        fitted = self.layout(frame, width, Some(LIVE_SOURCE_LINES), LIVE_CALLS);
        if fitted.len() <= budget {
            return fitted;
        }
        for calls in (1..=LIVE_CALLS).rev() {
            fitted = self.layout(frame, width, Some(0), calls);
            if fitted.len() <= budget {
                break;
            }
        }
        fitted
    }

    /// Every running call: `source` caps a script's source rows (its usual
    /// excerpt when `None`), `calls` the nested calls listed.
    fn layout(
        &self,
        frame: usize,
        width: usize,
        source: Option<usize>,
        calls: usize,
    ) -> Vec<Line<'static>> {
        self.pending
            .iter()
            .flat_map(|(id, name, args, started)| {
                let mut rows = tool_running(name, args, frame, &self.places);
                let mut line = rows.remove(0);
                if let Some(id) = requested_computer(args) {
                    badge(&mut line, &id);
                }
                running_for(&mut line, self.running_time(*started));
                let mut lines = vec![clip_line(line, width)];
                lines.extend(rows.into_iter().map(|row| clip_line(row, width)));
                if let Some(text) = crate::execution::source_from_args(name, args) {
                    // Once it is calling things, the calls are the news: the
                    // source shrinks to an excerpt (Ctrl-R has all of it).
                    let calling = self.nested.get(id).is_some_and(|calls| !calls.is_empty());
                    let rows = match source {
                        Some(0) => Vec::new(),
                        Some(max) => crate::execution::source_bounded(
                            &text,
                            "typescript",
                            max,
                            &self.places.markdown.syntax,
                        ),
                        None if calling => crate::execution::source_bounded(
                            &text,
                            "typescript",
                            LIVE_SOURCE_LINES,
                            &self.places.markdown.syntax,
                        ),
                        None => crate::execution::source(
                            &text,
                            "typescript",
                            &self.places.markdown.syntax,
                        ),
                    };
                    lines.extend(rows.into_iter().map(|line| clip_line(line, width)));
                    // Its text blocks, one row each, go with the source.
                    if source != Some(0) {
                        lines.extend(
                            crate::execution::text_blocks_from_args(name, args)
                                .into_iter()
                                .map(|line| clip_line(line, width)),
                        );
                    }
                }
                lines.extend(self.live_calls(id, frame, width, calls));
                lines
            })
            .collect()
    }

    /// A running script started or settled one of its calls. Calls of a
    /// script no longer running are not shown.
    pub fn nested(
        &mut self,
        id: &str,
        index: usize,
        name: String,
        args: String,
        // Whether it failed and how long it took, once it has settled.
        finished: Option<(bool, Option<Duration>)>,
    ) {
        if !self.pending.iter().any(|(call_id, ..)| call_id == id) {
            return;
        }
        let calls = self.nested.entry(id.to_owned()).or_default();
        if index >= calls.len() {
            calls.resize_with(index + 1, || LiveCall {
                name: String::new(),
                args: String::new(),
                started: std::time::Instant::now(),
                finished: None,
            });
        }
        let call = &mut calls[index];
        match finished {
            None => {
                *call = LiveCall {
                    name,
                    args,
                    started: std::time::Instant::now(),
                    finished: None,
                };
            }
            Some(finished) => {
                if call.name.is_empty() {
                    call.name = name;
                    call.args = args;
                }
                call.finished = Some(finished);
            }
        }
    }

    /// A running script's calls so far: the latest few, the rest counted.
    fn live_calls(
        &self,
        id: &str,
        frame: usize,
        width: usize,
        listed: usize,
    ) -> Vec<Line<'static>> {
        let Some(calls) = self.nested.get(id).filter(|calls| !calls.is_empty()) else {
            return Vec::new();
        };
        let failed = calls
            .iter()
            .filter(|call| matches!(call.finished, Some((true, _))))
            .count();
        let running = calls.iter().filter(|call| call.finished.is_none()).count();
        let mut heading = vec![Span::styled(
            format!(
                "  ⎿ {} tool call{}",
                calls.len(),
                if calls.len() == 1 { "" } else { "s" }
            ),
            dim(),
        )];
        // Only worth saying when not every call is: one running is the norm.
        if running > 1 {
            heading.push(Span::styled(format!(" · {running} running"), dim()));
        }
        if failed > 0 {
            heading.push(Span::styled(
                format!(" · {failed} failed"),
                Style::default().fg(ERROR),
            ));
        }
        let mut out = vec![Line::from(heading)];
        // As the transcript will show them: a running call is never folded
        // into a run, so it is marked as if it had failed.
        let settled: Vec<bruh_core::tool::ExecutionCall> = calls
            .iter()
            .map(|call| bruh_core::tool::ExecutionCall {
                name: call.name.clone(),
                arguments: call.args.clone(),
                result: String::new(),
                is_error: call.finished.is_none_or(|(is_error, _)| is_error),
                computer: None,
                elapsed_ms: call
                    .finished
                    .and_then(|(_, elapsed)| elapsed)
                    .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                images: 0,
            })
            .collect();
        let runs = call_runs(&settled, &self.places);
        let first = runs.len().saturating_sub(listed.max(1));
        let skip = runs.get(first).map_or(0, |(start, _)| *start);
        if skip > 0 {
            out.push(Line::styled(
                format!(
                    "    … {skip} earlier call{}",
                    if skip == 1 { "" } else { "s" }
                ),
                dim(),
            ));
        }
        for &(start, len) in &runs[first..] {
            let call = &calls[start];
            let lines = match call.finished {
                Some(_) => call_run_lines(&settled[start..start + len], &self.places),
                None => {
                    let glyph = SPINNER[frame % SPINNER.len()];
                    let mut line = tool_line(glyph, TOOL, &call.name, &call.args, &self.places);
                    line.spans.insert(0, Span::raw("  "));
                    running_for(&mut line, self.running_time(call.started));
                    vec![line]
                }
            };
            out.extend(lines.into_iter().map(|line| clip_line(line, width)));
        }
        out
    }

    /// The first call still running: its tool name and arguments.
    pub fn running(&self) -> Option<(String, String)> {
        let (_, name, args, _) = self.pending.first()?;
        Some((name.clone(), args.clone()))
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Whether a running script has called anything yet.
    pub fn calling(&self) -> bool {
        self.nested.values().any(|calls| !calls.is_empty())
    }

    /// Drain requests which never acquired a result.
    pub fn finish(&mut self) -> Vec<Line<'static>> {
        self.nested.clear();
        self.pending
            .drain(..)
            .map(|(_, name, args, _)| tool_stopped(&name, &args, &self.places))
            .collect()
    }
}

/// The outputs `ToolTranscript::push` would keep for `items`, without laying
/// any of them out: history that is not shown still has its outputs.
pub(crate) fn tool_outputs(items: &[pb::Entry]) -> Vec<std::sync::Arc<crate::outputs::Output>> {
    let mut calls: Vec<(&str, &str, &str)> = Vec::new();
    let mut outputs = Vec::new();
    for item in items {
        match &item.kind {
            Some(Kind::ToolCall(call)) => calls.push((&call.id, &call.name, &call.args)),
            Some(Kind::ToolResult(result)) => {
                let id = &result.id;
                let (name, args) = match calls.iter().position(|(call, ..)| call == id) {
                    Some(at) => {
                        let (_, name, args) = calls.remove(at);
                        (name, args)
                    }
                    None => (id.as_str(), ""),
                };
                outputs.push(output(name, args, result));
            }
            _ => {}
        }
    }
    outputs
}

/// What the outputs view (Ctrl-R) and the script detail (Ctrl-O) keep of a
/// finished call.
pub(crate) fn output(
    name: &str,
    args: &str,
    result: &pb::ToolResult,
) -> std::sync::Arc<crate::outputs::Output> {
    std::sync::Arc::new(crate::outputs::Output {
        name: name.to_owned(),
        args: args.to_owned(),
        text: result.output.clone(),
        is_error: result.is_error,
        script: crate::scripts::run(crate::scripts::logged_under(name, &result.id), result),
    })
}

/// A result shown without its call: a script as what it did, anything else
/// as its text.
pub(crate) fn result_lines(
    result: &pb::ToolResult,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let metadata = crate::result::metadata(result);
    if let Some(ToolPresentation::CodeExecution(report)) = crate::result::presentation(result) {
        let effects = crate::result::effects(result);
        return crate::execution::result_with_syntax(&report, &effects, places, syntax);
    }
    let mut out = tool_end(
        result_text(result, &metadata).1,
        result.is_error,
        TOOL_OUTPUT_LINES,
    );
    out.extend(read_range(&metadata));
    out
}

/// One complete request/response pair, used whenever the request was withheld.
pub fn tool_exchange_lines(
    name: &str,
    args: &str,
    result: &pb::ToolResult,
    syntax: &SyntaxPalette,
    places: &Places,
) -> Vec<OutputRow> {
    let presentation = crate::result::presentation(result);
    let metadata = crate::result::metadata(result);
    // Routing prefixes results with the computer they ran on, for the model.
    // The person watching needs it only when that was not this machine, and
    // then in the heading rather than as a line of output.
    let (computer, text) = result_text(result, &metadata);
    let stripped;
    let result = if computer.is_some() {
        let mut copy = result.clone();
        copy.output = text.to_string();
        stripped = copy;
        &stripped
    } else {
        result
    };
    let mut out: Vec<OutputRow> = if let Some(ToolPresentation::Command(command)) = &presentation {
        crate::command::exchange(&tool_name(name, args), command, result, places, syntax)
            .into_iter()
            .map(Into::into)
            .collect()
    } else {
        let mut out: Vec<OutputRow> = match &presentation {
            // A script reads as what it did, not as its source: the
            // source is one key away (Ctrl-O, RFC 0036 § The terminal).
            Some(ToolPresentation::CodeExecution(report)) if name != "tasks" => {
                vec![crate::execution::heading(report, result.is_error).into()]
            }
            _ => tool_finished(name, args, result.is_error, places, syntax)
                .into_iter()
                .map(Into::into)
                .collect(),
        };
        if !matches!(presentation, Some(ToolPresentation::CodeExecution(_)))
            && let Some(source) = crate::execution::source_from_args(name, args)
        {
            out.extend(
                crate::execution::source(&source, "typescript", syntax)
                    .into_iter()
                    .map(OutputRow::from),
            );
            out.extend(
                crate::execution::text_blocks_from_args(name, args)
                    .into_iter()
                    .map(OutputRow::from),
            );
        }
        if name == "agents" {
            out.extend(agent_result(
                &result.output,
                result.is_error,
                &places.markdown,
            ));
        } else {
            out.extend(
                response_lines(name, result, presentation.as_ref(), places, syntax)
                    .into_iter()
                    .map(OutputRow::from),
            );
        }
        out
    };
    if let Some(heading) = out.first_mut() {
        if let Some(id) = computer.filter(|id| *id != "local") {
            badge(&mut heading.line, id);
        }
        if let Some(elapsed) = crate::result::elapsed(result) {
            stamp(&mut heading.line, &bruh_core::fmt::duration(elapsed));
        }
    }
    out.extend(read_range(&metadata).map(OutputRow::from));
    for note in &metadata.notes {
        out.extend(
            note.lines()
                .map(|line| Line::styled(format!("  ⎿ Note: {line}"), dim()).into()),
        );
    }
    out
}

/// UI-only completeness summary; byte endpoints are half-open file offsets.
fn read_range(metadata: &bruh_core::tool::ResultMetadata) -> Option<Line<'static>> {
    let read = metadata.read.as_ref()?;
    let status = if read.truncated {
        "truncated"
    } else {
        "complete selection"
    };
    Some(Line::styled(
        format!(
            "  ⎿ Read {status}: returned bytes {}-{} of selected {}-{} · file {} bytes",
            read.start_byte,
            read.end_byte,
            read.start_byte,
            read.selected_end_byte,
            read.file_bytes,
        ),
        dim(),
    ))
}

/// The computer a result ran on, and its text without the computer.
fn result_text<'a>(
    result: &'a pb::ToolResult,
    metadata: &'a bruh_core::tool::ResultMetadata,
) -> (Option<&'a str>, &'a str) {
    if crate::result::is_text(result) && metadata.is_empty() {
        split_computer(&result.output)
    } else {
        (metadata.computer.as_deref(), &result.output)
    }
}

/// Legacy `[computer: ID]` and the rest, as routing used to write a result.
fn split_computer(text: &str) -> (Option<&str>, &str) {
    text.strip_prefix("[computer: ")
        .and_then(|rest| rest.split_once("]\n"))
        .map_or((None, text), |(id, rest)| (Some(id), rest))
}

/// The computer a call names, when it is not this one.
fn requested_computer(args: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(args).ok()?;
    let id = value.get("computer")?.as_str()?;
    (id != "local").then(|| id.to_string())
}

/// Name a remote computer right after a heading's glyph: `❯ ⌁devbox bash ls`.
/// `12.4s` after a running call's spinner, counting up. Nothing in its first
/// second: most calls are done by then, and a number that flashes past says
/// nothing.
fn running_for(line: &mut Line<'static>, elapsed: std::time::Duration) {
    if elapsed >= std::time::Duration::from_secs(1) {
        stamp(line, &bruh_core::fmt::duration(elapsed));
    }
}

/// How long a call took, right after its glyph: where its running timer
/// stood, in the same format, so finishing swaps the spinner for the glyph
/// and stops the clock without moving anything.
fn stamp(heading: &mut Line<'static>, duration: &str) {
    match after_glyph(heading) {
        Some(at) => heading
            .spans
            .insert(at, Span::styled(format!("{duration} "), dim())),
        None => heading
            .spans
            .push(Span::styled(format!(" · {duration}"), dim())),
    }
}

/// Where a heading's glyph and its space end.
fn after_glyph(heading: &Line<'static>) -> Option<usize> {
    let glyphs = ['❯', '✎', '•', '✘', '⏹', '⇄'];
    let is_glyph = |span: &Span| {
        span.content
            .chars()
            .any(|c| glyphs.contains(&c) || SPINNER.iter().any(|s| s.contains(c)))
    };
    let at = heading.spans.iter().position(is_glyph)?;
    // Some headings put the glyph's trailing space in the glyph span, some in
    // the next one.
    Some(if heading.spans[at].content.ends_with(' ') {
        at + 1
    } else {
        (at + 2).min(heading.spans.len())
    })
}

fn badge(heading: &mut Line<'static>, id: &str) {
    let Some(after) = after_glyph(heading) else {
        return;
    };
    let style = Style::default().fg(Color::Magenta);
    heading
        .spans
        .insert(after, Span::styled(format!("⌁{id} "), style));
}

/// The response half of an exchange whose request is already in scrollback.
/// This is the sole projection used by live and resumed transcripts; tools may
/// replace the bounded literal result with a durable semantic presentation.
#[cfg(test)]
pub fn tool_response_lines(
    name: &str,
    _args: &str,
    result: &pb::ToolResult,
    places: &Places,
) -> Vec<Line<'static>> {
    let presentation = crate::result::presentation(result);
    response_lines(
        name,
        result,
        presentation.as_ref(),
        places,
        &places.markdown.syntax,
    )
}

/// [`tool_response_lines`] with the result's presentation already read.
fn response_lines(
    name: &str,
    result: &pb::ToolResult,
    presentation: Option<&ToolPresentation>,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    if let Some(ToolPresentation::CodeExecution(report)) = presentation {
        let effects = crate::result::effects(result);
        crate::execution::result_with_syntax(report, &effects, places, syntax)
    } else if let Some(ToolPresentation::Diff(presentation)) = presentation {
        let mut out = vec![Line::from(vec![
            Span::styled("  ⎿ ", dim()),
            Span::styled(
                format!("+{}", presentation.added),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!(" -{}", presentation.removed),
                Style::default().fg(Color::Red),
            ),
        ])];
        out.extend(presentation_lines(presentation, syntax));
        out
    } else if name == "script"
        && let Ok(receipt) = serde_json::from_str::<serde_json::Value>(&result.output)
        && let Some(id) = receipt.get("future_id")
    {
        let id = id
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string());
        vec![Line::styled(
            format!("  ⎿ Running as task {id} · collect when ready"),
            dim(),
        )]
    } else {
        tool_end(&result.output, result.is_error, TOOL_OUTPUT_LINES)
    }
}

/// An agents call's immediate acknowledgement, distinct from inbox replies.
pub(crate) fn agent_result(
    text: &str,
    is_error: bool,
    palette: &MarkdownPalette,
) -> Vec<OutputRow> {
    let reply = text;
    if is_error {
        return tool_end(reply.trim(), true, TOOL_OUTPUT_LINES)
            .into_iter()
            .map(Into::into)
            .collect();
    }
    // Acknowledgements hang from the call and are bounded like any result.
    let rows: Vec<OutputRow> = md_lines_with_palette(reply.trim(), 200, palette)
        .into_iter()
        .skip_while(|line| line_text(line).trim().is_empty())
        .collect();
    let total = rows.len();
    let mut out: Vec<OutputRow> = rows
        .into_iter()
        .take(AGENT_REPLY_LINES)
        .enumerate()
        .map(|(i, line)| {
            line.prepend_span(Span::styled(if i == 0 { "  ⎿ " } else { "    " }, dim()))
        })
        .collect();
    if out.is_empty() {
        out.push(Line::styled("  ⎿ (no reply)", dim()).into());
    }
    if total > AGENT_REPLY_LINES {
        out.push(
            Line::styled(
                format!("    … {} more lines", total - AGENT_REPLY_LINES),
                dim(),
            )
            .into(),
        );
    }
    out
}

fn line_text(line: &Line) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// An agent's answer is the point of asking it; it gets more room than a
/// tool's output.
const AGENT_REPLY_LINES: usize = 6;

/// A presentation as a code block: line numbers when the tool knew them, a sign
/// column, syntax colours for the file's language, and a tint across the whole
/// row for each removal and addition. Colours come from the configured scheme's
/// Neovim groups: `LineNr`, `Added`/`Removed`, `DiffAdd`/`DiffDelete`.
///
/// Removals are highlighted as one document and context plus additions as
/// another, so each line is parsed next to its neighbours on its own side of
/// the change rather than beside the line it replaced.
pub(crate) fn presentation_lines(
    presentation: &Diff,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let code = |kind| {
        matches!(
            kind,
            PresentationKind::Context | PresentationKind::Added | PresentationKind::Removed
        )
    };
    let side = |kind| (kind == PresentationKind::Removed) as usize;
    let mut sources = [Vec::new(), Vec::new()];
    for line in presentation.lines.iter().filter(|line| code(line.kind)) {
        let text = line.text.strip_suffix('\r').unwrap_or(&line.text);
        if line.kind == PresentationKind::Context {
            sources[1].push(text);
        }
        sources[side(line.kind)].push(text);
    }
    let coloured = |source: &[&str]| {
        presentation
            .path
            .as_deref()
            .and_then(|path| crate::highlight::lines(path, &source.join("\n"), syntax))
    };
    let coloured = [coloured(&sources[0]), coloured(&sources[1])];
    let mut next = [0, 0];

    let width = presentation
        .lines
        .iter()
        .filter_map(|line| line.line)
        .max()
        .map(|n| n.to_string().len());
    let gutter = |n: Option<usize>| match (width, n) {
        (Some(width), Some(n)) => format!("{n:>width$} "),
        (Some(width), None) => " ".repeat(width + 1),
        (None, _) => String::new(),
    };

    let mut out = Vec::new();
    let mut hunks = 0;
    for line in &presentation.lines {
        let (sign, sign_style, row) = match line.kind {
            PresentationKind::Hunk => {
                // The first hunk needs no separator; later ones are a gap in
                // the file, which the line numbers already say the size of.
                hunks += 1;
                if hunks > 1 {
                    out.push(Line::styled(format!("  {}⋮", gutter(None)), dim()));
                }
                continue;
            }
            PresentationKind::Summary => {
                out.push(Line::styled(
                    format!("  {}  {}", gutter(None), line.text),
                    dim(),
                ));
                continue;
            }
            PresentationKind::Context => (' ', Style::default(), None),
            PresentationKind::Removed => ('-', syntax.get("Removed"), syntax.get("DiffDelete").bg),
            PresentationKind::Added => ('+', syntax.get("Added"), syntax.get("DiffAdd").bg),
        };
        // A changed row's number takes its sign's colour: `LineNr` is chosen
        // to recede on the plain background and can vanish on the tint.
        let number = if row.is_some() {
            sign_style
        } else {
            syntax.get("LineNr")
        };
        let mut spans = vec![
            Span::styled(format!("  {}", gutter(line.line)), number),
            Span::styled(format!("{sign} "), sign_style),
        ];
        let at = side(line.kind);
        let text = line.text.strip_suffix('\r').unwrap_or(&line.text);
        let body = coloured[at]
            .as_ref()
            .and_then(|lines| lines.get(next[at]).cloned())
            .unwrap_or_else(|| vec![Span::raw(text.to_string())]);
        next[at] += 1;
        // Context is in both documents; drawn from the new one, it still has
        // to be stepped past in the old.
        if line.kind == PresentationKind::Context {
            next[1] += 1;
        }
        spans.extend(expand_tabs(body));
        let mut shown = Line::from(spans);
        if let Some(bg) = row {
            shown.style = shown.style.bg(bg);
        }
        out.push(shown);
    }
    out
}

/// A tab is drawn as spaces to the next multiple of four, counted from the
/// start of the code: handed to the terminal raw it has no width at all.
pub(crate) fn expand_tabs(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut column = 0;
    spans
        .into_iter()
        .map(|span| {
            if !span.content.contains('\t') {
                column += span.content.width();
                return span;
            }
            let mut text = String::new();
            for c in span.content.chars() {
                if c == '\t' {
                    let spaces = 4 - column % 4;
                    text.extend(std::iter::repeat_n(' ', spaces));
                    column += spaces;
                } else {
                    text.push(c);
                    column += c.to_string().width();
                }
            }
            Span::styled(text, span.style)
        })
        .collect()
}

/// A tool call, printed with its result underneath it.
///
/// Nothing here identifies which call it is, because nothing needs to. A call
/// and its output reach scrollback together, once both exist, so the pair is
/// adjacent and there is no ambiguity for a number to resolve.
pub fn tool_start(name: &str, args: &str) -> Line<'static> {
    tool_line(SPINNER[0], TOOL, name, args, &Places::default())
}

pub(crate) const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// A running call's heading and the rows of its command under it, drawn as
/// they will be when it finishes.
fn tool_running(name: &str, args: &str, frame: usize, places: &Places) -> Vec<Line<'static>> {
    let glyph = SPINNER[frame % SPINNER.len()];
    tool_rows(glyph, TOOL, name, args, places, &places.markdown.syntax)
}

fn tool_finished(
    name: &str,
    args: &str,
    is_error: bool,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    if is_error {
        tool_rows("✘", ERROR, name, args, places, syntax)
    } else {
        tool_rows(settled_glyph(name), TOOL, name, args, places, syntax)
    }
}

/// The settled glyph identifies the action, as opposed to the lifecycle
/// spinner. These mirror oh-my-pi's compact Unicode tool signatures.
fn settled_glyph(name: &str) -> &'static str {
    match name {
        "bash" => "❯",
        "edit" | "write" => "✎",
        "agents" => "⇄",
        _ => "•",
    }
}

/// The audit's marker for a call still running when its script ended.
pub(crate) const UNSETTLED: &str = "[uncertain:";

/// One operation a script performed, drawn as the transcript draws a call —
/// the same glyph, duration, computer and argument summary — one level in.
/// A failure keeps its first lines under it even when the script caught it.
pub(crate) fn nested_call_lines(
    call: &bruh_core::tool::ExecutionCall,
    places: &Places,
) -> Vec<Line<'static>> {
    let unsettled = call.is_error && call.result.starts_with(UNSETTLED);
    let (glyph, colour) = match (call.is_error, unsettled) {
        (_, true) => ("⏹", ERROR),
        (true, false) => ("✘", ERROR),
        (false, _) => (settled_glyph(&call.name), TOOL),
    };
    let mut line = tool_line(glyph, colour, &call.name, &call.arguments, places);
    line.spans.insert(0, Span::raw("  "));
    if let Some(id) = call.computer.as_deref().filter(|id| *id != "local") {
        badge(&mut line, id);
    }
    // Under a millisecond is instant: "0ms" on every read is noise.
    if let Some(ms) = call.elapsed_ms.filter(|ms| *ms > 0) {
        stamp(
            &mut line,
            &bruh_core::fmt::duration(Duration::from_millis(ms)),
        );
    }
    let mut out = vec![line];
    if unsettled {
        out.push(Line::styled(
            "      did not finish before the script ended",
            dim(),
        ));
    } else if call.is_error {
        let text = failure_text(&call.result);
        let lines: Vec<&str> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        for line in lines.iter().take(NESTED_ERROR_LINES) {
            out.push(Line::styled(
                format!("      {line}"),
                Style::default().fg(ERROR),
            ));
        }
        if lines.len() > NESTED_ERROR_LINES {
            out.push(Line::styled(
                format!("      … {} more lines", lines.len() - NESTED_ERROR_LINES),
                dim(),
            ));
        }
    }
    out
}

const NESTED_ERROR_LINES: usize = 2;

/// Consecutive calls that read the same on screen and all succeeded, as
/// `(first index, how many)`: twenty reads of one file are one row.
pub(crate) fn call_runs(
    calls: &[bruh_core::tool::ExecutionCall],
    places: &Places,
) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut previous: Option<String> = None;
    for (index, call) in calls.iter().enumerate() {
        let key = (!call.is_error)
            .then(|| tool_line("", TOOL, &call.name, &call.arguments, places).to_string());
        match runs.last_mut() {
            Some(run) if key.is_some() && key == previous => run.1 += 1,
            _ => runs.push((index, 1)),
        }
        previous = key;
    }
    runs
}

/// One run's rows: its first call, with how many there were and how long
/// they took together.
pub(crate) fn call_run_lines(
    run: &[bruh_core::tool::ExecutionCall],
    places: &Places,
) -> Vec<Line<'static>> {
    let [first, rest @ ..] = run else {
        return Vec::new();
    };
    if rest.is_empty() {
        return nested_call_lines(first, places);
    }
    let mut call = first.clone();
    call.elapsed_ms = run.iter().map(|call| call.elapsed_ms).sum();
    let mut lines = nested_call_lines(&call, places);
    lines[0]
        .spans
        .push(Span::styled(format!(" ×{}", run.len()), dim()));
    lines
}

/// A failure's message. Traces recorded before failures were thrown hold the
/// whole `{text, is_error}` envelope.
pub(crate) fn failure_text(result: &str) -> String {
    serde_json::from_str::<serde_json::Value>(result)
        .ok()
        .and_then(|value| {
            value
                .get("text")
                .and_then(|text| text.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| result.to_owned())
}

fn tool_stopped(name: &str, args: &str, places: &Places) -> Line<'static> {
    tool_line("⏹", ERROR, name, args, places)
}

/// A call's heading, with a multi-line shell command's later lines as rows
/// under it.
fn tool_rows(
    glyph: &str,
    colour: Color,
    name: &str,
    args: &str,
    places: &Places,
    syntax: &SyntaxPalette,
) -> Vec<Line<'static>> {
    let Some(command) = shell_command(name, args, places) else {
        return vec![tool_line(glyph, colour, name, args, places)];
    };
    let (shown, rows) = crate::command::command_rows(&command, syntax);
    let mut spans = vec![
        Span::styled(format!("  {glyph} "), Style::default().fg(colour)),
        Span::styled(tool_name(name, args), dim()),
        Span::raw(" "),
    ];
    spans.extend(shown);
    let mut out = vec![Line::from(spans)];
    out.extend(rows);
    out
}

/// A call's heading on one row.
fn tool_line(glyph: &str, colour: Color, name: &str, args: &str, places: &Places) -> Line<'static> {
    let mut spans = vec![Span::styled(
        format!("  {glyph} "),
        Style::default().fg(colour),
    )];
    // The transcript keeps a command line for calls of its own session; only
    // an agents call reads better as who it reaches.
    if let Some(command) = shell_command(name, args, places) {
        spans.extend([Span::styled(tool_name(name, args), dim()), Span::raw(" ")]);
        spans.extend(crate::command::command_inline(
            &command,
            &places.markdown.syntax,
        ));
        return Line::from(spans);
    }
    match (name == "agents")
        .then(|| agent_call(args, &places.agents))
        .flatten()
    {
        Some(call) => spans.extend(call),
        None => {
            spans.push(Span::styled(tool_name(name, args), dim()));
            let summary = summarize(name, args, places);
            if !summary.is_empty() {
                spans.extend([Span::raw(" "), Span::styled(summary, dim())]);
            }
        }
    }
    Line::from(spans)
}

/// A call as its heading says it, without the glyph: what the transcript and
/// the agents strip both show for a call in flight.
pub(crate) fn tool_heading(name: &str, args: &str, places: &Places) -> Line<'static> {
    if name == "agents"
        && let Some(spans) = agent_call(args, &places.agents)
    {
        return Line::from(spans);
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(args) {
        if name == "bash"
            && let Some(command) = v.get("command").and_then(|c| c.as_str())
            && let Some(spans) = crate::command::intent(&bruh_shell::describe(command), places)
        {
            return Line::from(spans);
        }
        if name == "read"
            && let Some(path) = v.get("path").and_then(|p| p.as_str())
        {
            return Line::from(vec![
                Span::styled("Read ", Style::default().fg(TOOL)),
                Span::raw(path.to_string()),
            ]);
        }
    }
    Line::from(vec![
        Span::styled(tool_name(name, args), dim()),
        Span::raw(" "),
        Span::styled(summarize(name, args, places), dim()),
    ])
}

/// `→ explorer  find every caller…`, `+ explorer · luna  count…`: an agents
/// call by who it reaches, in that agent's colour.
fn agent_call(args: &str, palette: &AgentPalette) -> Option<Vec<Span<'static>>> {
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    let text = |key: &str| v.get(key).and_then(|x| x.as_str()).map(str::to_owned);
    let action = text("action")?;
    let who = |name: String| Span::styled(name.clone(), palette.style(&name));
    let quiet = |s: String| Span::styled(s, dim());
    let gist = |s: String| Span::styled(format!("  {}", clip(s.trim(), 90)), dim());
    let mut spans = Vec::new();
    match action.as_str() {
        "create" => {
            spans.push(quiet("new ".into()));
            spans.push(who(text("name")?));
            if let Some(model) = text("model") {
                spans.push(quiet(format!(" · {model}")));
            }
            if let Some(tools) = v.get("tools").and_then(|t| t.as_array()) {
                let tools: Vec<_> = tools.iter().filter_map(|t| t.as_str()).collect();
                spans.push(quiet(format!(" · {}", tools.join(", "))));
            }
            if let Some(task) = text("task") {
                spans.push(gist(task));
            }
        }
        "send" => {
            spans.push(quiet("→ ".into()));
            spans.push(who(text("to")?));
            if let Some(message) = text("message") {
                spans.push(gist(message));
            }
        }
        "stop" | "delete" => {
            spans.push(quiet(format!("{action} ")));
            spans.push(who(text("name")?));
        }
        "list" => spans.push(quiet("list agents".into())),
        _ => return None,
    }
    Some(spans)
}

/// A message another agent sent, headed by who sent it and whether it waits
/// for an answer, its body rendered as the Markdown a model writes.
pub fn agent_parts<'a>(
    text: &'a str,
    width: usize,
    agents: &AgentPalette,
) -> (Line<'static>, Span<'static>, &'a str) {
    let (from, kind, body) = match crate::agents::header(text) {
        Some(header) => {
            let kind = match header.request {
                Some(id) => format!("REQUEST #{id}"),
                None if header.reply => "REPLY".into(),
                None => "NOTE".into(),
            };
            (header.from, format!(" · {kind}"), header.body)
        }
        None => ("AGENT", String::new(), text),
    };
    let width = width.max(1);
    let colour = agents.colour(from);
    let chrome = dim().fg(colour);
    let header = clip_line(
        Line::from(vec![
            Span::styled("── ", chrome),
            Span::styled(from.to_string(), agents.style(from)),
            Span::styled(kind, dim()),
        ]),
        width,
    );
    // Keep a readable column on wide terminals; shrink only the decorative
    // gutter on tiny ones. Do not trim the body: indentation is Markdown.
    let gutter = match width {
        1 | 2 => "",
        3 => "│",
        4 => "│ ",
        5 => " │ ",
        _ => "  │ ",
    };
    (header, Span::styled(gutter, chrome), body)
}

fn agent_message(
    text: &str,
    width: usize,
    palette: &MarkdownPalette,
    agents: &AgentPalette,
) -> Vec<OutputRow> {
    let (header, gutter, body) = agent_parts(text, width, agents);
    let mut out = vec![Line::default().into(), OutputRow::from(header)];
    let content_width = width.max(1).saturating_sub(gutter.width()).min(100);
    let body = md_lines_with_palette(body, content_width, palette);
    let start = body
        .iter()
        .position(|line| {
            line.spans
                .iter()
                .any(|span| !span.content.trim().is_empty())
        })
        .unwrap_or(body.len());
    for line in body.into_iter().skip(start) {
        out.push(line.prepend_span(gutter.clone()));
    }
    out
}

fn with_duration(mut line: Line<'static>, elapsed: Option<Duration>) -> Line<'static> {
    if let Some(elapsed) = elapsed {
        line.spans.push(Span::styled(
            format!(" · {}", bruh_core::fmt::duration(elapsed)),
            dim(),
        ));
    }
    line
}

/// A background task reaching its end, announced without a turn asking.
///
/// Marked differently from a tool call — `⇣` rather than `●` — because it did
/// not happen because the model just asked for it, and reading it as part of
/// the current exchange would be wrong.
pub fn task_end(
    id: u64,
    tool: &str,
    state: pb::TaskStateKind,
    is_error: bool,
    elapsed: Option<Duration>,
) -> Line<'static> {
    let colour = if is_error { ERROR } else { TOOL };
    let state = task_state_word(state);
    with_duration(
        Line::from(vec![
            Span::styled("  ⇣ ", Style::default().fg(colour)),
            Span::styled(format!("task {id} "), dim().add_modifier(Modifier::BOLD)),
            Span::styled(format!("{tool} {state}"), dim()),
        ]),
        elapsed,
    )
}

/// `finished`, `cancelled`: a background task's state in a line about it.
pub fn task_state_word(state: pb::TaskStateKind) -> &'static str {
    match state {
        pb::TaskStateKind::Queued => "queued",
        pb::TaskStateKind::Running => "running",
        pb::TaskStateKind::Finished => "finished",
        pb::TaskStateKind::Cancelled => "cancelled",
        _ => "failed",
    }
}

pub fn task_report_ready() -> Line<'static> {
    note("  ⎿ Code execution report ready · collect the task to view return, logs and activity")
}

/// A tool's output, written directly beneath the call it answers.
pub fn tool_end(output: &str, is_error: bool, max_lines: usize) -> Vec<Line<'static>> {
    let style = if is_error {
        Style::default().fg(ERROR)
    } else {
        dim()
    };
    // Only what is shown is made displayable: an output can be megabytes,
    // and its rows are a few dozen columns of its first few lines.
    let output = crate::input::normalize_newlines(output);
    let total = output.lines().count();
    let mut clipped = false;
    let mut out: Vec<Line<'static>> = output
        .lines()
        .take(max_lines)
        .enumerate()
        .map(|(i, l)| {
            let prefix = if i == 0 { "  ⎿ " } else { "    " };
            let l = display_input(display_prefix(l, TOOL_OUTPUT_COLUMNS));
            clipped |= l.width() > TOOL_OUTPUT_COLUMNS;
            let preview = clip_columns(&l, TOOL_OUTPUT_COLUMNS);
            Line::styled(format!("{prefix}{preview}"), style)
        })
        .collect();
    if out.is_empty() {
        out.push(Line::styled("  ⎿ (no output)", style));
    }
    if total > max_lines {
        out.push(Line::styled(
            format!("    … {} more lines", total - max_lines),
            style,
        ));
    }
    if clipped {
        out.push(Line::styled(
            "    … long lines clipped · Ctrl-R for full output",
            style,
        ));
    }
    out
}

/// The start of `line` that decides how its first `columns` columns display,
/// and whether there are more. `display_input` turns every grapheme into at
/// least one column, so one grapheme past `columns` is always enough.
fn display_prefix(line: &str, columns: usize) -> &str {
    match line.grapheme_indices(true).nth(columns + 1) {
        Some((end, _)) => &line[..end],
        None => line,
    }
}

/// A dim aside: something happened that is not an error and not the model
/// talking.
pub fn note(msg: &str) -> Line<'static> {
    Line::styled(msg.to_string(), dim())
}

/// An accepted hook result has its own chat row, never dim assistant prose.
pub fn stop_evaluated(
    source: &str,
    outcome: Option<pb::StopOutcomeKind>,
    message: &str,
) -> Vec<Line<'static>> {
    use pb::StopOutcomeKind;
    let (symbol, color) = match outcome {
        Some(StopOutcomeKind::Completed) => ("✓", Color::Green),
        Some(StopOutcomeKind::Continued) => ("↻", Color::Cyan),
        Some(StopOutcomeKind::Paused) => ("Ⅱ", Color::Yellow),
        _ => ("!", ERROR),
    };
    let source = display_input(source).replace('\n', " ");
    let message = display_input(message);
    let mut rows = vec![Line::default()];
    let mut lines = message.lines();
    let first = lines.next().unwrap_or_default();
    for (index, text) in std::iter::once(first).chain(lines).enumerate() {
        rows.push(Line::from(vec![
            Span::styled(
                if index == 0 {
                    format!("{symbol} {source} check: ")
                } else {
                    "  ".into()
                },
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(text.to_owned()),
        ]));
    }
    rows
}

pub fn error(msg: &str) -> Line<'static> {
    Line::styled(format!("error: {msg}"), Style::default().fg(ERROR))
}

/// `daemon` is the socket of the daemon the terminal is attached through;
/// `None` when the conversation runs in this process.
pub fn startup(
    model: &str,
    cwd: &Path,
    daemon: Option<&Path>,
    session: Option<&Path>,
    paths: &[std::path::PathBuf],
    home: Option<&Path>,
) -> Vec<Line<'static>> {
    let border = Style::default().fg(USER);
    let row = |label: &str, value: String| {
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled(format!("{label:14}"), dim()),
            Span::raw(value),
        ])
    };
    let mut rows = vec![
        Line::default(),
        Line::from(vec![
            Span::styled("╭─ ", border),
            Span::styled("bruh", border.add_modifier(Modifier::BOLD)),
            Span::styled(format!(" v{}", env!("CARGO_PKG_VERSION")), dim()),
        ]),
        row("model", model.to_string()),
        row("directory", pwd(cwd, home)),
        // Where the conversation is hosted: always behind `BruhService`, by a
        // daemon or by this process (RFC 0037).
        row(
            "host",
            daemon.map_or_else(
                || "embedded (this process)".to_string(),
                |socket| format!("daemon unix:{}", socket.display()),
            ),
        ),
    ];
    if let Some(path) = session {
        rows.push(row("session", pwd(path, home)));
    }
    for (index, path) in paths.iter().enumerate() {
        rows.push(row(
            if index == 0 { "instructions" } else { "" },
            pwd(path, home),
        ));
    }
    rows.push(Line::from(vec![
        Span::styled("╰─ ", border),
        Span::styled(":help for commands · Ctrl-D to quit", dim()),
    ]));
    rows.push(Line::default());
    rows
}

/// Context loaded before the first turn, shown once in startup scrollback.
pub fn context_files(paths: &[std::path::PathBuf], home: Option<&Path>) -> Vec<Line<'static>> {
    paths
        .iter()
        .map(|path| {
            Line::from(vec![
                Span::styled("context  ", dim()),
                Span::styled(pwd(path, home), dim()),
            ])
        })
        .collect()
}

/// A plugin's state as the status bar reads it: one a newer host names and
/// this terminal does not know reads as working.
fn plugin_state(status: &pb::PluginStatusInfo) -> pb::PluginStateKind {
    match status.state.as_known() {
        Some(
            known @ (pb::PluginStateKind::Completed
            | pb::PluginStateKind::Blocked
            | pb::PluginStateKind::Paused
            | pb::PluginStateKind::Failed),
        ) => known,
        _ => pb::PluginStateKind::Working,
    }
}

/// `working`, `paused`: a plugin's state in the status bar.
fn plugin_state_name(state: pb::PluginStateKind) -> &'static str {
    match state {
        pb::PluginStateKind::Completed => "completed",
        pb::PluginStateKind::Blocked => "blocked",
        pb::PluginStateKind::Paused => "paused",
        pb::PluginStateKind::Failed => "failed",
        _ => "working",
    }
}

/// What the status bar says of the plugins (`goal working`), empty without
/// any, and its colour.
pub fn plugin_label(plugins: &[pb::PluginStatusInfo], phase: Phase) -> (String, Color) {
    let label = plugins
        .iter()
        .map(|status| {
            let label = display_input(&status.label).replace('\n', " ");
            let state = plugin_state(status);
            let state = if state == pb::PluginStateKind::Working && phase == Phase::CheckingStop {
                "checking"
            } else {
                plugin_state_name(state)
            };
            format!("{label} {state}")
        })
        .collect::<Vec<_>>()
        .join(" · ");
    let color = if plugins
        .iter()
        .any(|s| plugin_state(s) == pb::PluginStateKind::Failed)
    {
        ERROR
    } else if plugins.iter().any(|s| {
        matches!(
            plugin_state(s),
            pb::PluginStateKind::Paused | pb::PluginStateKind::Blocked
        )
    }) {
        Color::Yellow
    } else if plugins
        .iter()
        .any(|s| plugin_state(s) == pb::PluginStateKind::Working)
    {
        Color::Cyan
    } else {
        Color::Green
    };
    (label, color)
}

/// Frontend activity alongside the core's phase and token accounting.
#[derive(Default)]
pub struct Activity {
    pub tasks: Tally,
    pub tools: (usize, usize),
    /// The agents segment, already coloured; empty without agents.
    pub agents: Vec<Span<'static>>,
    /// What the root's plugins report, as its command catalog carries it.
    pub plugins: Vec<pb::PluginStatusInfo>,
}

/// A full-width Powerline status bar.
///
/// State owns the left edge, like an editor mode. Provider/model and effort are
/// adjacent segments; session counters and live output levels sit at the right
/// edge. `window` is the model's context size when we know it. We usually do not, and a raw `62k`
/// beats a fabricated percentage.
#[cfg(test)]
pub fn status(
    s: &Status,
    tasks: Tally,
    tools: (usize, usize),
    pwd: &str,
    width: usize,
) -> Line<'static> {
    status_with_palette(
        s,
        Activity {
            tasks,
            tools,
            agents: Vec::new(),
            plugins: Vec::new(),
        },
        pwd,
        width,
        &Palette::default(),
    )
}

#[cfg(test)]
pub fn status_with_palette(
    s: &Status,
    activity: Activity,
    pwd: &str,
    width: usize,
    palette: &Palette,
) -> Line<'static> {
    status_with_context(s, activity, pwd, width, palette, true, false)
}

/// The state segment while an attached terminal has no connection: whatever
/// the phase was last seen to be, nothing here is current.
const OFFLINE: StateStylePalette = StateStylePalette {
    background: [247, 118, 142],
    foreground: [26, 27, 38],
};

pub(crate) fn status_with_context(
    s: &Status,
    activity: Activity,
    pwd: &str,
    width: usize,
    palette: &Palette,
    context_known: bool,
    offline: bool,
) -> Line<'static> {
    let Activity {
        tasks,
        tools,
        agents,
        plugins,
    } = activity;
    let agents_text: String = agents.iter().map(|span| span.content.as_ref()).collect();
    let ctx = if context_known {
        match (s.window, s.fill()) {
            (Some(w), Some(pct)) => format!("{}/{} {pct}%", abbrev(s.context), abbrev(w)),
            _ => abbrev(s.context),
        }
    } else {
        "?".into()
    };
    let tokens = format!("{}↑|{}↓", abbrev(s.input), abbrev(s.output));
    let (phase, provider, model, effort) = (s.phase, s.provider.label(), &s.model, &s.effort);
    // Keep progress out of the state segment so switching phases never moves
    // the provider and model beside it. Offline is as wide as every phase.
    let (state, state_palette) = if offline {
        (" OFFLINE ".to_string(), OFFLINE)
    } else {
        (phase_label(phase), phase_palette(phase, &palette.state))
    };

    let state_bg = rgb(state_palette.background);
    let model_bg = rgb(palette.status.model_background);
    let effort_bg = rgb(palette.status.effort_background);
    let bar_bg = rgb(palette.status.background);
    let state_fg = rgb(state_palette.foreground);
    let state_style = Style::default()
        .fg(state_fg)
        .bg(state_bg)
        .add_modifier(Modifier::BOLD);
    let segment_fg = rgb(palette.status.segment_foreground);
    let model_style = Style::default().fg(segment_fg).bg(model_bg);
    let effort_style = Style::default().fg(segment_fg).bg(effort_bg);
    let bar_style = Style::default()
        .fg(rgb(palette.status.foreground))
        .bg(bar_bg);

    let (plugin_label, plugin_color) = plugin_label(&plugins, phase);
    let plugin_style = bar_style.fg(plugin_color).add_modifier(Modifier::BOLD);
    // At very small widths retain the goal state instead of wrapping the bar.
    if !plugin_label.is_empty() && width < state.width() + plugin_label.width() + 3 {
        return Line::styled(clip_columns(&plugin_label, width), plugin_style);
    }
    let mut right = Vec::new();
    if !plugin_label.is_empty() {
        right.push(plugin_label.clone());
    }
    // With calls running together, how many are left is the thing a user is
    // actually waiting on. It lives on the right so it cannot widen the fixed
    // phase segment.
    if let (Phase::RunningTools, (done, total)) = (phase, tools)
        && total > 1
    {
        right.push(format!("tools {done}/{total}"));
    }
    if !agents_text.is_empty() {
        right.push(agents_text.clone());
    }
    if tasks.running > 0 {
        right.push(format!("{} bg", tasks.running));
    }
    if tasks.ready > 0 {
        right.push(format!("{} ready", tasks.ready));
    }
    // Context and the phase survive even at narrow widths. Session totals are
    // next: omit them only when the smallest possible bar would wrap. The path
    // takes the room left between the fixed ends; at ordinary widths it is shown
    // in full.
    let show_tokens = {
        let tail = format!(
            " {} ",
            right
                .iter()
                .chain([&tokens, &ctx])
                .cloned()
                .collect::<Vec<_>>()
                .join(" · ")
        );
        state.width() + 1 + tail.width() <= width
    };
    let without_pwd = format!(
        " {} ",
        right
            .iter()
            .chain(show_tokens.then_some(&tokens))
            .chain(std::iter::once(&ctx))
            .cloned()
            .collect::<Vec<_>>()
            .join(" · ")
    );
    let model_reserve = format!(" {provider}/{model} ").width() + 1;
    let pwd_room =
        width.saturating_sub(state.width() + 1 + model_reserve + without_pwd.width() + 3);
    if pwd_room > 0 {
        right.push(clip_columns(pwd, pwd_room));
    }
    if show_tokens {
        right.push(tokens);
    }
    right.push(ctx);
    if !plugin_label.is_empty() {
        while right.len() > 1 && state.width() + 3 + right.join(" · ").width() > width {
            right.pop();
        }
    }
    let badge_bytes = if plugin_label.is_empty() {
        0
    } else {
        1 + right[0].len()
    };
    let right = format!(" {} ", right.join(" · "));

    let mut segments = vec![
        (state, state_style, state_bg),
        (format!(" {provider}/{model} "), model_style, model_bg),
        (format!(" {effort} "), effort_style, effort_bg),
    ];
    let occupied = |segments: &[(String, Style, Color)]| {
        segments.iter().map(|(s, _, _)| s.width()).sum::<usize>() + segments.len() + right.width()
    };

    // Narrow windows degrade from the least important middle segment inward.
    // State and live output stay visible; effort goes first, then the model is
    // clipped, then omitted only if even an ellipsis would crowd out the ends.
    if occupied(&segments) > width {
        segments.pop();
    }
    if occupied(&segments) > width {
        let fixed = segments[0].0.width() + segments.len() + right.width();
        let room = width.saturating_sub(fixed);
        if room >= 3 {
            segments[1].0 = format!(
                " {} ",
                clip_columns(&format!("{provider}/{model}"), room - 2)
            );
        } else {
            segments.pop();
        }
    }

    let left_width = segments.iter().map(|(s, _, _)| s.width()).sum::<usize>() + segments.len();
    let fill = width.saturating_sub(left_width + right.width());
    let mut spans = Vec::new();
    for (i, (text, style, bg)) in segments.iter().enumerate() {
        spans.push(Span::styled(text.clone(), *style));
        let next = segments.get(i + 1).map_or(bar_bg, |(_, _, bg)| *bg);
        spans.push(Span::styled("", Style::default().fg(*bg).bg(next)));
    }
    spans.push(Span::styled(" ".repeat(fill), bar_style));
    if badge_bytes > 0 {
        spans.push(Span::styled(right[..badge_bytes].to_owned(), plugin_style));
    }
    let rest = &right[badge_bytes..];
    // Agents keep their own colours on the bar's background.
    match (!agents_text.is_empty())
        .then(|| rest.find(&agents_text))
        .flatten()
    {
        Some(at) => {
            spans.push(Span::styled(rest[..at].to_owned(), bar_style));
            spans.extend(agents.into_iter().map(|span| {
                let style = bar_style.patch(span.style);
                Span::styled(span.content, style)
            }));
            spans.push(Span::styled(
                rest[at + agents_text.len()..].to_owned(),
                bar_style,
            ));
        }
        None => spans.push(Span::styled(rest.to_owned(), bar_style)),
    }
    Line::from(spans)
}

/// Format a working directory for the status bar, abbreviating the user's home.
pub fn pwd(cwd: &Path, home: Option<&Path>) -> String {
    let Some(relative) = home.and_then(|home| cwd.strip_prefix(home).ok()) else {
        return cwd.display().to_string();
    };
    if relative.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", relative.display())
    }
}

/// Vim's command/message line, directly below the status bar. It is deliberately
/// empty most of the time; commands temporarily replace messages while they are
/// being edited.
pub fn command_line(command: Option<&str>, message: Option<&str>) -> Line<'static> {
    match command {
        Some(command) => Line::from(display_input(command)),
        None => message.map_or_else(Line::default, note),
    }
}

/// Wrap any finished line before it enters append-only scrollback.
///
/// Streaming prose normally arrives through an already-wrapped path, but some
/// providers can return an item without deltas and every other kind of output —
/// user echoes, notes, errors, tool summaries — can be wider than the terminal
/// too. Ratatui clips an unwrapped `Paragraph`, so this is the last line of
/// defence against silently losing the right-hand side.
pub fn wrap_line(line: Line<'static>, width: usize) -> Vec<Line<'static>> {
    wrap_row(line.into(), width)
        .into_iter()
        .map(|row| row.line)
        .collect()
}

pub fn wrap_row(line: OutputRow, width: usize) -> Vec<OutputRow> {
    WrappedRows::new(&line, width, 0)
        .map(|(row, _)| row)
        .collect()
}

/// One layout shared by pending writes and ledger replay. The endpoint counts
/// only source bytes: repeated gutters are furniture, not accepted source.
/// Keeping the original line also keeps its gutter after a partially accepted
/// offer, even when the next offer has a different width.
pub(crate) struct WrappedRows<'a> {
    line: &'a OutputRow,
    text: String,
    width: usize,
    from: usize,
    /// Source prefix bytes, and whether continuation repeats it or uses blanks.
    hanging: Option<(usize, bool)>,
    done: bool,
}

impl<'a> WrappedRows<'a> {
    pub(crate) fn new(line: &'a OutputRow, width: usize, from: usize) -> Self {
        let text = line.to_string();
        // These are the frontend's secondary prefixes. Keep body indentation
        // beyond the prefix in source, rather than treating it as more gutter.
        let hanging = if text.starts_with("  │ ") {
            Some(("  │ ".len(), true))
        } else if text.starts_with("  ⎿ ") {
            Some(("  ⎿ ".len(), false))
        } else if text.starts_with("    ") {
            Some((4, true))
        } else if text.starts_with("  ") {
            Some((2, true))
        } else {
            None
        };
        Self {
            line,
            text,
            width: width.max(1),
            from,
            hanging,
            done: false,
        }
    }
}

impl Iterator for WrappedRows<'_> {
    type Item = (OutputRow, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if self.from == 0 && wrap_point(&self.text, self.width) == self.text.len() {
            self.done = true;
            return Some((self.line.clone(), self.text.len()));
        }
        let mut prefix = Vec::new();
        let mut room = self.width;
        if let Some((bytes, repeat)) = self.hanging {
            let gutter = if self.from == 0 || repeat {
                slice_line(&self.line.line, 0, bytes)
            } else {
                let style = slice_line(&self.line.line, 0, bytes)
                    .spans
                    .last()
                    .map_or(Style::default(), |span| span.style);
                Line::from(Span::styled("    ", style))
            };
            self.from = self.from.max(bytes);
            let next_width = self.text[self.from..]
                .graphemes(true)
                .next()
                .map_or(1, UnicodeWidthStr::width)
                .max(1)
                .min(self.width);
            let gutter = shrink_gutter(gutter, self.width - next_width);
            room -= gutter.width();
            prefix = gutter.spans;
        }
        let to = self.from + wrap_point(&self.text[self.from..], room);
        let part = &self.text[self.from..to];
        let shown = if self.hanging.is_some() && part.trim().is_empty() {
            to // A narrow code row must not turn body indentation into nothing.
        } else {
            self.from + part.trim_end().len()
        };
        let row = self
            .line
            .slice(self.from, shown)
            .prepend(Line::from(prefix));
        self.from = to;
        self.done = to == self.text.len();
        Some((row, to))
    }
}

/// Eat the outer margin before the bar, and its trailing blank last. A tiny
/// row still has room for the next body grapheme whenever that grapheme fits.
fn shrink_gutter(gutter: Line<'static>, width: usize) -> Line<'static> {
    if gutter.width() <= width {
        return gutter;
    }
    let text = gutter.to_string();
    let leading = text.bytes().take_while(|byte| *byte == b' ').count();
    if leading == text.len() {
        return slice_line(&gutter, 0, width);
    }
    let rest = &text[leading..];
    if rest.width() <= width {
        return slice_line(&gutter, leading - (width - rest.width()), text.len());
    }
    let bytes: usize = rest.graphemes(true).take(width).map(str::len).sum();
    slice_line(&gutter, leading, leading + bytes)
}

pub(crate) fn slice_line(line: &Line<'static>, from: usize, to: usize) -> Line<'static> {
    let mut spans = Vec::new();
    let mut at = 0;
    for span in &line.spans {
        let end = at + span.content.len();
        let start = from.max(at);
        let stop = to.min(end);
        if start < stop {
            spans.push(Span::styled(
                span.content[start - at..stop - at].to_string(),
                span.style,
            ));
        }
        at = end;
    }
    Line {
        style: line.style,
        alignment: line.alignment,
        spans,
    }
}

pub(crate) fn tool_name(name: &str, args: &str) -> String {
    let sudo = serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .is_some_and(|v| v.get("sudo").and_then(|v| v.as_bool()) == Some(true));
    if name == "bash" && sudo {
        "sudo bash".into()
    } else {
        name.into()
    }
}

/// Tool arguments as one short line. The full JSON is in the session file.
///
/// A shell command that begins by changing into the session's directory is
/// shown without that: it is how a model makes sure, not something it did.
pub(crate) fn summarize(name: &str, args: &str, places: &Places) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(args) else {
        return clip(args, 80);
    };
    if name == "script"
        && let Some(source) = v.get("source").and_then(|s| s.as_str())
    {
        return format!("TypeScript · {} lines", source.lines().count());
    }
    if let Some(command) = shell_command(name, args, places) {
        return crate::command::preview(&command);
    }
    if matches!(name, "panel.set" | "panel.patch")
        && let Some(section) = v.get("title").or_else(|| v.get("id")).and_then(|s| s.as_str())
    {
        return clip(section, 60);
    }
    if name == "tasks"
        && let Some(action) = v.get("action").and_then(|a| a.as_str())
    {
        return match v.get("id") {
            Some(serde_json::Value::String(id)) => format!("{action} {id}"),
            Some(serde_json::Value::Number(id)) => format!("{action} {id}"),
            _ => action.to_string(),
        };
    }
    for key in ["command", "path", "file", "pattern"] {
        if let Some(s) = v.get(key).and_then(|v| v.as_str()) {
            return clip(s, 100);
        }
    }
    match v.as_object() {
        Some(fields) => clip(&bruh_core::fmt::arguments(fields), 100),
        None => clip(args, 80),
    }
}

/// A bash call's command as its heading shows it: without a `cd` into the
/// session's directory, and whole when it moved anywhere else, since a
/// heading has nowhere else to say so.
fn shell_command(name: &str, args: &str, places: &Places) -> Option<String> {
    if name != "bash" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    let command = v.get("command")?.as_str()?;
    let shell = bruh_shell::describe(command);
    Some(match crate::command::summary(&shell, places) {
        (rest, None) => rest,
        (_, Some(_)) => command.to_string(),
    })
}

pub(crate) fn clip(s: &str, n: usize) -> String {
    let s = s.replace('\n', " ");
    if s.chars().count() <= n {
        return s;
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

/// Fit a styled live row after all badges/timers have been added. Preserve
/// graphemes and styles, and make any viewport truncation explicit.
pub(crate) fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let text = line.to_string();
    let clipped = clip_columns(&text, width);
    if clipped == text {
        return line;
    }
    if width == 0 {
        return Line::default().style(line.style);
    }
    let prefix = clipped
        .strip_suffix('…')
        .expect("truncated rows end in an ellipsis");
    let mut out = slice_line(&line, 0, prefix.len());
    let style = out.spans.last().map_or(line.style, |span| span.style);
    out.spans.push(Span::styled("…", style));
    out
}

/// Clip text to display columns, including the ellipsis, without splitting a grapheme.
pub fn clip_columns(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in s.graphemes(true) {
        let columns = grapheme.width();
        if used + columns + 1 > width {
            break;
        }
        out.push_str(grapheme);
        used += columns;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{entries, entry};
    use bruh_core::Item;
    use bruh_core::item::MessageOrigin;
    use bruh_core::tool::Done;

    mod agent_messages;

    /// What was attached to a message (an upload from the browser) is drawn
    /// after its text, one row each, sized as the host reported it.
    #[test]
    fn a_messages_attachments_follow_its_text() {
        let attachment = |name: &str, media_type: &str, size: u64| pb::Attachment {
            name: name.into(),
            media_type: media_type.into(),
            size,
            ..Default::default()
        };
        let message = |text: &str| pb::Entry {
            kind: Some(Kind::Message(Box::new(pb::Message {
                role: pb::message::Role::User.into(),
                text: text.into(),
                attachments: vec![
                    attachment("a.png", "image/png", 3),
                    attachment("notes & plan.txt", "text/plain", 1),
                ],
                ..Default::default()
            }))),
            ..Default::default()
        };
        let rows = |entry: &pb::Entry| -> Vec<String> {
            item_lines(entry, false, 80)
                .iter()
                .map(|row| row.line.to_string().trim_end().to_owned())
                .collect()
        };
        assert_eq!(
            rows(&message("see these")),
            [
                "",
                "> see these",
                "  ",
                "  Attachment: a.png (image/png, 3 bytes)",
                "  Attachment: notes & plan.txt (text/plain, 1 byte)",
            ]
            .map(|row| row.trim_end().to_owned())
        );
        assert_eq!(
            rows(&message("")),
            [
                "",
                "> Attachment: a.png (image/png, 3 bytes)",
                "  Attachment: notes & plan.txt (text/plain, 1 byte)",
            ]
        );
    }

    #[test]
    fn panel_activity_names_the_section_instead_of_dumping_its_blocks() {
        let places = Places::default();
        let set = r#"{"id":"qa","title":"Checks","blocks":[{"type":"text","text":"Ready"}]}"#;
        assert_eq!(summarize("panel.set", set, &places), "Checks");
        assert_eq!(summarize("panel.patch", r#"{"id":"qa"}"#, &places), "qa");
    }

    #[test]
    fn scoped_task_handles_remain_visible_in_requests_and_receipts() {
        let id = "481466ae-69b4-4b04-91be-ce3f962578c0:1";
        let args = serde_json::json!({"action": "collect", "id": id}).to_string();
        assert_eq!(
            summarize("tasks", &args, &Places::default()),
            format!("collect {id}")
        );
        let mut receipt = Done::default();
        receipt.text = serde_json::json!({"future_id": id}).to_string();
        let lines = tool_response_lines(
            "script",
            "{}",
            &crate::result::sent(&receipt),
            &Places::default(),
        );
        assert!(text_of(&lines).contains(&format!("Running as task {id}")));
        // Old journals still display their numeric receipt, without making
        // it an actionable handle in this session's task authority.
        assert_eq!(
            summarize(
                "tasks",
                r#"{"action":"collect","id":1}"#,
                &Places::default()
            ),
            "collect 1"
        );
    }

    #[test]
    fn running_commands_use_the_viewport_after_the_timer_and_computer_badge() {
        let command = "export PATH=$HOME/.bun/bin:$HOME/bin:$HOME/.local/go/bin:$HOME/go/bin:$PATH; sleep 3; k3d cluster delete conformance; k3d cluster create conformance --agents 3";
        let mut tools = ToolTranscript::default();
        tools.push(
            &entry(&Item::ToolCall {
                id: "long".into(),
                name: "bash".into(),
                args: serde_json::json!({"command": command, "computer": "adp-bazel-tilt"})
                    .to_string(),
                opaque: None,
            }),
            &SyntaxPalette::default(),
        );
        tools.run_for(Duration::from_secs(198));
        // A long one-liner runs as a row per command: the environment setup
        // cannot push the commands that matter out of view.
        let rows = tools.pending_lines(0, 240);
        assert_eq!(
            text_of(&rows),
            "  ⠋ 3m18s ⌁adp-bazel-tilt bash export PATH=$HOME/.bun/bin:$HOME/bin:$HOME/.local/go/bin:$HOME/go/bin:$PATH;\n  │ sleep 3;\n  │ k3d cluster delete conformance;\n  │ k3d cluster create conformance --agents 3"
        );
        let wide = rows[0].clone();
        for width in 0..=wide.width() {
            let rows = tools.pending_lines(0, width);
            for row in &rows {
                assert!(row.width() <= width, "{width}: {row:?}");
            }
            assert_eq!(
                rows[0].to_string().ends_with('…'),
                width > 0 && width < wide.width()
            );
        }
        // Resizing back up recovers the command, not an already-cut prefix.
        assert_eq!(tools.pending_lines(0, 240), rows);
    }

    /// A running script shows its text blocks under its source, as the
    /// finished exchange does, and gives them up with the source when the
    /// running block is short of rows.
    #[test]
    fn a_running_script_shows_its_text_block_rows() {
        let mut tools = ToolTranscript::default();
        tools.push(
            &entry(&Item::ToolCall {
                id: "s".into(),
                name: "script".into(),
                args: serde_json::json!({
                    "source": "await write('a.md', T.doc);",
                    "text": {"doc": "# Title\n\nRun `make`.\n"},
                })
                .to_string(),
                opaque: None,
            }),
            &SyntaxPalette::default(),
        );
        let rows = text_of(&tools.pending_lines(0, 120));
        let source = rows.find("await write").expect("the source");
        let doc = rows
            .find("T.doc · 3 lines")
            .unwrap_or_else(|| panic!("{rows}"));
        assert!(source < doc, "{rows}");
        assert!(!rows.contains("# Title"), "{rows}");
        let tight = text_of(&tools.pending_lines_within(0, 120, 1));
        assert!(!tight.contains("T.doc"), "{tight}");
    }

    #[test]
    fn live_command_clipping_preserves_graphemes_and_styles() {
        let prefix = Span::styled("  ⠋ ", Style::default().fg(TOOL));
        let command = Span::styled("bash echo 日本語 e\u{301} 👩‍💻 done", dim());
        let line = Line::from(vec![prefix, command]).style(Style::default().bg(Color::Blue));
        for width in 0..=line.width() {
            let row = clip_line(line.clone(), width);
            assert!(row.width() <= width);
            assert_eq!(row.to_string(), clip_columns(&line.to_string(), width));
            assert_eq!(row.style.bg, Some(Color::Blue));
            if width > 5 {
                assert!(
                    row.spans
                        .last()
                        .unwrap()
                        .style
                        .add_modifier
                        .contains(Modifier::DIM)
                );
            }
        }
    }

    #[test]
    fn a_running_script_short_of_rows_gives_up_its_source_before_its_calls() {
        let mut tools = ToolTranscript::new(Places::default());
        let source = (1..=8)
            .map(|n| format!("const v{n} = {n};"))
            .collect::<Vec<_>>()
            .join("\n");
        tools.push(
            &entry(&Item::ToolCall {
                id: "s".into(),
                name: "script".into(),
                args: serde_json::json!({ "source": source }).to_string(),
                opaque: Default::default(),
            }),
            &SyntaxPalette::default(),
        );
        for index in 0..8 {
            let args = format!(r#"{{"command":"step {index}"}}"#);
            tools.nested("s", index, "bash".into(), args.clone(), None);
            if index < 7 {
                let settled = Some((false, None));
                tools.nested("s", index, "bash".into(), args, settled);
            }
        }
        let text = |budget| -> Vec<String> {
            tools
                .pending_lines_within(0, 100, budget)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        // Room for everything: the excerpt, then the latest calls.
        let roomy = text(20);
        assert!(
            roomy.iter().any(|row| row.contains("1 │ const v1")),
            "{roomy:#?}"
        );
        assert!(
            roomy.iter().any(|row| row == "    … 2 earlier calls"),
            "{roomy:#?}"
        );
        // Short of rows: no source, and as many of the latest calls as fit.
        let tight = text(6);
        assert_eq!(tight.len(), 6, "{tight:#?}");
        assert!(tight[0].contains("script"), "{tight:#?}");
        assert!(
            !tight.iter().any(|row| row.contains("│ const")),
            "{tight:#?}"
        );
        assert_eq!(tight[1], "  ⎿ 8 tool calls");
        assert_eq!(tight[2], "    … 5 earlier calls");
        assert_eq!(tight[5], "    ⠋ bash step 7");
    }

    #[test]
    fn a_running_script_lists_its_calls_as_they_start_and_settle() {
        let mut tools = ToolTranscript::new(Places::default());
        let source = (1..=8)
            .map(|n| format!("const v{n} = {n};"))
            .collect::<Vec<_>>()
            .join("\n");
        tools.push(
            &entry(&Item::ToolCall {
                id: "s".into(),
                name: "script".into(),
                args: serde_json::json!({ "source": source }).to_string(),
                opaque: Default::default(),
            }),
            &SyntaxPalette::default(),
        );
        let text = |tools: &ToolTranscript| -> Vec<String> {
            tools
                .pending_lines(0, 100)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        // Before it calls anything: the source, as before.
        let before = text(&tools);
        assert!(
            before.iter().any(|row| row.contains("8 │ const v8")),
            "{before:#?}"
        );
        assert!(
            !before.iter().any(|row| row.contains("tool call")),
            "{before:#?}"
        );

        let edit = r#"{"path":"a.rs","old":"x","new":"y"}"#;
        tools.nested("s", 0, "edit".into(), edit.into(), None);
        tools.nested(
            "s",
            0,
            "edit".into(),
            edit.into(),
            Some((false, Some(Duration::from_millis(3)))),
        );
        let bash = r#"{"command":"cargo test"}"#;
        tools.nested("s", 1, "bash".into(), bash.into(), None);
        // A call for a script that is not running is ignored.
        tools.nested("other", 0, "bash".into(), bash.into(), None);
        let rows = text(&tools);
        let at = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {rows:#?}"))
        };
        // The source shrinks to an excerpt; the calls follow, settled or running.
        assert!(
            rows.iter().any(|row| row.contains("… 5 more lines")),
            "{rows:#?}"
        );
        assert!(at("3 │ const v3") < at("⎿ 2 tool calls"));
        assert_eq!(rows[at("edit a.rs")], "    ✎ 3ms edit a.rs");
        assert_eq!(rows[at("cargo test")], "    ⠋ bash cargo test");
        assert!(tools.calling());

        // Failures are counted; only the latest calls are listed.
        for index in 2..10 {
            tools.nested(
                "s",
                index,
                "read".into(),
                format!(r#"{{"path":"f{index}"}}"#),
                Some((index == 9, None)),
            );
        }
        let rows = text(&tools);
        assert!(
            rows.iter().any(|row| row == "  ⎿ 10 tool calls · 1 failed"),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row == "    … 4 earlier calls"),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row == "    ✘ read f9"), "{rows:#?}");

        // Its result ends the live view.
        tools.push(
            &entry(&Item::ToolResult {
                id: "s".into(),
                output: "{}".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            }),
            &SyntaxPalette::default(),
        );
        assert!(!tools.calling());
    }

    #[test]
    fn a_running_call_counts_up_after_its_first_second() {
        let mut tools = ToolTranscript::new(Places::default());
        let call = Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args: r#"{"command":"sleep 240; grep -E x /tmp/very/long/log | tail -25","computer":"pr-1"}"#.into(),
            opaque: Default::default(),
        };
        tools.push(&entry(&call), &SyntaxPalette::default());
        let text = |tools: &ToolTranscript| -> String {
            tools.pending_lines(0, 80)[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect()
        };
        assert!(!text(&tools).contains("0ms"), "nothing in the first second");
        tools.run_for(Duration::from_millis(12_400));
        let row = text(&tools);
        assert!(row.starts_with("  ⠋ 12.4s ⌁pr-1 "), "{row}");
        tools.run_for(Duration::from_secs(72));
        assert!(text(&tools).starts_with("  ⠋ 1m12s "), "{}", text(&tools));
    }

    #[test]
    fn a_call_already_running_counts_from_the_hosts_stamp() {
        let mut tools = ToolTranscript::new(Places::default());
        let started = std::time::SystemTime::now() - Duration::from_secs(90);
        let mut call = entry(&Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args: r#"{"command":"sleep 240"}"#.into(),
            opaque: Default::default(),
        });
        let Some(Kind::ToolCall(c)) = &mut call.kind else {
            unreachable!()
        };
        c.started_at_ms = Some(
            started
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
        );
        tools.push(&call, &SyntaxPalette::default());
        let row: String = tools.pending_lines(0, 80)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(row.starts_with("  ⠋ 1m30s "), "{row}");
    }

    #[test]
    fn a_finished_call_stops_its_clock_where_it_was_running() {
        let mut tools = ToolTranscript::new(Places::default());
        let args = r#"{"command":"sleep 3","computer":"pr-1"}"#;
        tools.push(
            &entry(&Item::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                args: args.into(),
                opaque: Default::default(),
            }),
            &SyntaxPalette::default(),
        );
        tools.run_for(Duration::from_millis(3_200));
        let running: String = tools.pending_lines(0, 80)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        let done = tools.push(
            &entry(&Item::ToolResult {
                id: "c1".into(),
                output: "[computer: pr-1]\n".into(),
                is_error: false,
                elapsed: Some(Duration::from_millis(3_200)),
                presentation: None,
                images: vec![],
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
            }),
            &SyntaxPalette::default(),
        );
        let finished: String = done[0].spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(running.starts_with("  ⠋ 3.2s ⌁pr-1 bash"), "{running}");
        assert!(finished.starts_with("  ❯ 3.2s ⌁pr-1 bash"), "{finished}");
        // Only the glyph changed: everything after it is where it was.
        let after_glyph = |row: &str| row.chars().skip(4).collect::<String>();
        assert_eq!(after_glyph(&running), after_glyph(&finished));
    }

    impl ToolTranscript {
        /// Freezes the clock with every pending call exactly `ran` old.
        fn run_for(&mut self, ran: Duration) {
            let now = std::time::Instant::now();
            self.now = Some(now);
            for call in &mut self.pending {
                call.3 = now - ran;
            }
        }
    }

    fn text_of(lines: &[impl std::fmt::Display]) -> String {
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn human_panels_use_full_width_shading_and_literal_editor_wrapping() {
        use ratatui::{
            buffer::Buffer,
            layout::Rect,
            widgets::{Paragraph, Widget},
        };
        let palette = Palette::default();
        let mut conversation = Conversation::default();
        let text = "  one\n\t界e\u{301}\n\u{1b}[31m\n";
        for width in [12, 24, 80] {
            let lines = conversation.item_lines(&entry(&Item::user(text)), false, width, &palette);
            assert!(lines[0].to_string().contains("YOU"));
            let body = item_lines(&entry(&Item::user(text)), false, width);
            for (shown, expected) in lines[1..lines.len() - 1].iter().zip(&body[1..]) {
                assert_eq!(
                    shown.to_string().trim_end(),
                    expected.to_string().trim_end()
                );
            }
            assert!(text_of(&lines).contains("␛[31m"));
            for line in &lines {
                assert!(line.width() <= width);
                let area = Rect::new(0, 0, width as u16, 1);
                let mut buffer = Buffer::empty(area);
                Paragraph::new(line.line.clone())
                    .style(line.style)
                    .render(area, &mut buffer);
                let mut covered = 0;
                for cell in &buffer.content {
                    if covered > 0 {
                        // Ratatui leaves the continuation cell of a wide glyph
                        // unset. The terminal paints it with the leading cell.
                        covered -= 1;
                        continue;
                    }
                    assert_eq!(
                        cell.bg,
                        rgb(conversation.colours.unwrap().user.unwrap()),
                        "{line:?}"
                    );
                    covered = cell.symbol().width().saturating_sub(1);
                }
            }
        }
        assert_eq!(conversation.turn, 3);
    }

    #[test]
    fn generated_messages_do_not_become_you_turns_on_replay() {
        let items = [
            Item::user_from("earlier context", Some(MessageOrigin::Compaction)),
            Item::user("latest request"),
            Item::assistant("first answer"),
            Item::user_from("finished task", Some(MessageOrigin::Runtime)),
            Item::assistant("followup"),
        ];
        let mut conversation = Conversation::default();
        let lines =
            conversation.history_lines(&entries(&items), 24, false, 80, &Palette::default());
        let text = text_of(&lines);
        assert_eq!(conversation.turn, 24);
        assert_eq!(text.matches("YOU ·").count(), 1, "{text}");
        assert!(text.contains("YOU · 24"), "{text}");
        assert_eq!(text.matches("BRUH · 24").count(), 1, "{text}");
        assert!(text.contains("CONTEXT"));
        assert!(text.contains("RUNTIME"));
        let next =
            conversation.item_lines(&entry(&Item::user("next")), false, 80, &Palette::default());
        assert!(text_of(&next).contains("YOU · 25"));
        // Authorship is metadata, not a heuristic over human-supplied text.
        let literal = conversation.item_lines(
            &entry(&Item::user("Background task notification.")),
            false,
            80,
            &Palette::default(),
        );
        assert!(text_of(&literal).contains("YOU · 26"));
    }

    #[test]
    fn assistant_chrome_does_not_reduce_markdown_width_or_box_its_body() {
        let palette = Palette::default();
        let mut conversation = Conversation::default();
        conversation.item_lines(&entry(&Item::user("go")), false, 30, &palette);
        let bruh = conversation.bruh_background(&palette);
        let src =
            "```rust\nlet count = 1234567890;\n```\n\n| left | right |\n| --- | --- |\n| a | b |";
        let lines = conversation.item_lines(&entry(&Item::assistant(src)), false, 30, &palette);
        assert_eq!(lines[1].to_string(), "BRUH · 1");
        assert_eq!(
            lines[2..],
            md_lines_with_palette(src, 30, &palette.markdown)
                .into_iter()
                .map(|line| background(line, bruh))
                .collect::<Vec<_>>()
        );
        assert!(lines.iter().all(|line| line.style.bg == bruh.map(rgb)));
        assert!(conversation.assistant_heading(&palette).is_empty());
        conversation.break_section();
        let separator = conversation.assistant_heading(&palette);
        assert_eq!(separator.len(), 1);
        assert_eq!(separator[0].to_string(), "");
        assert_eq!(separator[0].style.bg, bruh.map(rgb));
    }

    #[test]
    fn distinct_turn_pools_rotate_preferences_and_ignore_non_human_boundaries() {
        let mut palette = Palette::default();
        palette.turns.user = vec![[0, 0, 0], [100, 100, 100]];
        palette.turns.bruh = vec![[120, 30, 30], [30, 120, 30], [30, 30, 120]];
        let mut conversation = Conversation::default();
        assert_eq!(
            conversation.bruh_background(&palette),
            Some(palette.turns.bruh[0])
        );
        for turn in 1..=8 {
            let user_bg = Some(rgb(palette.turns.user[(turn - 1) % 2]));
            let bruh_bg = Some(rgb(palette.turns.bruh[(turn - 1) % 3]));
            let lines =
                conversation.item_lines(&entry(&Item::user("question")), true, 80, &palette);
            assert!(lines[1..].iter().all(|line| line.style.bg == user_bg));
            for item in [
                Item::assistant("**answer** with `code`"),
                Item::Reasoning {
                    text: "thinking".into(),
                    opaque: None,
                },
                Item::ToolCall {
                    id: "c".into(),
                    name: "bash".into(),
                    args: "{}".into(),
                    opaque: None,
                },
                Item::assistant("more"),
            ] {
                let lines = conversation.item_lines(&entry(&item), true, 80, &palette);
                assert!(!lines.is_empty());
                assert!(
                    lines.iter().all(|line| line.style.bg == bruh_bg),
                    "{lines:?}"
                );
            }
            let mut changed = palette.clone();
            changed.turns.user.clear();
            changed.turns.bruh = vec![[99, 99, 99]];
            for origin in [MessageOrigin::Runtime, MessageOrigin::Compaction] {
                let aside = Item::user_from("aside", Some(origin));
                assert!(
                    conversation
                        .item_lines(&entry(&aside), true, 80, &changed)
                        .iter()
                        .all(|line| line.style.bg.is_none())
                );
                let lines = conversation.item_lines(
                    &entry(&Item::assistant("followup")),
                    true,
                    80,
                    &changed,
                );
                assert!(lines.iter().all(|line| line.style.bg == bruh_bg));
            }
            assert_eq!(conversation.turn, turn);
        }
    }

    #[test]
    fn adjacent_background_selection_skips_near_matches_and_uses_best_effort() {
        let previous = [30, 30, 30];
        let near = [31, 31, 31];
        let distinct = [100, 30, 90];
        assert_eq!(
            pick_background(&[previous, near, distinct], 1, Some(previous)),
            Some(distinct)
        );
        assert_eq!(
            pick_background(&[[31; 3], [35; 3], [32; 3]], 1, Some(previous)),
            Some([35; 3])
        );
        // Do not always choose the most extreme colour: rotate among options
        // that are sufficiently different, keeping the configured order.
        assert_eq!(
            pick_background(&[[80; 3], [200; 3]], 1, Some(previous)),
            Some([80; 3])
        );
        assert_eq!(
            pick_background(&[[80; 3], [200; 3]], 2, Some(previous)),
            Some([200; 3])
        );
        assert_eq!(
            pick_background(&[previous, near, distinct], 2, None),
            Some(near)
        );
        assert_eq!(pick_background(&[], 1, Some(previous)), None);
        assert_eq!(
            pick_background(&[previous, previous], 2, Some(previous)),
            Some(previous)
        );
        for (rgb, expected) in [
            ([0, 0, 0], [0.0, 0.0, 0.0]),
            ([255, 255, 255], [1.0, 0.0, 0.0]),
            ([255, 0, 0], [0.627955, 0.224863, 0.125846]),
        ] {
            for (actual, expected) in oklab(rgb).into_iter().zip(expected) {
                assert!((actual - expected).abs() < 0.00001);
            }
        }
    }

    #[test]
    fn identical_role_pools_avoid_both_user_bruh_and_bruh_user_collisions() {
        let pool = vec![[20, 20, 20], [90, 30, 60], [30, 110, 60]];
        let mut palette = Palette::default();
        palette.turns.user = pool.clone();
        palette.turns.bruh = pool;
        let mut conversation = Conversation::default();
        let mut previous = None;
        for _ in 0..12 {
            let user =
                conversation.item_lines(&entry(&Item::user("question")), false, 80, &palette);
            let user_bg = user[0].style.bg.unwrap();
            assert_ne!(Some(user_bg), previous);
            let bruh =
                conversation.item_lines(&entry(&Item::assistant("answer")), false, 80, &palette);
            let bruh_bg = bruh[0].style.bg.unwrap();
            assert_ne!(bruh_bg, user_bg);
            previous = Some(bruh_bg);
        }
    }

    #[test]
    fn default_pools_offer_separation_without_collapsing_to_one_colour_per_role() {
        let palette = Palette::default();
        let mut conversation = Conversation::default();
        let mut users = std::collections::BTreeSet::new();
        let mut answers = std::collections::BTreeSet::new();
        let mut previous = None;
        for _ in 0..12 {
            conversation.item_lines(&entry(&Item::user("question")), false, 80, &palette);
            let user = conversation.colours.unwrap().user.unwrap();
            users.insert(user);
            conversation.item_lines(&entry(&Item::assistant("answer")), false, 80, &palette);
            let bruh = conversation.bruh_background(&palette).unwrap();
            answers.insert(bruh);
            for (a, b) in [(Some(user), Some(bruh)), (previous, Some(user))] {
                if let (Some(a), Some(b)) = (a, b) {
                    let distance: f64 = oklab(a)
                        .into_iter()
                        .zip(oklab(b))
                        .map(|(a, b)| (a - b).powi(2))
                        .sum();
                    assert!(distance >= 0.06_f64.powi(2), "{a:?} too close to {b:?}");
                }
            }
            previous = Some(bruh);
        }
        assert_eq!(users.len(), palette.turns.user.len());
        assert_eq!(answers.len(), palette.turns.bruh.len());
    }

    #[test]
    fn selection_tracks_displayed_blocks_not_an_unseen_reserved_answer() {
        let mut palette = Palette::default();
        palette.turns.user = vec![[20; 3], [20; 3], [100; 3]];
        palette.turns.bruh = vec![[100; 3]];
        let mut conversation = Conversation::default();
        conversation.bruh_lines(Vec::<OutputRow>::new(), &palette);
        assert!(
            conversation.colours.is_none(),
            "empty flush pinned an unseen turn"
        );
        conversation.item_lines(&entry(&Item::user("one")), false, 80, &palette);
        // Empty tool/history flushes must not pretend that Bruh's answer was shown.
        conversation.bruh_lines(Vec::<OutputRow>::new(), &palette);
        let next = conversation.item_lines(&entry(&Item::user("two")), false, 80, &palette);
        assert_eq!(next[0].style.bg, Some(rgb([100; 3])));
        // With user shading disabled, Bruh must compare to the last shaded block.
        palette.turns.user.clear();
        palette.turns.bruh = vec![[100; 3], [20; 3]];
        conversation.item_lines(&entry(&Item::user("three")), false, 80, &palette);
        assert_eq!(conversation.bruh_background(&palette), Some([20; 3]));
    }

    #[test]
    fn empty_pools_disable_backgrounds_and_singletons_do_not_alternate() {
        let mut palette = Palette::default();
        palette.turns.user.clear();
        palette.turns.bruh = vec![[1, 2, 3]];
        let mut conversation = Conversation::default();
        for _ in 0..4 {
            let user =
                conversation.item_lines(&entry(&Item::user("question")), false, 80, &palette);
            assert!(user.iter().all(|line| line.style.bg.is_none()));
            let reply =
                conversation.item_lines(&entry(&Item::assistant("reply")), false, 80, &palette);
            assert!(
                reply
                    .iter()
                    .all(|line| line.style.bg == Some(rgb([1, 2, 3])))
            );
        }
        palette.turns.bruh.clear();
        conversation.item_lines(&entry(&Item::user("next")), false, 80, &palette);
        let reply =
            conversation.item_lines(&entry(&Item::assistant("**reply**")), false, 80, &palette);
        assert!(reply.iter().all(|line| line.style.bg.is_none()));
        assert!(
            reply
                .last()
                .unwrap()
                .spans
                .iter()
                .any(|span| span.style.add_modifier.contains(Modifier::BOLD))
        );
    }

    #[test]
    fn resumed_turns_use_the_full_journal_count_not_the_retained_item_count() {
        let mut palette = Palette::default();
        palette.turns.user = vec![[0, 0, 0], [100, 100, 100]];
        palette.turns.bruh = vec![[120, 30, 30], [30, 120, 30], [30, 30, 120]];
        let mut conversation = Conversation::default();
        conversation.item_lines(&entry(&Item::user("old session")), false, 80, &palette);
        let items = [
            Item::assistant("retained answer"),
            Item::user("latest question"),
            Item::assistant("latest answer"),
        ];
        let lines = conversation.history_lines(&entries(&items), 8, false, 80, &palette);
        let row = |text: &str| lines.iter().find(|line| line.to_string() == text).unwrap();
        assert_eq!(
            row("retained answer").style.bg,
            Some(rgb(palette.turns.bruh[0]))
        ); // turn 7
        assert_eq!(
            row("latest answer").style.bg,
            Some(rgb(palette.turns.bruh[1]))
        ); // turn 8
        assert_eq!(
            row("> latest question").style.bg,
            Some(rgb(palette.turns.user[1]))
        );
        assert_eq!(conversation.turn, 8);
    }

    #[test]
    fn status_omits_turn_numbers_at_every_phase_and_width() {
        let mut state = status_of(100, Some(200_000));
        for phase in [
            Phase::Idle,
            Phase::AwaitingProvider,
            Phase::RunningTools,
            Phase::CheckingStop,
        ] {
            state.phase = phase;
            for width in [30, 50, 80, 160] {
                let line = status_with_palette(
                    &state,
                    Activity::default(),
                    "~",
                    width,
                    &Palette::default(),
                );
                assert!(line.width() <= width, "{line:?}");
                assert!(line.to_string().contains("100/200k 0%"));
                assert!(!line.to_string().contains("turn"), "{line:?}");
            }
        }
    }

    #[test]
    fn a_user_message_is_prefixed_on_its_first_line_only() {
        let out = item_lines(&entry(&Item::user("one\ntwo")), false, 80);
        assert_eq!(text_of(&out), "\n> one\n  two");
    }

    #[test]
    fn reasoning_is_hidden_unless_asked_for() {
        let item = Item::Reasoning {
            text: "thought".into(),
            opaque: None,
        };
        assert!(item_lines(&entry(&item), false, 80).is_empty());
        assert!(text_of(&item_lines(&entry(&item), true, 80)).contains("thought"));
    }

    #[test]
    fn empty_reasoning_prints_nothing_even_when_shown() {
        // Reasoning summaries are often blank; a lone dim newline reads as a
        // rendering bug.
        let item = Item::Reasoning {
            text: "  ".into(),
            opaque: None,
        };
        assert!(item_lines(&entry(&item), true, 80).is_empty());
    }

    #[test]
    fn tool_items_have_one_canonical_durable_projection() {
        let call = Item::ToolCall {
            id: "c".into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        };
        assert_eq!(text_of(&item_lines(&entry(&call), true, 80)), "  ⠋ bash");
    }

    #[test]
    fn loaded_history_projects_messages_reasoning_and_tools_without_events() {
        let items = vec![
            Item::user("question"),
            Item::Reasoning {
                text: "thought".into(),
                opaque: None,
            },
            Item::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                args: r#"{"command":"pwd"}"#.into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "c".into(),
                output: "/tmp".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
            Item::assistant("answer"),
        ];

        let hidden = text_of(&history_lines(&entries(&items), false, 80));
        assert!(hidden.contains("> question"));
        assert!(!hidden.contains("thought"));
        assert!(hidden.contains("❯ bash pwd"));
        assert!(hidden.contains("⎿ /tmp"));
        assert!(hidden.contains("answer"));
        assert!(text_of(&history_lines(&entries(&items), true, 80)).contains("thought"));
    }

    #[test]
    fn rich_tool_response_is_identical_live_and_after_resume() {
        let presentation = ToolPresentation::Diff(Diff {
            added: 1,
            removed: 1,
            lines: vec![
                bruh_core::tool::PresentationLine {
                    kind: PresentationKind::Removed,
                    text: "old".into(),
                    line: None,
                },
                bruh_core::tool::PresentationLine {
                    kind: PresentationKind::Added,
                    text: "new".into(),
                    line: None,
                },
            ],
            path: None,
        });
        let items = [
            Item::ToolCall {
                id: "c".into(),
                name: "edit".into(),
                args: r#"{"path":"a.rs"}"#.into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "c".into(),
                output: "edited a.rs".into(),
                is_error: false,
                presentation: Some(presentation),
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: Some(Duration::from_secs(30)),
                images: Vec::new(),
            },
        ];
        let mut live_projector = ToolTranscript::default();
        let live: Vec<_> = items
            .iter()
            .flat_map(|item| live_projector.push(&entry(item), &SyntaxPalette::default()))
            .collect();
        let resumed = history_lines(&entries(&items), false, 80);

        let live = Conversation::default().bruh_lines(live, &Palette::default());
        assert_eq!(live, resumed);
        assert_eq!(
            text_of(&resumed),
            "  ✎ 30.0s edit a.rs\n  ⎿ +1 -1\n  - old\n  + new"
        );
    }

    #[test]
    fn edit_presentation_is_a_numbered_highlighted_block_with_tinted_rows() {
        use bruh_core::tool::PresentationLine;
        let line = |kind, text: &str, line| PresentationLine {
            kind,
            text: text.into(),
            line,
        };
        use PresentationKind::*;
        let presentation = Diff {
            added: 1,
            removed: 1,
            lines: vec![
                line(Hunk, "@@ -9,3 +9,3 @@", None),
                line(Context, "fn main() {", Some(9)),
                line(Removed, "\tlet a = 1;", Some(10)),
                line(Added, "\tlet a = 2;", Some(10)),
                line(Context, "}", Some(11)),
                line(Hunk, "@@ -40,1 +40,1 @@", None),
                line(Context, "// end", Some(40)),
            ],
            path: Some("src/main.rs".into()),
        };

        let syntax = SyntaxPalette::default();
        let shown = presentation_lines(&presentation, &syntax);

        assert_eq!(
            text_of(&shown),
            "   9   fn main() {\n  10 -     let a = 1;\n  10 +     let a = 2;\n  11   }\n     ⋮\n  40   // end"
        );
        let removed = syntax.get("DiffDelete").bg;
        assert!(removed.is_some());
        assert_eq!(shown[1].style.bg, removed);
        assert_eq!(shown[2].style.bg, syntax.get("DiffAdd").bg);
        assert_eq!(shown[0].style.bg, None);
        let keyword = |row: &Line| {
            row.spans
                .iter()
                .find(|span| span.content == "let")
                .map(|span| span.style.fg)
        };
        // Both sides are parsed, and the context between them keeps each
        // side's line index in step.
        assert!(keyword(&shown[1]).flatten().is_some());
        assert_eq!(keyword(&shown[1]), keyword(&shown[2]));
        assert!(shown[5].spans.iter().any(|s| s.style.fg.is_some()));
        // A tinted row keeps its tint inside a turn's background.
        let kept = background(shown[1].clone(), Some([20, 24, 39]));
        assert_eq!(kept.style.bg, removed);
    }

    #[test]
    fn resumed_parallel_results_stay_beneath_their_own_requests() {
        let items = vec![
            Item::ToolCall {
                id: "slow".into(),
                name: "bash".into(),
                args: r#"{"command":"sleep 2; echo slow"}"#.into(),
                opaque: None,
            },
            Item::ToolCall {
                id: "fast".into(),
                name: "bash".into(),
                args: r#"{"command":"echo fast"}"#.into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "slow".into(),
                output: "slow result".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
            Item::ToolResult {
                id: "fast".into(),
                output: "fast result".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];

        let text = text_of(&history_lines(&entries(&items), false, 80));
        let slow_call = text.find("❯ bash sleep 2; echo slow").unwrap();
        let slow_result = text.find("slow result").unwrap();
        let fast_call = text.find("❯ bash echo fast").unwrap();
        let fast_result = text.find("fast result").unwrap();
        assert!(slow_call < slow_result, "{text}");
        assert!(slow_result < fast_call, "{text}");
        assert!(fast_call < fast_result, "{text}");
    }

    #[test]
    fn a_tool_call_summarizes_its_arguments() {
        let line = tool_start("bash", r#"{"command":"ls -la","timeout_ms":5000}"#);
        assert_eq!(text_of(&[line]), "  ⠋ bash ls -la");
    }

    #[test]
    fn a_tool_moves_from_spinner_to_settled_icon() {
        let mut tools = ToolTranscript::default();
        let call = Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args: r#"{"command":"cargo test"}"#.into(),
            opaque: None,
        };
        assert!(
            tools
                .push(&entry(&call), &SyntaxPalette::default())
                .is_empty()
        );
        assert_eq!(text_of(&tools.pending_lines(0, 80)), "  ⠋ bash cargo test");
        assert_eq!(text_of(&tools.pending_lines(1, 80)), "  ⠙ bash cargo test");

        let result = Item::ToolResult {
            id: "c1".into(),
            output: "ok".into(),
            is_error: false,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            elapsed: Some(Duration::from_secs(90)),
            images: Vec::new(),
        };
        let lines = tools.push(&entry(&result), &SyntaxPalette::default());
        assert_eq!(text_of(&lines), "  ❯ 1m30s bash cargo test\n  ⎿ ok");
        // The command is coloured as bash; an argument keeps the default.
        let span = |text: &str| lines[0].spans.iter().find(|s| s.content == text).unwrap();
        let syntax = SyntaxPalette::default();
        assert_eq!(span("cargo").style, syntax.get("@function"));
        assert_eq!(span(" test").style, Style::default());
        assert!(!tools.has_pending());
    }

    /// A bash call as the agent would hand it over: run through the bash
    /// tool's own renderer, with the session in `/home/me/project`.
    fn shell(command: &str, done: Done) -> String {
        use bruh_core::tool::ToolRenderer;
        let args = serde_json::json!({ "command": command });
        let mut done = done;
        done.presentation = bruh_core::tools::Bash::default().render(&args, &done);
        let places = Places {
            cwd: Some("/home/me/project".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        };
        text_of(&tool_exchange_lines(
            "bash",
            &args.to_string(),
            &crate::result::sent(&done),
            &SyntaxPalette::default(),
            &places,
        ))
    }

    #[test]
    fn an_exploring_command_is_drawn_as_what_it_read() {
        assert_eq!(
            shell(
                "cd /home/me/project && sed -n '1,3p' src/a.rs",
                Done::ok("a\nb\nc\n")
            ),
            "  ❯ Read src/a.rs:1-3"
        );
        assert_eq!(
            shell("cat README.md", Done::ok("a\nb\n")),
            "  ❯ Read README.md · 2 lines"
        );
        assert_eq!(
            shell(
                "cd /home/me/project; sed -n '1,5p' a.rs; rg -n 'fn main' src; sed -n '9,12p' a.rs",
                Done::ok("x\n".repeat(12))
            ),
            "  ❯ Explored · 12 lines\n  ⎿ Read   a.rs:1-5\n    Search fn main in src\n    Read   a.rs:9-12"
        );
    }

    #[test]
    fn an_exploring_command_elsewhere_says_where() {
        assert_eq!(
            shell("cd /home/me/other && rg -n foo", Done::ok("a:1:foo\n")),
            "  ❯ Search foo in ~/other · 1 line"
        );
        assert_eq!(
            shell("cd crates/core && cat a.rs b.rs", Done::ok("x\n")),
            "  ❯ Explored · 1 line\n  ⎿ Read crates/core/a.rs\n         crates/core/b.rs"
        );
        assert_eq!(
            shell("cd /tmp/x && cat a b", Done::ok("x\n")),
            "  ❯ Explored · in /tmp/x · 1 line\n  ⎿ Read a\n         b"
        );
    }

    #[test]
    fn a_single_failed_read_hangs_its_complaint_from_the_heading() {
        assert_eq!(
            shell(
                "sed -n '1,5p' gone.rs",
                Done::err("sed: can't read gone.rs: No such file or directory\n(exit 2)")
            ),
            "  ✘ Read gone.rs:1-5 · exit 2\n  ⎿ sed: can't read gone.rs: No such file or directory"
        );
    }

    #[test]
    fn a_search_that_finds_nothing_is_not_a_failure() {
        assert_eq!(
            shell("rg -n nothing src", Done::err("(exit 1, no output)")),
            "  ❯ Search nothing in src · no matches"
        );
    }

    #[test]
    fn a_failed_exploration_shows_the_complaint() {
        assert_eq!(
            shell(
                "cat a.rs missing.rs",
                Done::err("one\ntwo\nthree\ncat: missing.rs: No such file or directory\n(exit 1)")
            ),
            "  ✘ Explored · exit 1\n  ⎿ Read a.rs\n         missing.rs\n    … 1 earlier line\n    two\n    three\n    cat: missing.rs: No such file or directory"
        );
    }

    #[test]
    fn a_cd_into_the_session_is_not_shown() {
        assert_eq!(
            shell("cd /home/me/project && cargo test", Done::ok("ok")),
            "  ❯ bash cargo test\n  ⎿ ok"
        );
        assert_eq!(
            shell("cd ~/other && cargo test", Done::ok("ok")),
            "  ❯ bash cargo test · in ~/other\n  ⎿ ok"
        );
        let mut tools = ToolTranscript::new(Places {
            cwd: Some("/home/me/project".into()),
            home: None,
            ..Default::default()
        });
        tools.push(
            &entry(&Item::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                args: r#"{"command":"cd /home/me/project && cargo build"}"#.into(),
                opaque: None,
            }),
            &SyntaxPalette::default(),
        );
        assert!(text_of(&tools.pending_lines(0, 80)).ends_with("bash cargo build"));
    }

    /// The finished rows of a bash call in `scheme`, with no presentation
    /// unless the bash tool's own renderer gives one.
    fn bash_rows(command: &str, scheme: &str) -> Vec<OutputRow> {
        use bruh_core::tool::ToolRenderer;
        let args = serde_json::json!({ "command": command });
        let mut done = Done::ok("ok");
        done.presentation = bruh_core::tools::Bash::default().render(&args, &done);
        let places = Places {
            cwd: Some("/home/me/project".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        };
        tool_exchange_lines(
            "bash",
            &args.to_string(),
            &crate::result::sent(&done),
            &SyntaxPalette::colorscheme(scheme).unwrap(),
            &places,
        )
    }

    /// The style of the first span on `line` whose text is exactly `text`.
    fn style_of(line: &Line<'_>, text: &str) -> Style {
        line.spans
            .iter()
            .find(|s| s.content == text)
            .unwrap_or_else(|| panic!("no span {text:?} in {line:?}"))
            .style
    }

    #[test]
    fn a_shell_command_is_coloured_as_bash_and_its_text_is_unchanged() {
        let commands = [
            "cargo test -p bruh-tui 2>&1 | tail -20",
            r#"git commit -m "fix: wrap" && echo "$HOME/x" > /dev/null # done"#,
            "for f in *.rs; do rustfmt \"$f\"; done",
            "export PATH=$HOME/bin:$PATH; sleep 3; k3d cluster create c --agents 3",
            "cd ~/other && make -j8",
            "echo 日本語 e\u{301} 👩‍💻",
        ];
        for command in commands {
            let lines = bash_rows(command, "tokyonight");
            // What the heading said before it was coloured, byte for byte.
            let shell = bruh_shell::describe(command);
            let (rest, elsewhere) = crate::command::summary(
                &shell,
                &Places {
                    cwd: Some("/home/me/project".into()),
                    home: Some("/home/me".into()),
                    ..Default::default()
                },
            );
            let mut before = format!("  ❯ bash {}", crate::command::preview(&rest));
            if let Some(dir) = elsewhere {
                before.push_str(&format!(" · in {dir}"));
            }
            assert_eq!(text_of(&lines), format!("{before}\n  ⎿ ok"), "{command}");
            let coloured = lines[0]
                .spans
                .iter()
                .filter(|s| matches!(s.style.fg, Some(Color::Rgb(..))))
                .count();
            assert!(coloured > 0, "{command}: {:?}", lines[0]);
        }

        let syntax = SyntaxPalette::default();
        let lines = bash_rows(commands[1], "tokyonight");
        let heading = &lines[0];
        assert_eq!(style_of(heading, "git"), syntax.get("@function"));
        assert_eq!(style_of(heading, "-m"), syntax.get("@constant"));
        assert_eq!(style_of(heading, "\"fix: wrap\""), syntax.get("@string"));
        assert_eq!(style_of(heading, "&&"), syntax.get("@operator"));
        assert_eq!(style_of(heading, "HOME"), syntax.get("@property"));
        assert_eq!(style_of(heading, "# done"), syntax.get("@comment"));
        // Uncaptured words are the terminal's, as code in an edit is; the
        // tool name stays quiet.
        assert_eq!(style_of(heading, " commit "), Style::default());
        assert_eq!(style_of(heading, "bash"), dim());
        let lines = bash_rows(commands[2], "tokyonight");
        assert_eq!(style_of(&lines[0], "for"), syntax.get("@keyword"));
        assert_eq!(style_of(&lines[0], "done"), syntax.get("@keyword"));
    }

    #[test]
    fn a_shell_command_takes_the_configured_scheme() {
        let ansi = bash_rows("git status", "ansi");
        assert_eq!(style_of(&ansi[0], "git").fg, Some(Color::Blue));
        let monokai = bash_rows("git status", "monokai");
        assert_eq!(
            style_of(&monokai[0], "git"),
            SyntaxPalette::colorscheme("monokai")
                .unwrap()
                .get("@function")
        );
        assert_ne!(style_of(&monokai[0], "git"), style_of(&ansi[0], "git"));
    }

    #[test]
    fn a_multi_line_command_keeps_its_lines_under_the_heading() {
        let command = "cat > notes.txt <<'EOF'\nhello $USER\n\tindented\nEOF";
        let lines = bash_rows(command, "tokyonight");
        assert_eq!(
            text_of(&lines),
            "  ❯ bash cat > notes.txt <<'EOF'\n  │ hello $USER\n  │     indented\n  │ EOF\n  ⎿ ok"
        );
        let syntax = SyntaxPalette::default();
        assert_eq!(style_of(&lines[0], "cat"), syntax.get("@function"));
        assert_eq!(style_of(&lines[1], "  │ "), dim());
        // A heredoc's body is one string, across rows.
        assert_eq!(style_of(&lines[1], "hello $USER"), syntax.get("@string"));
        assert_eq!(style_of(&lines[3], "EOF"), syntax.get("@string"));

        // Each line is the command's own, after its gutter; a trailing
        // newline adds no empty row.
        let command = "set -e\nfor d in a b; do\n  (cd \"$d\" && make)\ndone\n";
        let lines = bash_rows(command, "tokyonight");
        let shown: Vec<String> = text_of(&lines)
            .lines()
            .map(|row| {
                row.strip_prefix("  ❯ bash ")
                    .or_else(|| row.strip_prefix("  │ "))
                    .unwrap_or(row)
                    .to_string()
            })
            .collect();
        assert_eq!(shown.join("\n"), format!("{}\n  ⎿ ok", command.trim_end()));
        assert_eq!(style_of(&lines[2], "make"), syntax.get("@function"));

        // A long script shows its first lines and how many more there are.
        let command = (1..=15)
            .map(|n| format!("echo {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = text_of(&bash_rows(&command, "tokyonight"));
        assert!(
            text.contains("  │ echo 12\n  │ … 3 more lines\n  ⎿ ok"),
            "{text}"
        );
        assert!(!text.contains("echo 13"), "{text}");
    }

    #[test]
    fn a_long_one_liner_is_a_row_per_command_and_a_short_one_is_not() {
        let command = "cd /home/me/other && cargo build -p bruh-tui 2>&1 | tail -5; cargo test -p bruh-tui --lib command 2>&1 | grep -E 'test result|FAILED'; git status --short";
        assert_eq!(
            text_of(&bash_rows(command, "tokyonight")),
            "  ❯ bash cargo build -p bruh-tui 2>&1 | tail -5; · in ~/other\n  │ cargo test -p bruh-tui --lib command 2>&1 | grep -E 'test result|FAILED';\n  │ git status --short\n  ⎿ ok"
        );
        // A `cd` the heading cannot fold away is the first command.
        let mut tools = ToolTranscript::new(Places::default());
        tools.push(
            &entry(&Item::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                args: serde_json::json!({ "command": command }).to_string(),
                opaque: None,
            }),
            &SyntaxPalette::default(),
        );
        let running = tools.pending_lines(0, 200);
        assert_eq!(
            text_of(&running),
            "  ⠋ bash cd /home/me/other &&\n  │ cargo build -p bruh-tui 2>&1 | tail -5;\n  │ cargo test -p bruh-tui --lib command 2>&1 | grep -E 'test result|FAILED';\n  │ git status --short"
        );
        assert_eq!(
            style_of(&running[1], "cargo"),
            SyntaxPalette::default().get("@function")
        );
        // A call that never finished keeps one row, as written.
        assert_eq!(text_of(&tools.finish()), format!("  ⏹ bash {command}"));

        assert_eq!(
            text_of(&bash_rows("cd ~/other && make; make check", "tokyonight")),
            "  ❯ bash make; make check · in ~/other\n  ⎿ ok"
        );
        // Exploration is still drawn as what it read.
        assert_eq!(
            text_of(&bash_rows(
                "cd /home/me/project && sed -n 1,5p crates/tui/src/a.rs; sed -n 9,12p crates/tui/src/b.rs; rg -n foo src | head",
                "tokyonight"
            )),
            "  ❯ Explored · 1 line\n  ⎿ Read   crates/tui/src/a.rs:1-5\n           crates/tui/src/b.rs:9-12\n    Search foo in src"
        );
    }

    #[test]
    fn a_running_multi_line_command_is_drawn_as_it_will_settle_and_a_stopped_one_on_one_row() {
        let command = "cd ~/other && for f in a b; do\n  echo \"$f\"\ndone";
        let places = Places {
            cwd: Some("/home/me/project".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        };
        let mut tools = ToolTranscript::new(places);
        let args = serde_json::json!({ "command": command }).to_string();
        tools.push(
            &entry(&Item::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                args: args.clone(),
                opaque: None,
            }),
            &SyntaxPalette::default(),
        );
        let running = tools.pending_lines(0, 80);
        assert_eq!(
            text_of(&running),
            "  ⠋ bash cd ~/other && for f in a b; do\n  │   echo \"$f\"\n  │ done"
        );
        let syntax = SyntaxPalette::default();
        assert_eq!(style_of(&running[0], "for"), syntax.get("@keyword"));
        assert_eq!(style_of(&running[1], "echo"), syntax.get("@function"));
        // Every row is fitted to the viewport.
        for row in tools.pending_lines(0, 12) {
            assert!(row.width() <= 12, "{row:?}");
        }

        let stopped = tools.finish();
        assert_eq!(
            text_of(&stopped),
            "  ⏹ bash cd ~/other && for f in a b; do   echo \"$f\" done"
        );
        assert_eq!(style_of(&stopped[0], "done"), syntax.get("@keyword"));
    }

    #[test]
    fn the_local_computer_is_not_named_and_a_remote_one_is_in_the_heading() {
        let places = Places::default();
        let syntax = SyntaxPalette::default();
        let shown = |output: &str| {
            text_of(&tool_exchange_lines(
                "bash",
                r#"{"command":"cargo test"}"#,
                &crate::result::sent(&Done::ok(output)),
                &syntax,
                &places,
            ))
        };
        assert_eq!(
            shown("[computer: local]\nok"),
            "  ❯ bash cargo test\n  ⎿ ok"
        );
        assert_eq!(
            shown("[computer: devbox]\nok"),
            "  ❯ ⌁devbox bash cargo test\n  ⎿ ok"
        );

        use bruh_core::tool::ToolRenderer;
        let args = serde_json::json!({ "command": "cat a.rs", "computer": "devbox" });
        let mut done = Done::ok("[computer: devbox]\nx\ny\n");
        done.presentation = bruh_core::tools::Bash::default().render(&args, &done);
        assert_eq!(
            text_of(&tool_exchange_lines(
                "bash",
                &args.to_string(),
                &crate::result::sent(&done),
                &syntax,
                &places
            )),
            "  ❯ ⌁devbox Read a.rs · 3 lines"
        );
    }

    #[test]
    fn raw_computer_prefix_is_literal_in_live_and_durable_results() {
        let syntax = SyntaxPalette::default();
        let places = Places::default();
        let literal = "[computer: literal]\nok";
        for kind in [
            bruh_core::tool::OutputKind::RawText,
            bruh_core::tool::OutputKind::Json,
        ] {
            let mut done = Done::ok(literal);
            done.output_kind = kind;
            let sent = crate::result::sent(&done);
            assert_eq!(result_text(&sent, &Default::default()), (None, literal));
        }
        let mut done = Done::ok(literal);
        done.output_kind = bruh_core::tool::OutputKind::RawText;
        done.metadata.computer = Some("devbox".into());
        let expected = "  ❯ ⌁devbox bash echo\n  ⎿ [computer: literal]\n    ok";
        assert_eq!(
            text_of(&tool_exchange_lines(
                "bash",
                r#"{"command":"echo"}"#,
                &crate::result::sent(&done),
                &syntax,
                &places,
            )),
            expected
        );
        let mut transcript = ToolTranscript::new(places);
        transcript.push(
            &entry(&Item::ToolCall {
                id: "raw".into(),
                name: "bash".into(),
                args: r#"{"command":"echo"}"#.into(),
                opaque: None,
            }),
            &syntax,
        );
        let result = Item::ToolResult {
            id: "raw".into(),
            output: done.text.into(),
            is_error: false,
            output_kind: done.output_kind,
            metadata: done.metadata,
            presentation: None,
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        };
        assert_eq!(
            text_of(&transcript.push(&entry(&result), &syntax)),
            expected
        );
    }

    #[test]
    fn read_completeness_is_ui_only_and_describes_selected_byte_window() {
        use bruh_core::tool::{ReadMetadata, ToolRenderer};
        for (start, end, selected_end, truncated, expected) in [
            (0, 100001, 100001, false, "complete selection"),
            (0, 100000, 100001, true, "truncated"),
            (40, 60, 60, false, "complete selection"),
        ] {
            let mut done = Done::ok("literal content\n");
            done.output_kind = bruh_core::tool::OutputKind::RawText;
            done.metadata.read = Some(Box::new(ReadMetadata {
                path: "a.txt".into(),
                file_bytes: 100001,
                total_lines: 1,
                start_line: 1,
                start_byte: start,
                end_byte: end,
                selected_end_byte: selected_end,
                truncated,
            }));
            done.presentation = bruh_core::tools::Bash::default()
                .render(&serde_json::json!({"command": "cat a.txt"}), &done);
            let body = done.text.clone();
            let rich = text_of(&tool_exchange_lines(
                "read",
                r#"{"path":"a.txt"}"#,
                &crate::result::sent(&done),
                &SyntaxPalette::default(),
                &Places::default(),
            ));
            let range = format!(
                "Read {expected}: returned bytes {start}-{end} of selected {start}-{selected_end} · file 100001 bytes"
            );
            assert!(rich.contains(&range), "{rich}");
            assert!(!done.is_error);
            assert_eq!(done.text, body);
            assert!(done.metadata.notes.is_empty());
            let item = Item::ToolResult {
                id: "read".into(),
                output: done.text.into(),
                is_error: false,
                output_kind: done.output_kind,
                metadata: done.metadata,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            };
            let raw = text_of(&item_lines_with_palette(
                &entry(&item),
                false,
                120,
                &MarkdownPalette::default(),
            ));
            assert!(raw.contains(&range), "{raw}");
        }
    }

    #[test]
    fn metadata_notes_are_separate_and_disable_legacy_prefix_stripping() {
        let mut done = Done::ok("[computer: literal]\nok");
        done.metadata.notes.push("attachment omitted".into());
        let shown = text_of(&tool_exchange_lines(
            "bash",
            r#"{"command":"echo"}"#,
            &crate::result::sent(&done),
            &SyntaxPalette::default(),
            &Places::default(),
        ));
        assert!(shown.contains("[computer: literal]"));
        assert!(shown.ends_with("  ⎿ Note: attachment omitted"));
        assert!(!shown.contains("⌁literal"));
    }

    #[test]
    fn a_read_is_drawn_as_what_it_read() {
        use bruh_core::tool::ToolRenderer;
        let syntax = SyntaxPalette::default();
        let read = |args: serde_json::Value, done: Done| {
            // As routed: the renderer sees the tool's own text, the
            // transcript the tagged result.
            let mut done = done;
            done.presentation = bruh_core::tools::Read::default().render(&args, &done);
            done.text = format!("[computer: local]\n{}", done.text);
            text_of(&tool_exchange_lines(
                "read",
                &args.to_string(),
                &crate::result::sent(&done),
                &syntax,
                &Places::default(),
            ))
        };
        assert_eq!(
            read(
                serde_json::json!({ "path": "AGENTS.md" }),
                Done::ok("     1\talpha rule\n")
            ),
            "  ❯ Read AGENTS.md · 1 line"
        );
        assert_eq!(
            read(
                serde_json::json!({ "path": "a.rs", "offset": 40, "limit": 3 }),
                Done::ok("    40\ta\n    41\tb\n    42\tc\n")
            ),
            "  ❯ Read a.rs:40-42"
        );
        assert_eq!(
            read(
                serde_json::json!({ "path": "gone.rs" }),
                Done::err("/x/gone.rs: No such file or directory (os error 2)")
            ),
            "  ✘ Read gone.rs · failed\n  ⎿ /x/gone.rs: No such file or directory (os error 2)"
        );
    }

    #[test]
    fn agent_calls_and_answers_read_as_who_was_asked_and_what_they_said() {
        let syntax = SyntaxPalette::default();
        let places = Places::default();
        let send = r#"{"action":"send","to":"lead","message":"which is oldest?"}"#;
        let shown = text_of(&tool_exchange_lines(
            "agents",
            send,
            &crate::result::sent(&Done::ok("The one in **lib.rs**.")),
            &syntax,
            &places,
        ));
        assert_eq!(
            shown,
            "  ⇄ → lead  which is oldest?\n  ⎿ The one in lib.rs."
        );

        let create =
            r#"{"action":"create","name":"lead","model":"luna","tools":["bash"],"task":"look"}"#;
        let shown = text_of(&tool_exchange_lines(
            "agents",
            create,
            &crate::result::sent(&Done::ok("Request #1 queued for lead.")),
            &syntax,
            &places,
        ));
        assert_eq!(
            shown,
            "  ⇄ new lead · luna · bash  look\n  ⎿ Request #1 queued for lead."
        );
    }

    #[test]
    fn a_message_from_an_agent_is_headed_by_its_sender_and_not_counted_as_yours() {
        let mut conversation = Conversation::default();
        let note = Item::user_from(
            "[note from tests]\nCI is **red**",
            Some(MessageOrigin::Agent),
        );
        let lines = conversation.item_lines(&entry(&note), false, 80, &Palette::default());
        assert_eq!(text_of(&lines), "\n── tests · NOTE\n  │ CI is red");
        assert_eq!(
            conversation.turn, 0,
            "an agent's message is not a human turn"
        );
        let request = Item::user_from(
            "[request #4 from root]\ncount them",
            Some(MessageOrigin::Agent),
        );
        let lines = conversation.item_lines(&entry(&request), false, 80, &Palette::default());
        assert_eq!(text_of(&lines), "\n── root · REQUEST #4\n  │ count them");
        let reply = Item::user_from(
            "[reply from tests]\nCI is **green**",
            Some(MessageOrigin::Agent),
        );
        let lines = conversation.item_lines(&entry(&reply), false, 80, &Palette::default());
        assert_eq!(text_of(&lines), "\n── tests · REPLY\n  │ CI is green");
        assert_eq!(conversation.turn, 0, "a reply is not a human turn");
    }

    #[test]
    fn notes_and_replies_render_identical_markdown_bodies() {
        let body = "# Findings\n\n**Java source** in `KMeans.java`.\n\n- Assignment loop\n- Final pass\n\n| Section | Lines |\n| --- | --- |\n| Loop | 198–240 |\n| Final | 242–260 |\n\n```rust\nlet ready = true;\n```\n\nA long paragraph that wraps across several terminal rows without losing its agent border.";
        for width in [32, 80, 160] {
            let render = |kind| {
                Conversation::default().item_lines(
                    &entry(&Item::user_from(
                        format!("[{kind} from tests]\n{body}"),
                        Some(MessageOrigin::Agent),
                    )),
                    false,
                    width,
                    &Palette::default(),
                )
            };
            let note = render("note");
            let reply = render("reply");
            assert_eq!(&note[2..], &reply[2..], "width {width}");
            let text = text_of(&note);
            assert!(text.contains("NOTE"));
            assert!(!text.contains("**Java source**"));
            assert!(!text.contains("| --- | --- |"));
            assert!(!text.contains("```"));
        }
    }

    #[test]
    fn a_failed_tool_has_an_error_icon() {
        assert_eq!(
            text_of(&tool_exchange_lines(
                "bash",
                r#"{"command":"false"}"#,
                &crate::result::sent(&Done::err("exit status 1")),
                &SyntaxPalette::default(),
                &Places::default(),
            )),
            "  ✘ bash false\n  ⎿ exit status 1"
        );
    }

    #[test]
    fn durations_are_shown_for_failures_and_background_completions() {
        let mut done = Done::err("exit 1");
        done.elapsed = Some(Duration::from_secs(30));
        let lines = tool_exchange_lines(
            "bash",
            r#"{"command":"false"}"#,
            &crate::result::sent(&done),
            &SyntaxPalette::default(),
            &Places::default(),
        );
        assert_eq!(text_of(&lines), "  ✘ 30.0s bash false\n  ⎿ exit 1");
        let command = lines[0].spans.last().unwrap();
        assert_eq!(command.content, "false");
        assert_eq!(command.style, SyntaxPalette::default().get("@function"));

        for (state, failed, word) in [
            (pb::TaskStateKind::Finished, false, "finished"),
            (pb::TaskStateKind::Failed, true, "failed"),
            (pb::TaskStateKind::Cancelled, false, "cancelled"),
        ] {
            let line = task_end(7, "bash", state, failed, Some(Duration::from_secs(90)));
            assert_eq!(
                text_of(std::slice::from_ref(&line)),
                format!("  ⇣ task 7 bash {word} · 1m30s")
            );
            assert_eq!(line.spans.last().unwrap().style, dim());
        }
    }

    #[test]
    fn an_elevated_bash_call_says_sudo() {
        let line = tool_start("bash", r#"{"command":"echo x","sudo":true}"#);
        assert_eq!(text_of(&[line]), "  ⠋ sudo bash echo x");
    }

    #[test]
    fn unparseable_arguments_still_render() {
        let line = tool_start("edit", "{not json");
        assert!(text_of(&[line]).contains("{not json"));
    }

    #[test]
    fn tool_output_is_capped_and_says_how_much_was_hidden() {
        let out = tool_end("a\nb\nc\nd\ne", false, 3);
        let text = text_of(&out);
        assert!(text.starts_with("  ⎿ a"));
        assert!(text.contains("… 2 more lines"), "{text}");
        // Not `contains("e")` — "… 2 more lines" has one.
        assert!(!text.contains("    d"), "{text}");
    }

    #[test]
    fn compact_json_preview_is_bounded_before_terminal_wrapping() {
        let source = serde_json::json!({"body": "x".repeat(50_000)}).to_string();
        let out = tool_end(&source, false, TOOL_OUTPUT_LINES);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|row| row.width() <= TOOL_OUTPUT_COLUMNS + 4));
        assert!(text_of(&out).contains("Ctrl-R for full output"));
        assert!(out[0].to_string().ends_with('…'));
        let wrapped: Vec<_> = out.into_iter().flat_map(|row| wrap_line(row, 80)).collect();
        assert!(wrapped.len() <= 4);
        assert!(source.len() > 50_000, "source is never truncated");
    }

    #[test]
    fn literal_previews_bound_unicode_and_carriage_returns() {
        let output = tool_end(&"界e\u{301}👩‍💻".repeat(500), true, TOOL_OUTPUT_LINES);
        assert!(output[0].width() <= TOOL_OUTPUT_COLUMNS + 4);
        assert_eq!(output[0].style.fg, Some(ERROR));
        assert!(output[0].to_string().ends_with('…'));
        let output = tool_end("a\rb\rc\rd\x1b", false, TOOL_OUTPUT_LINES);
        let text = text_of(&output);
        assert!(text.contains("… 1 more lines"));
        assert!(!text.contains('\r'));
        assert!(!text.contains('\x1b'));
    }

    #[test]
    fn silent_tool_output_is_labelled_not_blank() {
        assert_eq!(text_of(&tool_end("", false, 3)), "  ⎿ (no output)");
    }

    fn status_of(context: u64, window: Option<u64>) -> Status {
        Status {
            context,
            window,
            ..Status::new(
                bruh_core::provider::ProviderId::default_instance("openai-compat"),
                "gpt-5.6-sol",
            )
        }
    }

    #[test]
    fn plugin_goal_status_survives_narrow_widths_without_wrapping() {
        let bar = |state: &Status, plugins: &[pb::PluginStatusInfo], width| {
            status_with_palette(
                state,
                Activity {
                    plugins: plugins.to_vec(),
                    ..Default::default()
                },
                "~/long/project/directory",
                width,
                &Palette::default(),
            )
        };
        let mut state = status_of(62000, Some(272000));
        let plain = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 140)]);
        assert!(!plain.contains("goal"));
        let mut plugins = Vec::new();
        for (goal_state, name) in [
            (pb::PluginStateKind::Working, "working"),
            (pb::PluginStateKind::Completed, "completed"),
            (pb::PluginStateKind::Blocked, "blocked"),
            (pb::PluginStateKind::Paused, "paused"),
            (pb::PluginStateKind::Failed, "failed"),
        ] {
            plugins = vec![pb::PluginStatusInfo {
                label: "goal".into(),
                description: "ship the change 漢字 👩‍💻\nnot an escape \x1b[31m".into(),
                state: goal_state.into(),
                ..Default::default()
            }];
            for width in 0..180 {
                let line = bar(&state, &plugins, width);
                assert!(line.width() <= width, "width {width}: {line:?}");
                let text = text_of(&[line]);
                assert!(!text.contains(['\n', '\x1b']), "unsanitized goal {text:?}");
                if width >= 40 {
                    assert!(text.contains(&format!("goal {name}")), "{text}");
                }
                assert!(
                    !text.contains("ship the change"),
                    "goal text leaked into the bar: {text}"
                );
            }
        }
        plugins[0].state = pb::PluginStateKind::Working.into();
        state.phase = Phase::CheckingStop;
        assert!(text_of(&[bar(&state, &plugins, 100)]).contains("goal checking"));
        plugins[0].state = pb::PluginStateKind::Completed.into();
        assert!(text_of(&[bar(&state, &plugins, 100)]).contains("goal completed"));
    }

    #[test]
    fn accepted_check_outcomes_are_distinct_chat_rows_not_dim_asides() {
        use pb::StopOutcomeKind;
        let empty = stop_evaluated("policy", Some(StopOutcomeKind::Completed), "");
        assert!(text_of(&empty).contains("✓ policy check:"));
        for outcome in [
            StopOutcomeKind::Completed,
            StopOutcomeKind::Continued,
            StopOutcomeKind::Paused,
            StopOutcomeKind::Failed,
        ] {
            let rows = stop_evaluated(
                "goal",
                Some(outcome),
                "completed — tests passed\nObserved exit code 0.",
            );
            assert!(text_of(&rows).contains("goal check: completed — tests passed"));
            assert_eq!(rows.len(), 3);
            assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
            assert!(!rows[1].spans[0].style.add_modifier.contains(Modifier::DIM));
        }
    }

    #[test]
    fn the_status_line_shows_the_selected_effort() {
        let mut state = status_of(0, None);
        state.effort = "high".into();
        let line = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 80)]);
        assert!(line.contains("gpt-5.6-sol"), "{line}");
        assert!(line.contains("high"), "{line}");
        assert!(line.contains(''), "not a Powerline: {line}");
    }

    #[test]
    fn the_status_line_identifies_the_selected_provider_instance() {
        let mut state = status_of(0, None);
        for name in ["personal", "work"] {
            state.provider = bruh_core::provider::ProviderId::new("openai-compat", name);
            let line = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 160)]);
            assert!(
                line.contains(&format!("openai-compat/{name}/gpt-5.6-sol")),
                "{line}"
            );
        }
        state.provider = bruh_core::provider::ProviderId::default_instance("openai-compat");
        let line = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 160)]);
        assert!(line.contains(" openai-compat/gpt-5.6-sol "), "{line}");
        assert!(!line.contains("openai-compat/default"), "{line}");
    }

    #[test]
    fn startup_groups_metadata_with_readable_paths() {
        let paths = vec![
            Path::new("/home/alice/.bruh/AGENTS.md").to_path_buf(),
            Path::new("/work/AGENTS.md").to_path_buf(),
        ];
        let rows = startup(
            "test-model",
            Path::new("/home/alice/work"),
            Some(Path::new("/run/user/1000/bruh/daemon.sock")),
            Some(Path::new("/home/alice/.bruh/sessions/123.jsonl")),
            &paths,
            Some(Path::new("/home/alice")),
        );
        assert_eq!(
            text_of(&rows),
            concat!(
                "\n╭─ bruh v",
                env!("CARGO_PKG_VERSION"),
                "\n│ model         test-model\n│ directory     ~/work",
                "\n│ host          daemon unix:/run/user/1000/bruh/daemon.sock",
                "\n│ session       ~/.bruh/sessions/123.jsonl",
                "\n│ instructions  ~/.bruh/AGENTS.md\n│               /work/AGENTS.md",
                "\n╰─ :help for commands · Ctrl-D to quit\n"
            )
        );
        assert!(rows[1].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(rows[2].spans[1].style.add_modifier.contains(Modifier::DIM));
        assert_eq!(rows[2].spans[2].style, Style::default());
    }

    #[test]
    fn startup_without_session_or_instructions_omits_their_labels() {
        let text = text_of(&startup(
            "test-model",
            Path::new("/work"),
            None,
            None,
            &[],
            None,
        ));
        assert!(text.contains("│ model         test-model"));
        assert!(text.contains("│ directory     /work"));
        assert!(text.contains("│ host          embedded (this process)"));
        assert!(!text.contains("session"));
        assert!(!text.contains("instructions"));
    }

    #[test]
    fn context_file_paths_are_visible_at_startup() {
        let paths = vec![Path::new("/home/alice/work/AGENTS.md").to_path_buf()];
        let rows = context_files(&paths, Some(Path::new("/home/alice")));
        assert_eq!(text_of(&rows), "context  ~/work/AGENTS.md");
    }

    #[test]
    fn session_tokens_sit_immediately_right_of_the_working_directory() {
        let mut state = status_of(62_000, None);
        state.input = 53_000_000;
        state.output = 5_000_000;
        let line = text_of(&[status(
            &state,
            Tally::default(),
            (0, 0),
            "~/projects/bruh",
            80,
        )]);
        assert!(line.contains("~/projects/bruh · 53M↑|5M↓ · 62k"), "{line}");
    }

    #[test]
    fn a_working_directory_under_home_uses_a_tilde() {
        assert_eq!(
            pwd(
                Path::new("/home/alice/projects/bruh"),
                Some(Path::new("/home/alice"))
            ),
            "~/projects/bruh"
        );
        assert_eq!(
            pwd(Path::new("/home/alice"), Some(Path::new("/home/alice"))),
            "~"
        );
        assert_eq!(
            pwd(Path::new("/srv/bruh"), Some(Path::new("/home/alice"))),
            "/srv/bruh"
        );
    }

    #[test]
    fn file_paths_abbreviate_only_a_known_home_directory() {
        let home = Some(Path::new("/home/alice"));
        assert_eq!(
            pwd(Path::new("/home/alice/.bruh/sessions/one.jsonl"), home),
            "~/.bruh/sessions/one.jsonl"
        );
        for path in [
            "/home/alice-other/session.jsonl",
            "/srv/session.jsonl",
            "session.jsonl",
        ] {
            assert_eq!(pwd(Path::new(path), home), path);
        }
        let path = Path::new("/home/alice/session.jsonl");
        assert_eq!(pwd(path, None), "/home/alice/session.jsonl");
    }

    #[test]
    fn compact_status_uses_direction_arrows_and_unadorned_context() {
        let mut state = status_of(167_000, Some(272_000));
        state.input = 25_000_000;
        state.output = 81_000;
        let line = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 100)]);
        assert!(
            line.contains("~/work · 25M↑|81k↓ · 167k/272k 61%"),
            "{line}"
        );
        for obsolete in [" in", " out", "ctx", "(", ")"] {
            assert!(!line.contains(obsolete), "{obsolete}: {line}");
        }
        for width in 40..160 {
            let line = status(&state, Tally::default(), (0, 0), "~/work", width);
            assert_eq!(line.width(), width, "width {width}");
            assert!(text_of(&[line]).contains("167k/272k 61%"));
        }
    }

    #[test]
    fn the_status_line_shows_a_percentage_only_when_the_window_is_known() {
        let known = text_of(&[status(
            &status_of(179_000, Some(272_000)),
            Tally::default(),
            (0, 0),
            "~/work",
            40,
        )]);
        assert!(known.contains("179k/272k 65%"), "{known}");

        let unknown = text_of(&[status(
            &status_of(62_000, None),
            Tally::default(),
            (0, 0),
            "~/work",
            80,
        )]);
        assert!(unknown.ends_with(" · 62k "), "{unknown}");
        assert!(!unknown.contains('%'), "invented a percentage: {unknown}");
    }

    /// Calls and outputs are independent lines, so either can be printed as
    /// soon as its event arrives.
    #[test]
    fn a_call_and_its_output_carry_no_cross_reference() {
        let call = text_of(&[tool_start("sleep", r#"{"ms":5000}"#)]);
        assert!(call.starts_with("  ⠋ sleep"), "{call}");
        assert_eq!(
            text_of(&tool_end("slept 5000ms", false, 3)),
            "  ⎿ slept 5000ms"
        );
    }

    #[test]
    fn phase_segment_keeps_the_width_of_its_longest_label() {
        let labels: Vec<_> = [
            (Phase::Idle, (0, 0)),
            (Phase::AwaitingProvider, (0, 0)),
            (Phase::CheckingStop, (0, 0)),
            (Phase::RunningTools, (0, 1)),
            (Phase::RunningTools, (1, 2)),
        ]
        .into_iter()
        .map(|(phase, tools)| {
            let mut st = status_of(1_000, None);
            st.phase = phase;
            status(&st, Tally::default(), tools, "~/work", 80).spans[0]
                .content
                .to_string()
        })
        .collect();

        assert_eq!(
            labels,
            [
                " WAITING ",
                " PROVIDR ",
                " CHECKNG ",
                " TOOLCLL ",
                " TOOLCLL "
            ]
        );
    }

    #[test]
    fn phase_text_does_not_flash_to_another_colour() {
        let mut backgrounds = Vec::new();
        for phase in [
            Phase::Idle,
            Phase::AwaitingProvider,
            Phase::CheckingStop,
            Phase::RunningTools,
        ] {
            let mut st = status_of(1_000, None);
            st.phase = phase;
            let line = status(&st, Tally::default(), (0, 1), "~/work", 80);
            assert_eq!(
                line.spans[0].style.fg,
                Some(rgb(StatePalette::default().waiting.foreground)),
                "{phase:?}"
            );
            backgrounds.push(line.spans[0].style.bg);
        }
        let palette = StatePalette::default();
        assert_eq!(
            backgrounds,
            [
                Some(rgb(palette.waiting.background)),
                Some(rgb(palette.provider.background)),
                Some(rgb(palette.provider.background)),
                Some(rgb(palette.tool_call.background))
            ]
        );
    }

    #[test]
    fn the_status_line_uses_muted_tokyo_night_segments() {
        let palette = Palette::default();
        let line = status_with_palette(
            &status_of(1_000, None),
            Activity::default(),
            "~/work",
            80,
            &palette,
        );

        assert_eq!(
            line.spans[2].style,
            Style::default()
                .fg(rgb(palette.status.segment_foreground))
                .bg(rgb(palette.status.model_background))
        );
        assert_eq!(
            line.spans[4].style,
            Style::default()
                .fg(rgb(palette.status.segment_foreground))
                .bg(rgb(palette.status.effort_background))
        );
        assert_eq!(
            line.spans.last().unwrap().style,
            Style::default()
                .fg(rgb(palette.status.foreground))
                .bg(rgb(palette.status.background))
        );
    }

    #[test]
    fn a_custom_status_palette_reaches_every_semantic_segment() {
        let palette = Palette {
            status: StatusPalette {
                background: [1, 2, 3],
                foreground: [4, 5, 6],
                model_background: [7, 8, 9],
                effort_background: [10, 11, 12],
                segment_foreground: [13, 14, 15],
            },
            state: StatePalette {
                waiting: StateStylePalette {
                    foreground: [16, 17, 18],
                    background: [19, 20, 21],
                },
                provider: StateStylePalette {
                    foreground: [28, 29, 30],
                    background: [22, 23, 24],
                },
                tool_call: StateStylePalette {
                    foreground: [31, 32, 33],
                    background: [25, 26, 27],
                },
            },
            markdown: MarkdownPalette::default(),
            turns: TurnPalette::default(),
            agents: AgentPalette::default(),
        };
        let line = status_with_palette(&status_of(0, None), Activity::default(), "~", 80, &palette);

        assert_eq!(line.spans[0].style.fg, Some(rgb([16, 17, 18])));
        assert_eq!(line.spans[0].style.bg, Some(rgb([19, 20, 21])));
        assert_eq!(line.spans[2].style.fg, Some(rgb([13, 14, 15])));
        assert_eq!(line.spans[2].style.bg, Some(rgb([7, 8, 9])));
        assert_eq!(line.spans[4].style.bg, Some(rgb([10, 11, 12])));
        assert_eq!(line.spans.last().unwrap().style.fg, Some(rgb([4, 5, 6])));
        assert_eq!(line.spans.last().unwrap().style.bg, Some(rgb([1, 2, 3])));
    }

    /// With several calls in flight at once, how many are left is the thing a
    /// user is waiting on.
    #[test]
    fn a_batch_in_flight_shows_how_much_is_left() {
        let mut st = status_of(1_000, None);
        st.phase = Phase::RunningTools;
        let line = text_of(&[status(&st, Tally::default(), (1, 2), "~/work", 80)]);
        assert!(line.contains("tools 1/2"), "{line}");
    }

    /// One call is the ordinary case and `1/1` says nothing the label did not.
    #[test]
    fn a_single_call_is_not_dressed_up_as_progress() {
        let mut st = status_of(1_000, None);
        st.phase = Phase::RunningTools;
        let line = text_of(&[status(&st, Tally::default(), (0, 1), "~/work", 80)]);
        assert!(line.contains("TOOLCLL"), "{line}");
        // Not `0/1`. The provider/model pair has its own slash, so look for the
        // count rather than for the character.
        assert!(!line.contains("0/1"), "{line}");
    }

    /// The count belongs to the batch, so it says nothing between them.
    #[test]
    fn no_progress_is_shown_when_no_tools_are_running() {
        let mut st = status_of(1_000, None);
        st.phase = Phase::AwaitingProvider;
        let line = text_of(&[status(&st, Tally::default(), (2, 2), "~/work", 80)]);
        assert!(!line.contains("2/2"), "{line}");
    }

    /// The common line must not grow a "0 bg" that is always there and never
    /// means anything.
    #[test]
    fn the_status_line_says_nothing_about_tasks_when_there_are_none() {
        let line = text_of(&[status(
            &status_of(1_000, None),
            Tally::default(),
            (0, 0),
            "~/work",
            80,
        )]);
        assert!(!line.contains("bg"), "{line}");
        assert!(!line.contains("ready"), "{line}");
    }

    /// Running and collectable are different facts and the user can only act on
    /// one of them, so they are shown apart.
    #[test]
    fn running_and_collectable_tasks_are_shown_separately() {
        let both = text_of(&[status(
            &status_of(1_000, None),
            Tally {
                running: 2,
                ready: 1,
                ..Default::default()
            },
            (0, 0),
            "~/work",
            80,
        )]);
        assert!(both.contains("2 bg"), "{both}");
        assert!(both.contains("1 ready"), "{both}");

        // Nothing finished yet: no point offering something to collect.
        let running_only = text_of(&[status(
            &status_of(1_000, None),
            Tally {
                running: 2,
                ready: 0,
                ..Default::default()
            },
            (0, 0),
            "~/work",
            80,
        )]);
        assert!(running_only.contains("2 bg"), "{running_only}");
        assert!(!running_only.contains("ready"), "{running_only}");
    }

    #[test]
    fn a_zero_window_does_not_divide_by_zero() {
        let line = text_of(&[status(
            &status_of(0, Some(0)),
            Tally::default(),
            (0, 0),
            "~/work",
            80,
        )]);
        assert!(line.ends_with(" · 0 "), "{line}");
    }

    #[test]
    fn session_tokens_yield_to_context_before_the_bar_wraps() {
        let mut state = status_of(100, Some(200_000));
        state.input = 100;
        state.output = 10;
        let line = text_of(&[status(&state, Tally::default(), (0, 0), "~", 30)]);
        assert!(line.contains("100/200k 0%"), "{line}");
        assert!(!line.contains('↓'), "{line}");
        assert!(line.width() <= 30, "{line}");
    }

    #[test]
    fn the_status_line_keeps_context_separate_from_cumulative_input() {
        let mut state = status_of(62_000, None);
        state.input = 712_144;
        state.output = 9_600;
        let line = text_of(&[status(&state, Tally::default(), (0, 0), "~/work", 80)]);
        assert!(line.contains("712k↑|9.6k↓"), "{line}");
        assert!(line.ends_with(" · 62k "), "{line}");
        assert!(!line.contains("new"), "{line}");
        assert!(!line.contains("cached"), "{line}");
    }
}

/// Byte offset to break a line at, given a width in terminal columns.
///
/// Breaks after the last space that fits, so words survive; falls back to a
/// hard cut when a single token is wider than the terminal — a URL or a base64
/// blob must still make progress rather than buffer forever.
pub fn wrap_point(s: &str, width: usize) -> usize {
    // Printable ASCII is one column per byte, each its own grapheme, so the
    // common case needs no segmentation. Only the bytes up to the one that
    // overflows decide the point, and the byte after it when nothing fits.
    let bytes = s.as_bytes();
    let printable = |b: &u8| matches!(*b, b' '..=b'~');
    if bytes.len() <= width {
        if bytes.iter().all(printable) {
            return bytes.len();
        }
    } else if bytes[..=width].iter().all(printable)
        && (width > 0 || bytes.get(1).is_none_or(printable))
    {
        return if width == 0 {
            1
        } else {
            bytes[..width]
                .iter()
                .rposition(|&b| b == b' ')
                .map_or(width, |at| at + 1)
        };
    }
    graphemes_wrap_point(s, width)
}

fn graphemes_wrap_point(s: &str, width: usize) -> usize {
    let mut used = 0;
    let mut hard = 0;
    let mut space = None;
    for (at, grapheme) in s.grapheme_indices(true) {
        let next = at + grapheme.len();
        let columns = grapheme.width();
        if used + columns > width {
            // A glyph can itself be wider than the available row. Taking it is
            // the only way to make progress; ratatui will clip it if necessary.
            if hard == 0 {
                hard = next;
            }
            return space.unwrap_or(hard);
        }
        used += columns;
        hard = next;
        if grapheme.starts_with(' ') {
            space = Some(next);
        }
    }
    // No overflow: keep the complete line, including its last word. Callers
    // can discover whether a row fits without measuring the whole suffix first.
    s.len()
}

#[cfg(test)]
mod wrap_tests {
    use super::*;

    #[test]
    fn secondary_rows_keep_their_gutter_and_body_styles() {
        let gutter = dim();
        let body = Style::default()
            .fg(Color::Blue)
            .add_modifier(Modifier::BOLD);
        let line = Line::from(vec![
            Span::styled("  │ ", gutter),
            Span::styled("  alpha beta", body),
        ]);
        let rows = wrap_line(line.clone(), 12);
        assert_eq!(
            rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["  │   alpha", "  │ beta"],
        );
        for row in &rows {
            assert_eq!(row.spans[0], Span::styled("  │ ", gutter));
            assert_eq!(row.spans[1].style, body);
        }
        assert_eq!(wrap_line(line.clone(), 80), [line]);

        let rows = wrap_line(Line::from("  │     abc"), 8);
        assert_eq!(
            rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["  │     ", "  │ abc"],
        );
    }

    #[test]
    fn output_wraps_with_hanging_indentation_not_another_hook() {
        let style = Style::default().fg(ERROR).bg(Color::Blue);
        let rows = wrap_line(Line::styled("  ⎿ alpha beta gamma", style), 10);
        assert_eq!(
            rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["  ⎿ alpha", "    beta", "    gamma"],
        );
        assert!(rows.iter().all(|row| row.style == style));
        assert_eq!(
            wrap_line(Line::styled("    alpha beta", style), 10)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["    alpha", "    beta"],
        );
    }

    #[test]
    fn secondary_headings_and_metadata_keep_their_two_column_indent() {
        for (source, expected) in [
            (
                "  ❯ bash alpha beta gamma",
                vec!["  ❯ bash", "  alpha beta", "  gamma"],
            ),
            (
                "  step · 123k in · 15 out",
                vec!["  step · 123k", "  in · 15 out"],
            ),
            ("  done · 3 tools · 9s", vec!["  done · 3", "  tools · 9s"]),
        ] {
            let style = dim().bg(Color::Blue);
            let rows = wrap_line(Line::styled(source, style), 14);
            assert_eq!(
                rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
                expected
            );
            assert!(rows.iter().all(|row| row.style == style));
        }
        assert_eq!(
            wrap_line(Line::from("  alpha beta gamma"), 10)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["  alpha", "  beta", "  gamma"],
        );
    }

    #[test]
    fn tiny_secondary_gutters_leave_room_for_whole_body_graphemes() {
        for prefix in ["  │ ", "  ⎿ ", "    ", "  "] {
            for (body, widths) in [("abc", 1..=8), ("界e\u{301}👩‍💻", 2..=8)] {
                let line = OutputRow::from(Line::from(format!("{prefix}{body}")));
                for width in widths {
                    let layout: Vec<_> = WrappedRows::new(&line, width, 0).collect();
                    assert!(layout.iter().all(|(row, _)| row.width() <= width));
                    let mut from = prefix.len();
                    for (_, to) in &layout {
                        assert!(*to > from, "{prefix:?} at {width}");
                        assert!(body.is_char_boundary(*to - prefix.len()));
                        assert!(
                            body.grapheme_indices(true)
                                .any(|(at, _)| at == *to - prefix.len())
                                || *to == prefix.len() + body.len()
                        );
                        from = *to;
                    }
                    assert_eq!(layout.last().unwrap().1, prefix.len() + body.len());
                }
            }
        }
        assert_eq!(
            wrap_line(Line::from("  │ abc"), 2)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["│a", "│b", "│c"],
        );
    }

    #[test]
    fn secondary_wrap_endpoints_count_only_original_source_bytes() {
        let line = OutputRow::from(Line::from("  │ ab \u{301}cdefgh"));
        let rows: Vec<_> = WrappedRows::new(&line, 9, 0).collect();
        assert_eq!(rows[0].0.to_string(), "  │ ab \u{301}");
        assert_eq!(rows[0].1, "  │ ab \u{301}".len());
        let continued: Vec<_> = WrappedRows::new(&line, 80, rows[0].1).collect();
        assert_eq!(continued[0].0.to_string(), "  │ cdefgh");
        assert_eq!(continued[0].1, line.to_string().len());
    }

    #[test]
    fn a_pasted_combining_mark_on_a_space_is_not_split_off_by_word_wrapping() {
        let text = "ab \u{301}cdefgh";
        let cut = wrap_point(text, 5);
        assert_eq!(&text[..cut], "ab \u{301}");
        let wrapped = wrap_line(Line::from(text.to_owned()), 5);
        assert_eq!(wrapped[0].to_string(), "ab \u{301}");
    }

    #[test]
    fn breaks_after_the_last_space_that_fits() {
        let s = "hello world again";
        let at = wrap_point(s, 12);
        assert_eq!(&s[..at], "hello world ");
    }

    #[test]
    fn hard_cuts_a_token_wider_than_the_terminal() {
        // A URL with no spaces has to make progress or the tail grows forever.
        let s = "aaaaaaaaaaaaaaaaaaaa";
        assert_eq!(wrap_point(s, 8), 8);
    }

    #[test]
    fn wide_characters_are_counted_in_terminal_columns() {
        let s = "🦀🦀🦀🦀";
        let at = wrap_point(s, 2);
        // A crab occupies two columns, so exactly one fits.
        assert_eq!(&s[..at], "🦀");
    }

    #[test]
    fn never_splits_an_emoji_sequence() {
        let emoji = "👩‍💻";
        let s = format!("{emoji}{emoji}");
        let at = wrap_point(&s, emoji.width());
        assert_eq!(&s[..at], emoji);
    }

    #[test]
    fn a_string_shorter_than_the_width_is_taken_whole() {
        assert_eq!(wrap_point("short", 40), 5);
    }

    #[test]
    fn plain_ascii_breaks_where_measuring_every_grapheme_would() {
        for s in [
            "",
            " ",
            "a",
            "ab cd",
            "  lead",
            "trail  ",
            "a b c d e f",
            "word",
            "x y",
        ] {
            for width in 0..12 {
                assert_eq!(
                    wrap_point(s, width),
                    graphemes_wrap_point(s, width),
                    "{s:?} at {width}"
                );
            }
        }
        // Not one printable column each, or joined to what precedes them,
        // anywhere around the point.
        for s in [
            "a\tb c",
            "a\r\nb c",
            "ab\u{301}cd ef",
            "a b\u{301}cd",
            "ab \u{301}cdefgh",
            "abcdef\u{301}",
            "a\u{301}",
            "界 abc",
            "abc 界",
        ] {
            for width in 0..10 {
                assert_eq!(
                    wrap_point(s, width),
                    graphemes_wrap_point(s, width),
                    "{s:?} at {width}"
                );
            }
        }
    }
}

/// Which live buffer an arriving item corresponds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Streamed {
    Text,
    Reasoning,
    /// Never streams: user echoes, tool calls, tool results.
    Other,
}

pub fn kind_of(item: &pb::Entry) -> Streamed {
    match &item.kind {
        Some(Kind::Message(message)) if entry::role(message) == Role::Assistant => Streamed::Text,
        Some(Kind::Reasoning(_)) => Streamed::Reasoning,
        _ => Streamed::Other,
    }
}

/// The editor, queued preview and durable echo must agree about invisible
/// clipboard characters. Expand tabs before wrapping, from logical body column
/// zero, and show controls without ever handing them to a terminal as commands.
pub fn display_input(text: &str) -> String {
    let text = crate::input::normalize_newlines(text);
    let mut out = String::new();
    let mut col = 0;
    for grapheme in text.graphemes(true) {
        match grapheme {
            "\n" => {
                out.push('\n');
                col = 0;
            }
            "\t" => {
                let spaces = crate::input::grapheme_columns(grapheme, col);
                out.extend(std::iter::repeat_n(' ', spaces));
                col += spaces;
            }
            _ if grapheme.contains(char::is_control) => {
                for c in grapheme.chars() {
                    out.push(match c {
                        '\0'..='\u{1f}' => char::from_u32(0x2400 + c as u32).unwrap(),
                        '\u{7f}' => '\u{2421}',
                        _ => '\u{fffd}',
                    });
                    col += 1;
                }
            }
            _ => {
                // Orphan marks/joiners must not attach to our marker or an
                // expanded tab, which would put a valid input caret inside a
                // different display grapheme (and can move it off the row).
                if grapheme.width() == 0 {
                    out.push('◌');
                }
                out.push_str(grapheme);
                col += crate::input::grapheme_columns(grapheme, col);
            }
        }
    }
    out
}

/// The `> ` a prompt starts with, and the indent every later row lines up to.
pub const MARK: &str = "> ";
const CONT: &str = "  ";

/// The prompt as rows, and where the caret sits among them.
///
/// Wrapping rather than the horizontal scrolling this replaced: a window that
/// slides sideways hides the text either side of the caret, which is fine for a
/// shell one-liner and useless for the paragraph people actually type at an
/// agent. Rows are cheap now that the live region can grow.
///
/// `cursor` is a byte offset into `text`; the caret comes back as `(col, row)`
/// in terminal columns, including the two-column marker.
///
/// `max` bounds the rows returned. Past that the window follows the caret, so
/// a fifty-line paste is editable at both ends without the prompt eating the
/// screen.
pub fn prompt_rows(
    text: &str,
    cursor: usize,
    width: usize,
    max: usize,
) -> (Vec<Line<'static>>, (u16, u16)) {
    prompt_rows_dim(text, cursor, width, max, None)
}

/// [`prompt_rows`] with the bytes `dim` of `text` drawn dim: dictated words
/// that may still change.
pub fn prompt_rows_dim(
    text: &str,
    cursor: usize,
    width: usize,
    max: usize,
    dim: Option<std::ops::Range<usize>>,
) -> (Vec<Line<'static>>, (u16, u16)) {
    let dim = dim
        .filter(|r| {
            r.end <= text.len() && text.is_char_boundary(r.start) && text.is_char_boundary(r.end)
        })
        .map(|r| display_input(&text[..r.start]).len()..display_input(&text[..r.end]).len());
    // The editor stores original tabs/controls. Map its byte cursor through
    // exactly the same display projection as the complete buffer.
    let cursor = display_input(&text[..cursor]).len();
    let text = display_input(text);
    let text = text.as_str();
    let body = width.max(MARK.width() + 1) - MARK.width();
    let mut rows: Vec<(usize, &str)> = Vec::new();
    // Logical lines first, each wrapped in turn: a newline the user typed is a
    // break the renderer must not undo, and `wrap_point` only knows about width.
    for (at, line) in logical_lines(text) {
        let mut rest = line;
        let mut off = at;
        loop {
            let cut = wrap_point(rest, body);
            // Includes an empty logical line. Never scan the complete suffix
            // just to see whether this one row fits: large pastes become O(n²).
            if cut == 0 || cut == rest.len() {
                rows.push((off, rest));
                break;
            }
            rows.push((off, &rest[..cut]));
            off += cut;
            rest = &rest[cut..];
        }
    }

    // A full final row has no column left for an insertion caret. Give it a
    // continuation row instead of asking the backend to clamp onto the last
    // glyph. Do this at logical line ends too, before their explicit newline.
    if let Some(at) = rows.iter().position(|(off, s)| {
        *off + s.len() == cursor
            && s.width() == body
            && (cursor == text.len() || text[cursor..].starts_with('\n'))
    }) {
        rows.insert(at + 1, (cursor, ""));
    }

    // The row holding the caret is the last one that starts at or before it.
    let at = rows
        .iter()
        .rposition(|(off, _)| *off <= cursor)
        .unwrap_or(0);
    let col = MARK.width() + text[rows[at].0..cursor].width();

    // Follow the caret once there are more rows than there is room for.
    let from = at
        .saturating_sub(max.saturating_sub(1))
        .min(rows.len() - max.min(rows.len()));
    let shown: Vec<Line<'static>> = rows
        .iter()
        .enumerate()
        .skip(from)
        .take(max)
        .map(|(i, (off, s))| {
            let mark = if i == 0 { MARK } else { CONT };
            match &dim {
                Some(dim) if dim.start < off + s.len() && dim.end > *off => {
                    let a = dim.start.saturating_sub(*off).min(s.len());
                    let b = (dim.end - off).min(s.len());
                    Line::from(vec![
                        Span::raw(format!("{mark}{}", &s[..a])),
                        Span::styled(
                            s[a..b].to_string(),
                            Style::default().add_modifier(Modifier::DIM),
                        ),
                        Span::raw(s[b..].to_string()),
                    ])
                }
                _ => Line::from(format!("{mark}{s}")),
            }
        })
        .collect();

    (shown, (col as u16, (at - from) as u16))
}

/// Logical lines with their byte offsets, `split('\n')` keeping the offsets.
fn logical_lines(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        out.push((at, line));
        at += line.len() + 1;
    }
    out
}

/// A message typed while a turn was running, waiting for its own.
///
/// Indented past the prompt marker and dimmed, because it is not what is being
/// edited and not what is being answered: it is a promise the runtime made and
/// has not kept yet, and it should read as one.
/// A message from another agent, queued for the next step.
pub fn queued_from(
    from: &str,
    request: Option<u64>,
    reply: bool,
    body: &str,
    width: usize,
    palette: &AgentPalette,
) -> Line<'static> {
    let kind = match request {
        Some(id) => format!(" request #{id}: "),
        None if reply => " reply: ".to_string(),
        None => " note: ".to_string(),
    };
    let flat = display_input(body).replace('\n', " ");
    let room = width.saturating_sub(4 + from.width() + kind.width());
    Line::from(vec![
        Span::styled(clip_columns("  ⇢ ", width), Style::default().fg(TOOL)),
        Span::styled(from.to_string(), palette.style(from)),
        Span::styled(kind, dim()),
        Span::styled(clip_columns(flat.trim(), room), dim()),
    ])
}

pub fn queued(text: &str, width: usize) -> Line<'static> {
    // A browser activity block is data for the model, not lines of the
    // message (the block `<bruh-browser-activity>` the host appends).
    let text = text
        .rsplit_once("\n\n<bruh-browser-activity>\n")
        .filter(|(_, block)| block.contains("\n</bruh-browser-activity>\n"))
        .map_or(text, |(body, _)| body);
    let text = display_input(text);
    let mut lines = text.split('\n');
    let head = lines.next().unwrap_or("");
    let more = lines.count();
    let room = width.saturating_sub(4);
    let preview = if more == 0 {
        clip_columns(head, room)
    } else {
        let suffix = format!(" … (+{more} lines)");
        if suffix.width() <= room {
            format!("{}{suffix}", clip_columns(head, room - suffix.width()))
        } else {
            clip_columns(&format!("{head}{suffix}"), room)
        }
    };
    Line::from(vec![
        Span::styled(clip_columns("  ⇢ ", width), Style::default().fg(TOOL)),
        Span::styled(preview, dim()),
    ])
}

/// `+3 more queued`, when there are more than the region has room for.
pub fn queued_more(n: usize) -> Line<'static> {
    Line::styled(format!("  ⇢ +{n} more queued"), dim())
}

/// What has already been drawn from deltas, so an item is not drawn twice.
///
/// Two flags rather than one because a provider emits **every delta first and
/// its items afterwards, as a batch**. With a single flag the first item of the
/// batch consumes it and the second reprints what the deltas already drew.
#[derive(Default, Debug)]
pub struct Drawn {
    pub text: bool,
    pub reasoning: bool,
}

impl Drawn {
    pub fn mark(&mut self, dim: bool) {
        if dim {
            self.reasoning = true;
        } else {
            self.text = true;
        }
    }

    pub fn started(&self, dim: bool) -> bool {
        if dim { self.reasoning } else { self.text }
    }

    /// Did deltas already draw this item's kind during this response?
    ///
    /// A peek, not a take. One response can carry two text blocks — prose, a
    /// tool call, more prose — and their deltas arrive as one contiguous run
    /// before any item does, so both are already in scrollback. Consuming the
    /// flag made the first item swallow it and the second reprint a tail the
    /// user had already watched appear. Cleared by `finish_response`.
    pub fn needs_print(&mut self, item: &pb::Entry) -> bool {
        match kind_of(item) {
            Streamed::Text => !self.text,
            Streamed::Reasoning => !self.reasoning,
            Streamed::Other => true,
        }
    }

    /// One provider round trip is over: whatever streamed belonged to it.
    pub fn finish_response(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod drawn_tests {
    use super::*;
    use crate::tests::entry;
    use bruh_core::Item;

    fn reasoning() -> Item {
        Item::Reasoning {
            text: "t".into(),
            opaque: None,
        }
    }

    /// One response can be prose, a tool call, then more prose. Every delta
    /// arrives before any item, so both text blocks are already in scrollback
    /// by the time the batch lands — and the flag used to be consumed by the
    /// first item, so the second reprinted a tail the user had watched appear.
    #[test]
    fn two_text_blocks_in_one_response_are_not_reprinted() {
        let mut d = Drawn::default();
        d.mark(false); // deltas for the first block
        d.mark(false); // deltas for the second, same contiguous run

        assert!(!d.needs_print(&entry(&Item::assistant("first"))));
        assert!(d.needs_print(&entry(&Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            args: "{}".into(),
            opaque: None,
        })));
        assert!(
            !d.needs_print(&entry(&Item::assistant("second"))),
            "second text item reprinted what the deltas already drew"
        );
    }

    /// The flags belong to one round trip. The next response starts clean, or
    /// an item nothing streamed would be silently dropped.
    #[test]
    fn a_new_response_starts_clean() {
        let mut d = Drawn::default();
        d.mark(false);
        assert!(!d.needs_print(&entry(&Item::assistant("streamed"))));
        d.finish_response();
        assert!(
            d.needs_print(&entry(&Item::assistant("not streamed"))),
            "flags leaked into the next response"
        );
    }
    #[test]
    fn an_item_nothing_streamed_still_needs_printing() {
        let mut d = Drawn::default();
        assert!(d.needs_print(&entry(&Item::assistant("hi"))));
        assert!(d.needs_print(&entry(&Item::user("hi"))));
    }

    #[test]
    fn streamed_prose_is_not_printed_again() {
        let mut d = Drawn::default();
        d.mark(false);
        assert!(!d.needs_print(&entry(&Item::assistant("hi"))));
    }

    #[test]
    fn a_batch_does_not_let_one_item_consume_anothers_flag() {
        // The regression: reasoning and prose both stream, then both items
        // arrive together. With one shared flag the reasoning item ate it and
        // the message printed a second copy of the text.
        let mut d = Drawn::default();
        d.mark(true);
        d.mark(false);

        assert!(!d.needs_print(&entry(&reasoning())), "reasoning reprinted");
        assert!(
            !d.needs_print(&entry(&Item::assistant("hi"))),
            "prose reprinted"
        );
    }

    #[test]
    fn reasoning_suppressed_by_the_flag_does_not_silence_the_message() {
        // Without --think, reasoning deltas are dropped, so only prose streams.
        // The reasoning item must not consume the prose flag.
        let mut d = Drawn::default();
        d.mark(false);

        assert!(
            d.needs_print(&entry(&reasoning())),
            "reasoning item was swallowed"
        );
        assert!(
            !d.needs_print(&entry(&Item::assistant("hi"))),
            "prose reprinted"
        );
    }

    #[test]
    fn a_user_echo_always_prints() {
        let mut d = Drawn::default();
        d.mark(false);
        assert!(d.needs_print(&entry(&Item::user("typed"))));
    }

    #[test]
    fn tool_items_are_neither() {
        assert_eq!(
            kind_of(&entry(&Item::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                args: "{}".into(),
                opaque: None,
            })),
            Streamed::Other
        );
    }
}

/// The machine's phase as the leftmost Powerline segment.
///
/// Vim-style mode names: uppercase, fixed-width, and meaningful without colour.
/// Every label has one column of breathing room on each side and is exactly nine
/// columns, so transitions never move the segments beside it.
pub fn phase_label(phase: Phase) -> String {
    match phase {
        Phase::Idle | Phase::Unspecified => " WAITING ",
        Phase::AwaitingProvider => " PROVIDR ",
        Phase::RunningTools => " TOOLCLL ",
        Phase::CheckingStop => " CHECKNG ",
    }
    .into()
}

fn phase_palette(phase: Phase, palette: &StatePalette) -> StateStylePalette {
    match phase {
        Phase::Idle | Phase::Unspecified => palette.waiting,
        Phase::AwaitingProvider | Phase::CheckingStop => palette.provider,
        Phase::RunningTools => palette.tool_call,
    }
}

/// Fullscreen picker chrome is shared with sessions and MCP management.
pub fn picker_panel(frame: &mut ratatui::Frame, p: &crate::picker::Picker) {
    let subtitle = match p.heading_label() {
        Some((label, id)) => Line::from(vec![
            Span::raw(label),
            Span::styled(format!(" [{id}]"), dim()),
        ]),
        None => Line::styled(p.title(), crate::panel::muted()),
    };
    let area = crate::panel::shell_with_subtitle(
        frame,
        "Choose model",
        subtitle,
        crate::panel::hints(&[
            ("u", "quota"),
            ("↑↓/jk", "move"),
            ("→/l/Enter", "select"),
            ("←/h/Esc", "back"),
            ("q", "close"),
        ]),
    );
    crate::panel::list(frame, area, picker_rows(p), p.cursor());
}

/// The picker's rows, a model this account cannot use greyed out. Dim goes on
/// the span, not the line: `panel::list` keeps only spans, and a span's style
/// also survives the selection's highlight.
fn picker_rows(p: &crate::picker::Picker) -> Vec<Line<'static>> {
    p.rows()
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            if p.is_unavailable(i) {
                Line::from(Span::styled(row, dim()))
            } else if let Some((name, id)) = p.model_label(i) {
                Line::from(vec![
                    Span::raw(name.to_string()),
                    Span::styled(format!(" [{id}]"), dim()),
                ])
            } else {
                Line::raw(row)
            }
        })
        .collect()
}

/// An effort heading keeps its friendly name primary and its exact id dimmed.
fn picker_heading(p: &crate::picker::Picker) -> Line<'static> {
    match p.heading_label() {
        Some((label, id)) => Line::from(vec![
            Span::raw(format!(" {label}")),
            Span::styled(format!(" [{id}] "), dim()),
        ])
        .style(crate::panel::title()),
        None => Line::styled(format!(" {} ", p.title()), crate::panel::title()),
    }
}

/// The picker, as the whole live region: a title, the list, a hint.
pub fn picker(p: &crate::picker::Picker) -> Vec<Line<'static>> {
    let mut rows = vec![picker_heading(p)];
    for (i, item) in picker_rows(p).into_iter().enumerate() {
        let selected = i == p.cursor();
        // A marker rather than only colour: the selected row has to be findable
        // in a terminal whose theme has eaten whatever colour we picked.
        let marker = if selected { "❯ " } else { "  " };
        let mut style = if selected {
            crate::panel::selected()
        } else {
            Style::default()
        };
        if p.is_unavailable(i) {
            style = style.add_modifier(Modifier::DIM);
        }
        let mut spans = vec![Span::raw(marker)];
        spans.extend(item.spans);
        rows.push(Line::from(spans).style(style));
    }
    rows.push(Line::styled(
        "  ↑↓ move · ↵ select · esc back · u quota".to_string(),
        dim(),
    ));
    rows
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use crate::picker::Picker;

    fn rendered(p: &Picker) -> Vec<String> {
        picker(p)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn id(kind: &str) -> bruh_core::provider::ProviderId {
        bruh_core::provider::ProviderId::default_instance(kind)
    }

    fn two() -> Picker {
        let mut p = Picker::new(
            vec![id("anthropic"), id("openai-compat")],
            &id("openai-compat"),
        );
        p.set_models(&id("anthropic"), vec!["claude-sonnet-4-6".into()]);
        p.set_models(&id("openai-compat"), vec!["gpt-5.6-sol".into()]);
        p
    }

    #[test]
    fn draws_a_title_the_list_and_a_hint() {
        let rows = rendered(&two());
        assert_eq!(rows.len(), 4);
        assert!(rows[0].contains("provider"), "{rows:?}");
        assert!(rows[3].contains("esc"), "{rows:?}");
    }

    #[test]
    fn the_row_count_matches_what_the_viewport_was_sized_for() {
        // The live region is resized to `height()`. If rendering produces a
        // different number of rows, the picker is clipped or leaves a gap.
        let p = two();
        assert_eq!(picker(&p).len(), p.height() as usize);
    }

    #[test]
    fn catalog_names_are_primary_and_bracketed_ids_stay_dim_when_selected() {
        let mut p = Picker::new(vec![id("provider")], &id("provider"));
        p.set_catalog(
            &id("provider"),
            vec![crate::picker::ModelChoice {
                id: "opaque-id".into(),
                info: bruh_proto::pb::GetModelInfoResponse {
                    display_name: Some("Friendly [Preview]".into()),
                    ..Default::default()
                },
            }],
            Vec::new(),
        );
        p.key(crossterm::event::KeyCode::Enter);
        let live = picker(&p);
        assert_eq!(live[1].to_string(), "❯ Friendly [Preview] [opaque-id]");
        assert!(!live[1].spans[1].style.add_modifier.contains(Modifier::DIM));
        assert!(live[1].spans[2].style.add_modifier.contains(Modifier::DIM));

        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 12)).unwrap();
        let cell_dim = |buffer: &ratatui::buffer::Buffer, text: &str| {
            for y in 0..buffer.area.height {
                let line: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                if let Some(start) = line.find(text) {
                    let x = line[..start].chars().count() as u16;
                    return buffer[(x, y)].modifier.contains(Modifier::DIM);
                }
            }
            panic!("missing rendered label: {text}");
        };
        term.draw(|frame| picker_panel(frame, &p)).unwrap();
        assert!(!cell_dim(term.backend().buffer(), "Friendly"));
        assert!(cell_dim(term.backend().buffer(), "[opaque-id]"));

        p.key(crossterm::event::KeyCode::Enter);
        let live = picker(&p);
        assert_eq!(
            live[0].to_string(),
            " effort · provider/Friendly [Preview] [opaque-id] "
        );
        assert!(!live[0].spans[0].style.add_modifier.contains(Modifier::DIM));
        assert!(live[0].spans[1].style.add_modifier.contains(Modifier::DIM));
        term.draw(|frame| picker_panel(frame, &p)).unwrap();
        assert!(!cell_dim(term.backend().buffer(), "Friendly"));
        assert!(cell_dim(term.backend().buffer(), "[opaque-id]"));
    }

    #[test]
    fn an_unavailable_model_is_greyed_out_even_when_selected() {
        let mut p = Picker::new(vec![id("kimi-code")], &id("kimi-code"));
        p.set_catalog(
            &id("kimi-code"),
            vec![crate::picker::ModelChoice {
                id: "gemini-3.8-flash-tiered".into(),
                info: bruh_proto::pb::GetModelInfoResponse {
                    display_name: None,
                    ..Default::default()
                },
            }],
            vec![bruh_proto::pb::UnavailableModel {
                name: "Gemini 4 Argon".into(),
                reason: "Ultra plan only.".into(),
                ..Default::default()
            }],
        );
        p.key(crossterm::event::KeyCode::Enter);
        for selected in [false, true] {
            if selected {
                p.key(crossterm::event::KeyCode::Down);
            }
            let live = picker(&p);
            assert_eq!(
                live[2].to_string(),
                format!(
                    "{}Gemini 4 Argon · Ultra plan only.",
                    if selected { "❯ " } else { "  " }
                )
            );
            assert!(live[2].style.add_modifier.contains(Modifier::DIM));
            assert!(!live[1].style.add_modifier.contains(Modifier::DIM));

            // What the fullscreen panel actually draws, selection highlight included.
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
            term.draw(|frame| picker_panel(frame, &p)).unwrap();
            let buffer = term.backend().buffer();
            let row = |text: &str| {
                (0..buffer.area.height)
                    .find(|&y| {
                        (0..buffer.area.width)
                            .map(|x| buffer[(x, y)].symbol())
                            .collect::<String>()
                            .contains(text)
                    })
                    .unwrap()
            };
            let dimmed = |y: u16, text: &str| {
                let line: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect();
                let start = line.find(text).unwrap();
                let x = line[..start].chars().count() as u16;
                buffer[(x, y)].modifier.contains(Modifier::DIM)
            };
            let argon = row("Gemini 4 Argon");
            assert!(dimmed(argon, "Gemini"), "panel, selected={selected}");
            let flash = row("gemini-3.8-flash-tiered");
            assert!(!dimmed(flash, "gemini"), "selectable model stays normal");
        }
    }

    #[test]
    fn the_selection_is_marked_not_only_coloured() {
        // A terminal whose theme has eaten our colour still has to show which
        // row is selected.
        let rows = rendered(&two());
        assert!(rows[2].starts_with("❯ openai-compat"), "{rows:?}");
        assert!(rows[1].starts_with("  anthropic"), "{rows:?}");
    }
}

#[cfg(test)]
mod prompt_tests {
    use super::{MARK, prompt_rows};
    use crate::tests::entry;
    use unicode_width::UnicodeWidthStr;

    fn rows(text: &str, cursor: usize, width: usize, max: usize) -> (Vec<String>, (u16, u16)) {
        let (lines, caret) = prompt_rows(text, cursor, width, max);
        (
            lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect(),
            caret,
        )
    }

    #[test]
    fn a_wrapped_paste_keeps_its_editor_indentation_when_submitted() {
        let text = "alpha beta gamma delta\n\tnested words follow here\n";
        for width in 8..40 {
            let (draft, _) = super::prompt_rows(text, 0, width, usize::MAX);
            let echo: Vec<_> =
                super::item_lines(&entry(&bruh_core::Item::user(text)), false, width)
                    .into_iter()
                    .skip(1)
                    .flat_map(|line| super::wrap_row(line, width))
                    .map(|row| row.line)
                    .collect();
            let flatten = |rows: Vec<ratatui::text::Line<'static>>| {
                rows.into_iter()
                    .map(|row| row.to_string().trim_end().to_string())
                    .collect::<Vec<_>>()
            };
            assert_eq!(flatten(echo), flatten(draft), "width {width}");
        }
    }

    #[test]
    fn a_pasted_final_blank_line_survives_the_durable_echo() {
        let text = "code\n\n";
        let echo = super::item_lines(&entry(&bruh_core::Item::user(text)), false, 80);
        assert_eq!(
            echo.iter()
                .skip(1)
                .map(|row| row.to_string())
                .collect::<Vec<_>>(),
            ["> code", "  ", "  "]
        );
    }

    #[test]
    fn orphan_marks_do_not_attach_to_expanded_tabs_or_push_the_caret_off_screen() {
        for mark in ["\u{301}", "\u{200d}", "\u{fe0f}"] {
            let text = format!("\t{mark}\n");
            assert_eq!(super::display_input(&text), format!("    ◌{mark}\n"));
            let (shown, (col, row)) = rows(&text, 1, 4, 10);
            assert!(
                (col as usize) < 4 && (row as usize) < shown.len(),
                "{shown:?}"
            );
            assert!(shown.iter().all(|line| line.width() <= 4), "{shown:?}");
        }
    }

    #[test]
    fn clipboard_projection_keeps_tabs_controls_and_unicode_in_agreement() {
        let text = "head\r\n\t日本\t👩‍💻e\u{0301}\tX\r\n\u{1b}[31mred\u{7f}\u{85}";
        let shown = "head\n    日本    👩‍💻e\u{0301} X\n␛[31mred␡�";
        assert_eq!(super::display_input(text), shown);
        let normalized = crate::input::normalize_newlines(text);
        let (rows, caret) = rows(&normalized, normalized.len(), 80, 10);
        assert_eq!(
            rows,
            ["> head", "      日本    👩‍💻e\u{0301} X", "  ␛[31mred␡�"]
        );
        assert_eq!(caret, (12, 2));
        let echo = super::item_lines(&entry(&bruh_core::Item::user(text)), false, 80);
        assert_eq!(
            echo.iter()
                .skip(1)
                .map(|row| row.to_string())
                .collect::<Vec<_>>(),
            rows
        );
        for cursor in 0..=normalized.len() {
            if !normalized.is_char_boundary(cursor) {
                continue;
            }
            let (_, (col, row)) = super::prompt_rows(&normalized, cursor, 80, 10);
            assert_eq!(
                col as usize,
                2 + super::display_input(&normalized[..cursor])
                    .rsplit('\n')
                    .next()
                    .unwrap()
                    .width()
            );
            assert_eq!(row as usize, normalized[..cursor].matches('\n').count());
        }
    }

    #[test]
    fn large_clipboard_layout_does_not_freeze_the_editor() {
        let text = "clipboard-token ".repeat(16_000);
        // CPU time of this thread, not wall time: a loaded machine can stall a
        // test for seconds without the layout having done any more work.
        let cpu = || {
            let mut now = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) },
                0
            );
            std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
        };
        let start = cpu();
        let (shown, caret) = rows(&text, text.len(), 80, 8);
        assert_eq!(shown.len(), 8);
        assert!(caret.0 < 80 && caret.1 < 8);
        let echo = super::wrap_line(ratatui::text::Line::from(text), 80);
        assert_eq!(
            echo.iter()
                .map(|row| row.to_string().split_whitespace().count())
                .sum::<usize>(),
            16_000
        );
        assert!(
            cpu() - start < std::time::Duration::from_secs(5),
            "layout took {:?} of CPU",
            cpu() - start
        );
    }

    #[test]
    fn full_width_paste_leaves_an_in_bounds_insertion_caret() {
        let text = "abcdefgh";
        let (rows, caret) = rows(text, text.len(), 10, 4);
        assert_eq!(rows, ["> abcdefgh", "  "]);
        assert_eq!(caret, (2, 1));
    }

    #[test]
    fn queued_agent_kinds_keep_the_prefix_palette_and_dimmed_body() {
        let palette = super::AgentPalette::default();
        for (request, reply, label) in [
            (None, false, " note: "),
            (None, true, " reply: "),
            (Some(4), false, " request #4: "),
        ] {
            let line = super::queued_from("child", request, reply, "CI\nis green", 80, &palette);
            assert_eq!(line.to_string(), format!("  ⇢ child{label}CI is green"));
            assert_eq!(line.spans[0].content, "  ⇢ ");
            assert_eq!(line.spans[1].style, palette.style("child"));
            assert_eq!(line.spans[2].style, super::dim());
            assert_eq!(line.spans[3].style, super::dim());

            let clipped = super::queued_from("child", request, reply, "long body", 24, &palette);
            assert!(clipped.width() <= 24, "{clipped:?}");
        }
    }

    #[test]
    fn queued_multiline_paste_admits_that_the_rest_is_hidden() {
        let row = super::queued("first\nsecond\nthird", 40).to_string();
        assert_eq!(row, "  ⇢ first … (+2 lines)");
        for width in 4..40 {
            let row = super::queued("日本".repeat(40).as_str(), width).to_string();
            assert!(row.width() <= width, "{width}: {row}");
        }
    }

    #[test]
    fn a_short_prompt_is_one_row_with_the_marker() {
        let (rows, caret) = rows("hello", 5, 40, 10);
        assert_eq!(rows, ["> hello"]);
        assert_eq!(caret, (7, 0));
    }

    /// The reason wrapping replaced a sliding window: text either side of the
    /// caret stays on screen instead of scrolling out of reach.
    #[test]
    fn a_long_line_wraps_instead_of_scrolling_sideways() {
        let text = "one two three four five six seven eight";
        let (rows, _) = rows(text, text.len(), 20, 10);
        assert!(rows.len() > 1, "{rows:?}");
        for row in &rows {
            assert!(row.width() <= 20, "{row:?} is wider than the terminal");
        }
        // Every word survives the break.
        let joined: String = rows.iter().map(|r| r[2..].to_string()).collect();
        assert_eq!(joined.split_whitespace().count(), 8, "{rows:?}");
    }

    #[test]
    fn wide_text_wraps_to_the_terminals_column_width() {
        let text = "日本日本日本";
        let (rows, caret) = rows(text, text.len(), 8, 10);
        assert_eq!(rows, ["> 日本日", "  本日本", "  "]);
        assert_eq!(caret, (2, 2));
        assert!(rows.iter().all(|row| row.width() <= 8), "{rows:?}");
    }

    /// A newline the user typed is a break the renderer must not undo.
    #[test]
    fn typed_newlines_are_kept_and_only_the_first_row_is_marked() {
        let (rows, caret) = rows("one\ntwo", 7, 40, 10);
        assert_eq!(rows, ["> one", "  two"]);
        // Second row, three characters in, past the two-column indent.
        assert_eq!(caret, (5, 1));
    }

    /// Past the budget the window follows the caret, so both ends of a long
    /// paste are reachable.
    #[test]
    fn more_rows_than_room_scroll_under_the_caret() {
        let text = "a\nb\nc\nd\ne\nf";
        let (rows, caret) = rows(text, text.len(), 40, 3);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows.last().unwrap(), "  f", "{rows:?}");
        assert_eq!(caret.1, 2, "caret should be on the last visible row");

        // And at the top, the first row is the one carrying the marker.
        let (rows, caret) = super::prompt_rows(text, 0, 40, 3);
        assert!(
            rows[0]
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .starts_with(MARK),
            "{rows:?}"
        );
        assert_eq!(caret, (2, 0));
    }

    /// Wide glyphs are measured in columns or the caret drifts by one per
    /// character: CJK is two columns, a combining mark is none.
    #[test]
    fn the_caret_is_measured_in_columns_not_characters() {
        let (_, caret) = rows("日本", "日本".len(), 40, 10);
        assert_eq!(
            caret.0,
            (MARK.width() + 4) as u16,
            "two ideographs are four columns"
        );

        let text = "e\u{0301}";
        let (_, caret) = rows(text, text.len(), 40, 10);
        assert_eq!(
            caret.0,
            (MARK.width() + 1) as u16,
            "a combining accent adds no column"
        );
    }

    /// The bug this shape exists to prevent: a break point one column narrower
    /// than a trailing double-width glyph. Cutting by column landed inside the
    /// glyph, the slice never shrank, and the TUI froze. Any hang here is that.
    #[test]
    fn a_trailing_wide_glyph_cannot_stall_the_wrap() {
        for width in 0..8 {
            for text in ["日", "a日", "日本", "x日本語", "🙂", "a🙂", "日\n本"] {
                for cursor in 0..=text.len() {
                    if !text.is_char_boundary(cursor) {
                        continue;
                    }
                    let (rows, _) = rows(text, cursor, width, 4);
                    assert!(rows.len() <= 4, "{rows:?} for width {width}");
                }
            }
        }
    }

    #[test]
    fn an_empty_prompt_is_still_a_row_to_put_the_caret_on() {
        let (rows, caret) = rows("", 0, 40, 10);
        assert_eq!(rows, ["> "]);
        assert_eq!(caret, (2, 0));
    }
}
