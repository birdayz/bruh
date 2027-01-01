//! The terminal's state: the transcript's blocks, where it is scrolled, what
//! is selected, the composer and the status. Folds the protocol's news in
//! and the human's keys and mouse; draws nothing (see `draw`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use bruh_tui::Palette;
use bruh_tui::kit::{self, Input, Places, Severity};
use bruh_tui::link::{self, Change, News};
use bruh_tui::names;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use tachyonfx::{Effect, Interpolation, fx};
use unicode_segmentation::UnicodeSegmentation;

use crate::blocks::{Block, Ctx, Kind, Layout, Nested, Origin, Tool};
use crate::commands::{self, Command, Panel};
use crate::composer::Composer;
use crate::sidebar::Sidebar;
use crate::theme;
use crate::wrap;

/// Columns left of the content: a bar, a space.
pub const GUTTER: u16 = 2;
/// Columns right of it: a space, the scrollbar.
pub const RIGHT: u16 = 2;
/// Leave at least 68 columns for the conversation beside a 44-column panel.
const PANEL_SPLIT_MIN: u16 = 112;

/// Two clicks this close together on one cell are a double click.
const MULTI_CLICK: Duration = Duration::from_millis(400);
/// Wheel events closer than this are a high-resolution wheel's: a row each.
const FINE_WHEEL: Duration = Duration::from_millis(12);
/// Rows a coarse wheel notch scrolls.
const NOTCH: i64 = 3;
/// How long a toast stays on the status bar.
const TOAST: Duration = Duration::from_millis(2_200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Composer,
    Transcript,
}

/// Where the transcript is scrolled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    /// Following its end.
    Tail,
    /// This block's row at the top.
    At(usize, usize),
}

/// A cell of the transcript: a block's row, a column of its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub block: usize,
    pub row: usize,
    pub col: usize,
}

/// A selection edge before a reflow. Decorations have no source text.
enum SelectionEdge {
    Text {
        block: usize,
        logical: u32,
        byte: usize,
        text: String,
    },
    Decoration(Pos),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Pos,
    pub head: Pos,
}

impl Selection {
    pub fn ordered(&self) -> (Pos, Pos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// What a click on a marker does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marker {
    /// A message's fenced code block.
    CopyRun(usize, usize),
    CopyBlock(usize),
    Toggle(usize),
}

/// Where things were drawn last: what a click lands on.
#[derive(Default)]
pub struct FrameMap {
    pub transcript: Rect,
    pub content_x: u16,
    /// The block and row on each of the transcript's screen rows.
    pub rows: Vec<Option<(usize, usize)>>,
    pub markers: Vec<(Rect, Marker)>,
    pub below: Option<Rect>,
    pub composer: Rect,
    pub sidebar: Rect,
    pub pill: Rect,
    pub toast: Rect,
}

/// What an effect is drawn over.
pub enum Target {
    /// Rows `from..to` of a block, by its id.
    Block { id: u64, from: usize, to: usize },
    /// The status bar's phase pill.
    Pill,
    /// The status bar's toast.
    Toast,
    /// The open panel's card.
    Overlay,
}

pub struct Anim {
    pub target: Target,
    pub effect: Effect,
}

/// What the key and mouse handlers ask of the loop, which holds the
/// connection and the terminal.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Submit(String),
    Fork,
    Browser,
    BrowserProfile(Option<String>),
    SelectSession {
        generation: u64,
        path: PathBuf,
    },
    /// Stop the running turn or cancel idle maintenance.
    Stop,
    /// Enter in the empty composer: retry if disconnected.
    RetryConnection,
    Quit,
    QuitStop,
    QuitBackground,
    Copy(String),
    ToggleMouse,
    /// Paint every cell again.
    Redraw,
    /// Open a panel over the transcript.
    Open(Panel),
    /// A `:` command for the root's queue or the session.
    Command(Command),
    /// A `:` command a plugin answers.
    Plugin(String),
    /// Shift-Tab: the model's next effort.
    CycleEffort,
}

#[derive(Default)]
pub struct Quit {
    /// Quitting once the running turn has stopped.
    pub requested: bool,
    /// Asking whether to leave the turn to the daemon.
    pub prompt: bool,
}

/// What the status bar shows.
pub struct Status {
    pub phase: pb::Phase,
    pub provider: ProviderId,
    pub model: String,
    pub effort: String,
    pub cost: pb::Cost,
    pub context: Option<u64>,
    pub window: Option<u64>,
    pub cwd: String,
    /// The tool the root is running.
    pub activity: Option<String>,
}

/// What goes on beside the conversation, as the host last said: read again
/// for every frame.
#[derive(Default)]
pub struct Beside {
    pub agents: Vec<pb::AgentStatus>,
    pub tasks: pb::TaskTally,
    /// The remote computer the root's calls run on.
    pub computer: Option<pb::ExecutionTarget>,
    /// The queue, and the settings asked for.
    pub inbox: pb::InboxSnapshot,
    pub plugins: Vec<pb::PluginStatusInfo>,
    /// The plugins' `:` commands.
    pub commands: Vec<String>,
}

/// What the blocks are laid out with.
pub struct Look {
    pub places: Places,
    pub palette: Palette,
}

#[derive(Default)]
struct Clicks {
    at: Option<(Instant, u16, u16)>,
    count: u8,
}

mod search;
mod viewing;

pub struct App {
    viewing: Option<viewing::Viewing>,
    pub search: Option<search::Search>,
    pub blocks: Vec<Block>,
    next_id: u64,
    /// Tool calls' blocks, by call id.
    tools: HashMap<String, usize>,
    /// The draft assistant block, until its settled entry arrives.
    streaming: Option<usize>,
    /// The draft reasoning block, until its settled entry arrives.
    thinking: Option<usize>,
    /// Its row count as last drawn: new rows fade in.
    pub stream_rows: usize,
    /// The last human turn's number.
    turn: usize,
    /// The first shown turn's number less one: earlier history numbers
    /// down from it.
    window_turn: usize,
    pub look: Look,
    pub previous_dir: Option<std::path::PathBuf>,
    pub status: Status,
    pub beside: Beside,
    pub connection: link::ConnectionState,
    /// What went wrong, in full; the panel shares it.
    pub diagnostics: Arc<Mutex<kit::Diagnostics>>,
    /// The running turn's first error.
    turn_failed: Option<String>,
    pub title: Option<String>,
    pub(crate) title_revision: u64,
    pub(crate) name_saves: names::Saves,
    pub composer: Composer,
    session_drafts: HashMap<PathBuf, Composer>,
    pub switching: bool,
    pub focus: Focus,
    pub focused: Option<usize>,
    pub scroll: Scroll,
    /// The first and last rows drawn.
    pub top: (usize, usize),
    pub bottom: (usize, usize),
    /// The content's width and the transcript's height, as last drawn.
    pub width: usize,
    pub height: usize,
    /// Rows a wheel asked for and the next frames still have to scroll.
    pub pending_scroll: i64,
    last_wheel: Option<Instant>,
    pub selection: Option<Selection>,
    /// Where a press started: a drag selects from it.
    press: Option<Pos>,
    /// The press was a click with no drag so far.
    clicked: bool,
    /// This press made a selection (a drag, a double or triple click): its
    /// release copies it.
    selecting: bool,
    /// Dragging past an edge: scroll that way while held.
    pub autoscroll: i64,
    clicks: Clicks,
    pub anims: Vec<Anim>,
    pub fx_clock: Instant,
    pub toast: Option<(String, Instant)>,
    pub message: Option<String>,
    /// Who recognises dictated speech (`docs/specs/speech.md`); none: no
    /// dictation in this terminal.
    pub speech: Option<std::sync::Arc<dyn bruh_speech::Dictate>>,
    /// A dictation writing into the composer.
    pub dictation: Option<bruh_tui::dictation::Dictating>,
    pub progress: Option<String>,
    pub running_turn: Option<u64>,
    pub turn_started: Option<Instant>,
    turn_base: pb::Cost,
    turn_tools: usize,
    pub mouse: bool,
    pub hover: Option<usize>,
    /// Output arrived below while scrolled up.
    pub unseen: bool,
    pub map: FrameMap,
    pub dirty: bool,
    /// The spinner's frame.
    pub frame: usize,
    /// Initial history is in: blocks from now on are new, and fade in.
    pub live: bool,
    pub quit: Quit,
    /// A turn failed: whether its provider wants a login is still to ask.
    pub sign_in_due: bool,
    /// An earlier provider can still be answering until this selection completes.
    pending_setup: Option<(u64, String)>,
    pub setup_greeting: Option<String>,
    /// Human turns this terminal sent, for the exit summary.
    pub sent: usize,
    /// The panel open over the transcript.
    pub overlay: Option<crate::overlay::Host>,
    pub sidebar: Sidebar,
    pub panel_open: bool,
    pub panel_overlay: bool,
    /// Painted before the conversation is open: nothing in it is real yet.
    pub opening: bool,
    /// Tab's place among the `:` command completions.
    pub completion: Option<(String, usize)>,
}

pub struct Seed {
    pub provider: ProviderId,
    pub model: String,
    pub effort: Option<String>,
    pub cwd: std::path::PathBuf,
    pub home: Option<std::path::PathBuf>,
    pub cost: pb::Cost,
    pub status: pb::AgentStatus,
    pub palette: Palette,
}

/// The layout of block `i`, laid out as its neighbour needs.
pub fn layout_of<'a>(
    blocks: &'a mut [Block],
    i: usize,
    look: &Look,
    width: usize,
    frame: usize,
) -> &'a Layout {
    let after_tool = i > 0 && blocks[i - 1].is_tool();
    let ctx = Ctx {
        width,
        places: &look.places,
        palette: &look.palette,
        frame,
        after_tool,
    };
    blocks[i].layout(&ctx)
}

/// Find the wrapped row holding a source position. A wrapping space can
/// disappear from the display; use its nearest row on the selected side.
fn source_row(layout: &Layout, logical: u32, byte: usize, end: bool) -> Option<usize> {
    let mut last = None;
    for (i, row) in layout
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.logical == logical)
    {
        let (from, through) = (row.src.0 as usize, row.src.1 as usize);
        if end {
            if byte <= from {
                return last.or(Some(i));
            }
            if byte <= through {
                return Some(i);
            }
        } else if byte <= from || byte < through {
            return Some(i);
        }
        last = Some(i);
    }
    last
}

fn screen_cell(layout: &Layout, block: usize, logical: u32, byte: usize, end: bool) -> Option<Pos> {
    let text = layout.logical.get(logical as usize)?;
    let row = source_row(layout, logical, byte, end)?;
    let r = &layout.rows[row];
    let from = r.src.0 as usize;
    let through = byte.clamp(from, r.src.1 as usize);
    let col = usize::from(r.col) + wrap::width(text.get(from..through)?);
    Some(Pos {
        block,
        row,
        col: if end {
            col.saturating_sub(1).max(r.col as usize)
        } else {
            col
        },
    })
}

fn origin_of(message: &pb::Message) -> Option<Origin> {
    match message.origin.as_known() {
        Some(pb::message::Origin::ORIGIN_RUNTIME) => Some(Origin::Runtime),
        Some(pb::message::Origin::ORIGIN_COMPACTION) => Some(Origin::Compaction),
        Some(pb::message::Origin::ORIGIN_AGENT) => Some(Origin::Agent),
        _ => None,
    }
}

fn is_assistant(message: &pb::Message) -> bool {
    message.role.as_known() == Some(pb::message::Role::ROLE_ASSISTANT)
}

fn is_human(entry: &pb::Entry) -> bool {
    matches!(&entry.kind, Some(link_kind::Message(m)) if !is_assistant(m) && origin_of(m).is_none())
}

mod link_kind {
    pub use bruh_proto::pb::__buffa::oneof::entry::Kind::*;
}

impl App {
    pub fn new(mut seed: Seed) -> Self {
        // Inline code in the theme's soft cyan, not the terminal's green.
        if seed.palette.markdown.code.is_none() {
            seed.palette.markdown.code = Some([125, 207, 255]);
        }
        let pwd = kit::pwd(&seed.cwd, seed.home.as_deref());
        let places = Places {
            cwd: Some(seed.cwd.clone()),
            home: seed.home.clone(),
            agents: seed.palette.agents.clone(),
            markdown: seed.palette.markdown.clone(),
        };
        let mut app = App {
            viewing: None,
            search: None,
            blocks: Vec::new(),
            next_id: 0,
            tools: HashMap::new(),
            streaming: None,
            thinking: None,
            stream_rows: 0,
            turn: 0,
            window_turn: 0,
            previous_dir: None,
            look: Look {
                places,
                palette: seed.palette,
            },
            status: Status {
                phase: pb::Phase::PHASE_IDLE,
                provider: seed.provider,
                model: seed.model,
                effort: seed.effort.unwrap_or_else(|| "default".into()),
                cost: seed.cost,
                context: None,
                window: None,
                cwd: pwd,
                activity: None,
            },
            beside: Beside::default(),
            connection: link::ConnectionState::Connected,
            diagnostics: Arc::default(),
            turn_failed: None,
            title: None,
            title_revision: 0,
            name_saves: names::Saves::new(None),
            composer: Composer::default(),
            session_drafts: HashMap::new(),
            switching: false,
            focus: Focus::Composer,
            focused: None,
            scroll: Scroll::Tail,
            top: (0, 0),
            bottom: (0, 0),
            width: 80,
            height: 24,
            pending_scroll: 0,
            last_wheel: None,
            selection: None,
            press: None,
            clicked: false,
            selecting: false,
            autoscroll: 0,
            clicks: Clicks::default(),
            anims: Vec::new(),
            fx_clock: Instant::now(),
            toast: None,
            message: None,
            progress: None,
            running_turn: None,
            turn_started: None,
            turn_base: pb::Cost::default(),
            turn_tools: 0,
            mouse: true,
            hover: None,
            unseen: false,
            map: FrameMap::default(),
            dirty: true,
            frame: 0,
            live: false,
            quit: Quit::default(),
            sign_in_due: false,
            pending_setup: None,
            setup_greeting: None,
            sent: 0,
            overlay: None,
            speech: None,
            dictation: None,
            sidebar: Sidebar::default(),
            panel_open: false,
            panel_overlay: false,
            opening: false,
            completion: None,
        };
        app.status_update(&seed.status, false);
        app.running_turn = seed.status.running_turn;
        if app.running_turn.is_some() {
            app.turn_started = Some(Instant::now());
            app.turn_base = app.status.cost.clone();
        }
        app
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn layout(&mut self, i: usize) -> &Layout {
        layout_of(&mut self.blocks, i, &self.look, self.width, self.frame)
    }

    fn rows_of(&mut self, i: usize) -> usize {
        self.layout(i).rows.len()
    }

    // ---------------------------------------------------------------- history

    /// Blocks for `items`, numbering human turns after `first_turn`.
    fn build(
        &mut self,
        items: &[pb::Entry],
        first_turn: usize,
        live_tail: bool,
        speaker: Option<&pb::AgentStatus>,
    ) -> (Vec<Block>, HashMap<String, usize>, usize) {
        let mut out: Vec<Block> = Vec::new();
        let mut tools: HashMap<String, usize> = HashMap::new();
        let mut turn = first_turn;
        let mut tail_start = 0;
        if let Some(agent) = speaker {
            let heading = kit::view_heading(
                agent,
                &self.look.palette.agents,
                self.look.places.home.as_deref(),
            );
            out.push(Block::new(
                self.id(),
                Kind::Note {
                    rows: vec![heading],
                    gap: false,
                },
            ));
        }
        for entry in items {
            if entry.failed_attempt == Some(true) {
                continue;
            }
            let kind = match &entry.kind {
                Some(link_kind::Message(m)) if is_assistant(m) => {
                    if m.text.trim().is_empty() {
                        continue;
                    }
                    if let Some(agent) = speaker {
                        let style = self.look.palette.agents.style(&agent.name);
                        out.push(Block::new(
                            self.id(),
                            Kind::Note {
                                rows: vec![Line::styled(agent.name.clone(), style)],
                                gap: true,
                            },
                        ));
                    }
                    Kind::Assistant {
                        text: m.text.clone(),
                        streaming: false,
                    }
                }
                Some(link_kind::Message(m)) => {
                    let origin = origin_of(m);
                    if origin.is_none() {
                        turn += 1;
                        tail_start = out.len() + 1;
                    }
                    Kind::User {
                        text: m.text.clone(),
                        turn,
                        origin,
                        activity: origin
                            .is_none()
                            .then(|| m.browser_activity.as_option().cloned())
                            .flatten(),
                    }
                }
                Some(link_kind::Reasoning(r)) => {
                    if r.text.trim().is_empty() {
                        continue;
                    }
                    Kind::Reasoning {
                        text: r.text.clone(),
                        streaming: false,
                        ms: r.thinking_ms,
                    }
                }
                Some(link_kind::ToolCall(call)) => {
                    tools.insert(call.id.clone(), out.len());
                    Kind::Tool(Box::new(Tool::new(call.name.clone(), call.args.clone())))
                }
                Some(link_kind::ToolResult(result)) => {
                    if let Some(&at) = tools.get(&result.id)
                        && let Kind::Tool(tool) = &mut out[at].kind
                    {
                        tool.result = Some((**result).clone());
                        continue;
                    }
                    let mut tool = Tool::new("tool".into(), String::new());
                    tool.result = Some((**result).clone());
                    Kind::Tool(Box::new(tool))
                }
                None => continue,
            };
            let id = self.id();
            out.push(Block::new(id, kind));
        }
        // Unanswered calls in finished turns stopped without a result.
        let finished = if live_tail { tail_start } else { out.len() };
        for block in &mut out[..finished] {
            if let Kind::Tool(tool) = &mut block.kind
                && tool.result.is_none()
            {
                tool.stopped = true;
            }
        }
        (out, tools, turn)
    }

    /// The conversation as a connection gave it: `human_turns` human inputs
    /// in all, some before `items`.
    pub fn load(&mut self, items: &[pb::Entry], human_turns: usize) {
        let shown = items.iter().filter(|e| is_human(e)).count();
        self.window_turn = human_turns.saturating_sub(shown);
        let (blocks, tools, turn) =
            self.build(items, self.window_turn, self.running_turn.is_some(), None);
        self.map = FrameMap::default();
        self.restore_input();
        *self.root_blocks() = blocks;
        self.tools = tools;
        self.turn = turn;
        self.streaming = None;
        self.thinking = None;
        self.scroll = Scroll::Tail;
        self.selection = None;
        self.focused = None;
        self.dirty = true;
    }

    /// History from before what was loaded, now arrived.
    pub fn prepend(&mut self, items: &[pb::Entry]) {
        let human = items.iter().filter(|e| is_human(e)).count();
        let first = self.window_turn.saturating_sub(human);
        let (mut blocks, tools, _) = self.build(items, first, false, None);
        self.window_turn = first;
        let shift = blocks.len();
        if shift == 0 {
            return;
        }
        for index in self.tools.values_mut() {
            *index += shift;
        }
        self.tools.extend(tools);
        let bump = |at: &mut Option<usize>| {
            if let Some(at) = at {
                *at += shift;
            }
        };
        bump(&mut self.streaming);
        bump(&mut self.thinking);
        blocks.append(self.root_blocks());
        *self.root_blocks() = blocks;
        if self.viewing.is_some() {
            return;
        }
        if let Some(search) = &mut self.search {
            search.prepend(shift);
        }
        bump(&mut self.focused);
        bump(&mut self.hover);
        if let Scroll::At(b, r) = self.scroll {
            self.scroll = Scroll::At(b + shift, r);
        }
        self.top.0 += shift;
        self.bottom.0 += shift;
        self.selection = None;
        self.press = None;
        self.map = FrameMap::default();
        self.dirty = true;
    }

    /// A replacement snapshot: after falling behind, a reconnect, a switch.
    pub fn recover(&mut self, recovery: &link::Recovery, path: Option<&Path>) {
        if let Some(previous) = &recovery.switch_from {
            self.lost_view();
            self.pending_setup = None;
            self.setup_greeting = None;
            self.previous_dir = None;
            self.sidebar.reset();
            let next = path
                .and_then(|path| self.session_drafts.remove(path))
                .unwrap_or_default();
            let left = std::mem::replace(&mut self.composer, next);
            // An active splice belongs to the same editor even before the
            // first words arrive, including its recipient warning.
            if self.dictation.is_some() || (recovery.switched_to.is_some() && !left.is_empty()) {
                // A host-run switch carries the editor along. A draft already
                // kept for the target waits until the next time it is opened.
                let kept = std::mem::replace(&mut self.composer, left);
                if !kept.is_empty()
                    && let Some(path) = path
                {
                    self.session_drafts.insert(path.to_owned(), kept);
                }
            } else if !left.is_empty() || !self.session_drafts.contains_key(previous) {
                // Its history too; an empty one does not replace a kept draft.
                self.session_drafts.insert(previous.clone(), left);
            }
            self.completion = None;
            self.close_overlay();
            self.toast = None;
            let label = recovery
                .switched_to
                .as_deref()
                .or(recovery.title.as_deref())
                .or_else(|| path?.file_name()?.to_str());
            self.message = Some(label.map_or_else(
                || "switched sessions".into(),
                |label| format!("switched to {label}"),
            ));
        }
        self.switching = false;
        self.sign_in_due = false;
        let turn_ended = self.running_turn.is_some() && recovery.running_turn.is_none();
        let same_turn = self.running_turn.is_some()
            && self.running_turn == recovery.running_turn
            && recovery.switch_from.is_none();
        if !same_turn {
            self.turn_failed = None;
            self.turn_started = recovery.running_turn.map(|_| Instant::now());
        }
        self.running_turn = recovery.running_turn;
        self.load(&recovery.items, recovery.human_turns);
        self.anims.clear();
        self.hover = None;
        self.press = None;
        self.selecting = false;
        self.clicked = false;
        self.autoscroll = 0;
        self.pending_scroll = 0;
        self.unseen = false;
        self.stream_rows = 0;
        self.progress = None;
        self.status.cost = Default::default();
        self.status.context = None;
        self.status.window = None;
        self.status_update(&recovery.status, false);
        if !same_turn {
            self.turn_base = self.status.cost.clone();
            self.turn_tools = 0;
        }
        // Below what was settled, above what is still being written.
        if let Some(reconnected) = &recovery.reconnected {
            self.connection = link::ConnectionState::Connected;
            let said = kit::back(reconnected, turn_ended);
            let lost = format!("{said} (lost: {})", reconnected.error);
            self.note(said, theme::MUTED);
            self.diagnostic(Severity::Info, link::CONNECTION, lost);
        }
        if !recovery.streaming_reasoning.is_empty() {
            self.think_delta(&recovery.streaming_reasoning);
        }
        if !recovery.streaming_text.is_empty() {
            self.text_delta(&recovery.streaming_text);
        }
        self.title = path
            .and_then(|path| self.name_saves.desired(path))
            .unwrap_or_else(|| recovery.title.clone());
        self.title_revision = recovery.title_revision;
    }

    // -------------------------------------------------------------- live news

    fn push(&mut self, kind: Kind) -> usize {
        let id = self.id();
        self.root_blocks().push(Block::new(id, kind));
        if self.live && self.viewing.is_none() {
            self.anims.push(Anim {
                target: Target::Block {
                    id,
                    from: 0,
                    to: usize::MAX,
                },
                effect: fx::fade_from_fg(theme::DIM, (260, Interpolation::QuadOut)),
            });
        }
        if self.viewing.is_none() && matches!(self.scroll, Scroll::At(..)) {
            self.unseen = true;
        }
        self.root_blocks().len() - 1
    }

    pub fn news(&mut self, news: News, selected: impl FnOnce() -> pb::InboxSnapshot) {
        match news {
            News::Started(turn) => {
                self.running_turn = Some(turn);
                self.turn_started = Some(Instant::now());
                self.turn_base = self.status.cost.clone();
                self.turn_tools = 0;
                self.turn_failed = None;
            }
            News::Root(change) => self.change(change),
            News::Title {
                path,
                generation,
                title,
            } => {
                let selected = selected();
                if Path::new(&selected.session_path) == path.as_path()
                    && selected.generation == generation
                    && title.revision > self.title_revision
                    && self.name_saves.desired(&path).is_none()
                {
                    self.title = (!title.title.is_empty()).then_some(title.title);
                    self.title_revision = title.revision;
                }
            }
            News::Switch(progress) => match progress.state.as_known() {
                Some(pb::SessionSwitchState::Preparing | pb::SessionSwitchState::Closing) => {
                    self.switching = true;
                    self.message = Some("switching sessions…".into());
                }
                Some(pb::SessionSwitchState::Failed) => {
                    self.switching = false;
                    self.message = Some("could not switch sessions".into());
                }
                _ => {}
            },
        }
        self.dirty = true;
    }

    fn change(&mut self, change: Change) {
        match change {
            Change::Delivery(_) => {}
            Change::Status(status) => self.status_update(&status, true),
            Change::Delta(delta) => match delta.kind.as_known() {
                Some(pb::delta::Kind::KIND_REASONING) => self.think_delta(&delta.text),
                _ => self.text_delta(&delta.text),
            },
            Change::Entry(entry) => self.entry(*entry),
            Change::Notice(notice) => self.notice(&notice),
            Change::Progress(progress) => {
                let (done, total) = (progress.completed as usize, progress.total as usize);
                self.progress = (done < total)
                    .then(|| bruh_core::fmt::progress(&progress.purpose, done, total));
            }
            Change::NestedCall(call) => {
                if let Some(&at) = self.tools.get(&call.id)
                    && let Kind::Tool(tool) = &mut self.root_blocks()[at].kind
                {
                    let index = call.index as usize;
                    if index >= tool.nested.len() {
                        tool.nested.resize_with(index + 1, || Nested {
                            name: String::new(),
                            args: String::new(),
                            started: Instant::now(),
                            finished: None,
                        });
                    }
                    let nested = &mut tool.nested[index];
                    if nested.name.is_empty() {
                        nested.name = call.name.clone();
                        nested.args = call.args.clone();
                    }
                    if call.finished {
                        nested.finished =
                            Some((call.is_error, call.elapsed_ns.map(Duration::from_nanos)));
                    } else {
                        nested.started = Instant::now();
                    }
                    self.root_blocks()[at].invalidate();
                }
            }
            Change::TurnEnded(ended) => self.turn_ended(*ended),
        }
    }

    pub fn status_update(&mut self, status: &pb::AgentStatus, live: bool) {
        if let Some(cost) = status.cost.as_option() {
            self.status.cost = cost.clone();
        }
        if let Some(context) = status.context_tokens {
            self.status.context = Some(context);
        }
        if let Some(window) = status.context_window {
            self.status.window = Some(window);
        }
        if let Some(id) = status.provider.as_option() {
            let provider = link::provider_id(id);
            if provider != self.status.provider {
                self.setup_greeting = None;
            }
            self.status.provider = provider;
            self.status.model = status.model.clone();
            self.status.effort = if status.effort.is_empty() {
                "default".into()
            } else {
                status.effort.clone()
            };
        }
        if !status.cwd.is_empty() {
            let cwd = std::path::PathBuf::from(&status.cwd);
            self.status.cwd = kit::pwd(&cwd, self.look.places.home.as_deref());
            self.look.places.cwd = Some(cwd);
        }
        let phase = kit::phase(status.phase.as_known());
        if phase != self.status.phase {
            self.status.phase = phase;
            if live {
                self.anims.push(Anim {
                    target: Target::Pill,
                    effect: fx::fade_from_fg(theme::BG, (320, Interpolation::QuadOut)),
                });
            }
        }
        self.status.activity = status.activity.as_option().map(|call| call.tool.clone());
        if live
            && let Some(call) = status.activity.as_option()
            && let Some(id) = call.id.as_ref().filter(|id| !id.is_empty())
            && !self.tools.contains_key(id)
        {
            self.pause_stream();
            let at = self.push(Kind::Tool(Box::new(Tool::new(
                call.tool.clone(),
                call.args.clone(),
            ))));
            self.tools.insert(id.clone(), at);
        }
        // Main step usage follows the settled entries for that response.
        if live
            && status
                .last_step_usage
                .as_option()
                .is_some_and(|usage| !usage.auxiliary)
        {
            self.setup_greeting = None;
            self.close_stream();
        }
        if live && let Some(finished) = status.action_finished.as_option() {
            self.action_finished(finished);
        }
    }

    /// What a queued action (an effort, a selection, a compaction, a move)
    /// came to, said on the status bar.
    fn action_finished(&mut self, finished: &pb::ActionFinishedUpdate) {
        use pb::__buffa::oneof::action_finished_update::Result as Finished;
        let Some(result) = finished.result.as_ref() else {
            return;
        };
        let greeting = self
            .pending_setup
            .take_if(|(id, _)| finished.action.as_option().is_some_and(|a| a.id == *id))
            .map(|(_, line)| line);
        self.progress = None;
        self.message = Some(match result {
            Finished::Error(error) => {
                self.diagnostic(Severity::Error, "command", error.clone());
                error.lines().next().unwrap_or_default().to_string()
            }
            Finished::Effort(effort) => {
                let level = effort
                    .settings
                    .as_option()
                    .and_then(|s| s.effort.clone())
                    .or_else(|| effort.default_effort.clone())
                    .unwrap_or_else(|| "default".into());
                self.status.effort = level.clone();
                if effort.levels.is_empty() {
                    format!("{} has no selectable effort", self.status.model)
                } else if effort.changed {
                    format!("effort {level}")
                } else {
                    format!("effort {level} · available: {}", effort.levels.join(", "))
                }
            }
            Finished::Selection(selection) => {
                if let Some(window) = selection.context_window {
                    self.status.window = Some(window);
                }
                if let Some(line) = greeting {
                    self.setup_greeting = Some(line.clone());
                    line
                } else {
                    format!(
                        "switched to {}/{}",
                        self.status.provider.label(),
                        self.status.model
                    )
                }
            }
            Finished::Name(name) if name.is_empty() => "session name cleared".into(),
            Finished::Name(name) => format!("session named: {name}"),
            Finished::Compact(compact) if compact.compacted => format!(
                "compacted history: {} items → {}",
                compact.before, compact.after
            ),
            Finished::Compact(_) => "nothing to compact".into(),
            Finished::Directory(directory) => {
                self.previous_dir = Some(directory.previous.clone().into());
                format!("cd {}", directory.cwd)
            }
        });
    }

    /// The root as the agents panel lists it.
    pub fn root_status(&self) -> pb::AgentStatus {
        let running = self.running_turn.is_some();
        pb::AgentStatus {
            name: "root".into(),
            state: if running {
                pb::AgentState::AGENT_STATE_RUNNING
            } else {
                pb::AgentState::AGENT_STATE_IDLE
            }
            .into(),
            phase: self.status.phase.into(),
            provider: pb::ProviderIdentity {
                r#type: self.status.provider.kind.clone(),
                name: self.status.provider.name.clone(),
                ..Default::default()
            }
            .into(),
            model: self.status.model.clone(),
            effort: self.status.effort.clone(),
            cost: self.status.cost.clone().into(),
            turns: Some(self.turn as u32),
            turn_elapsed_ms: self
                .turn_started
                .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX)),
            ..Default::default()
        }
    }

    /// Every finished tool call, oldest first: the outputs panel's list.
    pub fn tool_calls(&self) -> Vec<(String, String, pb::ToolResult)> {
        self.blocks
            .iter()
            .filter_map(|block| match &block.kind {
                Kind::Tool(tool) => tool
                    .result
                    .as_ref()
                    .map(|result| (tool.name.clone(), tool.args.clone(), result.clone())),
                _ => None,
            })
            .collect()
    }

    pub fn task_update(&mut self, update: pb::TaskUpdate) {
        let Some((label, result)) = kit::task_completion(&update) else {
            return;
        };
        if let Some(result) = result {
            // Expandable and available in Ctrl-R, but never a pending call.
            let mut task = Tool::new(label, String::new());
            task.result = Some(result);
            self.push(Kind::Tool(Box::new(task)));
        } else {
            self.push(Kind::Note {
                rows: vec![Line::from(label)],
                gap: false,
            });
        }
        self.dirty = true;
    }

    fn pause_block(&mut self, at: usize) {
        if let Kind::Assistant { streaming, .. } | Kind::Reasoning { streaming, .. } =
            &mut self.root_blocks()[at].kind
            && *streaming
        {
            *streaming = false;
            self.root_blocks()[at].invalidate();
        }
    }

    /// Stop animating the draft without forgetting where to settle it.
    fn pause_stream(&mut self) {
        for at in [self.streaming, self.thinking].into_iter().flatten() {
            self.pause_block(at);
        }
    }

    fn close_stream(&mut self) {
        self.pause_stream();
        self.streaming = None;
        self.thinking = None;
    }

    pub fn text_delta(&mut self, text: &str) {
        if let Some(at) = self.thinking {
            self.pause_block(at);
        }
        let at = match self.streaming {
            Some(at) => at,
            None => {
                let at = self.push(Kind::Assistant {
                    text: String::new(),
                    streaming: true,
                });
                self.streaming = Some(at);
                self.stream_rows = 0;
                at
            }
        };
        if let Kind::Assistant { text: t, streaming } = &mut self.root_blocks()[at].kind {
            t.push_str(text);
            *streaming = true;
        }
        self.root_blocks()[at].invalidate();
        if self.viewing.is_none() && matches!(self.scroll, Scroll::At(..)) {
            self.unseen = true;
        }
    }

    pub fn think_delta(&mut self, text: &str) {
        let at = match self.thinking {
            Some(at) => at,
            None => {
                let at = self.push(Kind::Reasoning {
                    text: String::new(),
                    streaming: true,
                    ms: None,
                });
                self.thinking = Some(at);
                at
            }
        };
        if let Kind::Reasoning {
            text: t, streaming, ..
        } = &mut self.root_blocks()[at].kind
        {
            t.push_str(text);
            *streaming = true;
        }
        self.root_blocks()[at].invalidate();
    }

    fn entry(&mut self, entry: pb::Entry) {
        if entry.failed_attempt == Some(true) {
            return;
        }
        match entry.kind {
            Some(link_kind::Message(m)) if is_assistant(&m) => {
                if let Some(at) = self.streaming.take() {
                    self.root_blocks()[at].kind = if m.text.trim().is_empty() {
                        Kind::Note {
                            rows: Vec::new(),
                            gap: false,
                        }
                    } else {
                        Kind::Assistant {
                            text: m.text,
                            streaming: false,
                        }
                    };
                    self.root_blocks()[at].invalidate();
                } else if !m.text.trim().is_empty() {
                    self.push(Kind::Assistant {
                        text: m.text,
                        streaming: false,
                    });
                }
            }
            Some(link_kind::Message(m)) => {
                self.close_stream();
                let origin = origin_of(&m);
                if origin.is_none() {
                    self.turn += 1;
                }
                let activity = origin
                    .is_none()
                    .then(|| m.browser_activity.as_option().cloned())
                    .flatten();
                self.push(Kind::User {
                    text: m.text,
                    turn: self.turn,
                    origin,
                    activity,
                });
                // What the human sent is where they look next.
                if self.viewing.is_none() && origin.is_none() {
                    self.scroll = Scroll::Tail;
                    self.unseen = false;
                }
            }
            Some(link_kind::Reasoning(r)) => {
                if let Some(at) = self.thinking.take() {
                    self.root_blocks()[at].kind = Kind::Reasoning {
                        text: r.text,
                        streaming: false,
                        ms: r.thinking_ms,
                    };
                    self.root_blocks()[at].invalidate();
                } else if !r.text.trim().is_empty() {
                    self.push(Kind::Reasoning {
                        text: r.text,
                        streaming: false,
                        ms: r.thinking_ms,
                    });
                }
            }
            Some(link_kind::ToolCall(call)) => {
                self.pause_stream();
                if let Some(&at) = self.tools.get(&call.id) {
                    if let Kind::Tool(tool) = &mut self.root_blocks()[at].kind {
                        tool.name = call.name.clone();
                        tool.args = call.args.clone();
                    }
                    self.root_blocks()[at].invalidate();
                } else {
                    let at = self.push(Kind::Tool(Box::new(Tool::new(
                        call.name.clone(),
                        call.args.clone(),
                    ))));
                    self.tools.insert(call.id.clone(), at);
                }
            }
            Some(link_kind::ToolResult(result)) => {
                // A repair for a call that never returned: the turn's end says so.
                if result.synthetic.is_some() {
                    return;
                }
                self.attach_result(*result);
            }
            None => {}
        }
    }

    fn attach_result(&mut self, result: pb::ToolResult) {
        self.turn_tools += 1;
        if let Some(&at) = self.tools.get(&result.id)
            && let Kind::Tool(tool) = &mut self.root_blocks()[at].kind
        {
            tool.result = Some(result);
            self.root_blocks()[at].invalidate();
            return;
        }
        let mut tool = Tool::new("tool".into(), String::new());
        tool.result = Some(result);
        self.push(Kind::Tool(Box::new(tool)));
    }

    /// A notice of the root's host goes to the diagnostics, not into the
    /// conversation, except what the human or a plugin decided there.
    fn notice(&mut self, notice: &pb::Notice) {
        if let Some(stop) = notice.stop_evaluated.as_option() {
            self.close_stream();
            let rows = kit::stop_evaluated(&stop.source, stop.outcome.as_known(), &stop.message);
            self.push(Kind::Note {
                // Its own blank row is the block's.
                rows: rows.into_iter().skip(1).collect(),
                gap: true,
            });
            return;
        }
        if notice.core_error {
            self.root_error(notice.text.clone());
            return;
        }
        if kit::resets_output(notice) {
            let partial = self.streaming.is_some() || self.thinking.is_some();
            self.close_stream();
            if partial {
                let said = "provider attempt failed · partial output above";
                self.note(said.into(), theme::MUTED);
            }
        }
        match kit::file(notice) {
            Ok(filed) => {
                if filed.say {
                    self.say(&filed.message);
                }
                self.diagnostic(filed.severity, filed.source, filed.message);
            }
            Err(message) => {
                self.pause_stream();
                self.answered(&message);
            }
        }
    }

    pub(crate) fn name_saved(&mut self, saved: names::Saved, path: Option<&Path>) {
        let selected = path == Some(saved.path());
        if selected && let Some(revision) = saved.revision {
            self.title_revision = self.title_revision.max(revision);
        }
        if let Some((_, name)) = self.name_saves.apply(&saved)
            && selected
        {
            self.title = name;
            if saved.result.is_ok() {
                self.message = Some(self.title.as_ref().map_or_else(
                    || "session name cleared".into(),
                    |title| format!("session named: {title}"),
                ));
                self.dirty = true;
            }
        }
        if let Err(error) = saved.result {
            let text = format!("session name not saved: {error}");
            self.say(&text);
            self.diagnostic(Severity::Error, "session", text);
        }
    }

    fn note(&mut self, text: String, colour: ratatui::style::Color) {
        self.push(Kind::Note {
            rows: vec![Line::styled(text, Style::default().fg(colour))],
            gap: true,
        });
    }

    /// What a plugin answered a command: it can be long, so it stays.
    pub fn answered(&mut self, text: &str) {
        if !text.trim().is_empty() {
            self.push(Kind::Note {
                rows: text
                    .lines()
                    .map(|line| Line::styled(line.to_string(), Style::default().fg(theme::MUTED)))
                    .collect(),
                gap: true,
            });
            if self.viewing.is_none() {
                self.follow_tail();
            } else {
                self.say(&format!("in :root · {text}"));
            }
        }
        self.dirty = true;
    }

    /// Coming back is said by the recovery that brings the conversation back.
    pub fn connection_changed(&mut self, state: link::ConnectionState) {
        let was = std::mem::replace(&mut self.connection, state);
        if let Some(lost) = kit::lost(&was, &self.connection) {
            // What streamed so far is what was seen; it stays above.
            self.close_stream();
            let colour = if lost.for_good {
                theme::ERR
            } else {
                theme::WARN
            };
            self.note(lost.line, colour);
            let severity = if lost.for_good {
                Severity::Error
            } else {
                Severity::Warning
            };
            self.diagnostic(severity, link::CONNECTION, lost.diagnostic);
        }
        self.dirty = true;
    }

    /// Something on screen moves with time: nothing does while the host is
    /// not heard.
    pub fn ticking(&self) -> bool {
        self.connection.is_connected()
            && (self.running_turn.is_some()
                || self.beside.agents.iter().any(kit::agent_running)
                || self.blocks.iter().rev().take(8).any(|b| b.volatile()))
    }

    /// Say `text`, its first line, on the status bar until the next key.
    pub fn say(&mut self, text: &str) {
        self.message = Some(text.lines().next().unwrap_or_default().to_string());
        self.dirty = true;
    }

    pub fn browser_returned(&mut self, result: anyhow::Result<Option<String>>, back: bool) {
        match result {
            Ok(message) if back => self.message = message,
            Ok(_) => {}
            Err(error) => self.command_error(format!("Browser: {error:#}")),
        }
    }

    pub fn selected(&mut self, result: link::Selected) {
        match result {
            link::Selected::Done => self.switching = true,
            link::Selected::Changed => {
                self.message =
                    Some("session changed while the panel was open; reopen it to select".into());
            }
            link::Selected::Said(message) => self.message = Some(message),
            link::Selected::Failed(error) => self.command_error(error),
        }
    }

    pub fn command_error(&mut self, message: String) {
        self.say(&message);
        self.diagnostic(Severity::Error, "command", message);
    }

    /// Keep `message` for Ctrl-W; the status bar counts it.
    pub fn diagnostic(&mut self, severity: Severity, source: impl Into<String>, message: String) {
        let mut log = self
            .diagnostics
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        log.push(severity, source.into(), message);
        self.dirty = true;
    }

    fn root_error(&mut self, error: String) {
        self.turn_failed.get_or_insert_with(|| {
            bruh_tui::clip_columns(error.lines().next().unwrap_or_default(), 400)
        });
        self.diagnostic(Severity::Error, "root", error);
    }

    fn turn_ended(&mut self, ended: pb::TurnEnded) {
        self.running_turn = None;
        self.progress = None;
        self.status.phase = kit::phase(ended.phase.and_then(|phase| phase.as_known()));
        self.status.activity = None;
        self.close_stream();
        for entry in &ended.interrupted {
            if let Some(link_kind::ToolResult(result)) = &entry.kind
                && let Some(&at) = self.tools.get(&result.id)
                && let Kind::Tool(tool) = &mut self.root_blocks()[at].kind
            {
                tool.result = Some((**result).clone());
                self.root_blocks()[at].invalidate();
            }
        }
        let recent = self.root_blocks().len().saturating_sub(64);
        for block in &mut self.root_blocks()[recent..] {
            if let Kind::Tool(tool) = &mut block.kind
                && tool.result.is_none()
                && !tool.stopped
            {
                tool.stopped = true;
                block.invalidate();
            }
        }
        if let Some(cost) = ended.cost.as_option() {
            self.status.cost = cost.clone();
        }
        let stopped = ended.reason.as_known() == Some(pb::turn_ended::Reason::REASON_STOPPED);
        let failed = !ended.error.is_empty()
            || ended.reason.as_known() == Some(pb::turn_ended::Reason::REASON_FAILED);
        let cost = kit::turn_cost(&self.status.cost, &self.turn_base);
        if !ended.error.is_empty() {
            self.sign_in_due = !stopped;
            self.root_error(ended.error);
        }
        if let Some(error) = self.turn_failed.take().filter(|_| failed && !stopped) {
            let mut rows = vec![Line::styled(
                format!("✘ {error}"),
                Style::default().fg(theme::ERR),
            )];
            if self.setup_greeting.take().is_some() {
                rows.push(Line::raw(bruh_tui::setup::RETRY_HINT));
            }
            self.push(Kind::Note { rows, gap: true });
        }
        let (label, colour) = if stopped {
            ("Interrupted", theme::WARN)
        } else if failed {
            ("Failed", theme::ERR)
        } else {
            ("", theme::mix(theme::BG, theme::OK, 0.7))
        };
        let elapsed = self
            .turn_started
            .take()
            .map_or(Duration::ZERO, |at| at.elapsed());
        let number = Style::default().fg(theme::MUTED);
        let dim = Style::default().fg(theme::DIM);
        let mut spans = vec![Span::styled("◆  ", Style::default().fg(colour))];
        if !label.is_empty() {
            spans.push(Span::styled(format!("{label} · "), dim));
        }
        spans.push(Span::styled(bruh_core::fmt::duration(elapsed), number));
        for (value, unit) in [
            (
                cost.steps.to_string(),
                if cost.steps == 1 { "step" } else { "steps" },
            ),
            (
                self.turn_tools.to_string(),
                if self.turn_tools == 1 {
                    "tool"
                } else {
                    "tools"
                },
            ),
            (bruh_core::fmt::abbrev(kit::input_tokens(&cost)), "in"),
            (bruh_core::fmt::abbrev(cost.cached_input), "cached"),
            (bruh_core::fmt::abbrev(cost.output), "out"),
        ] {
            spans.push(Span::styled(" · ", dim));
            spans.push(Span::styled(value, number));
            spans.push(Span::styled(format!(" {unit}"), dim));
        }
        let footer = Line::from(spans);
        self.push(Kind::Note {
            rows: vec![footer],
            gap: true,
        });
    }

    // ------------------------------------------------------------- scrolling

    /// The rows to draw in `height` rows: block and row, top to bottom.
    pub fn visible(&mut self, height: usize) -> Vec<(usize, usize)> {
        let n = self.blocks.len();
        if n == 0 || height == 0 {
            return Vec::new();
        }
        if let Scroll::At(b, r) = self.scroll {
            let mut out = Vec::with_capacity(height);
            let mut b = b.min(n - 1);
            let mut r = r.min(self.rows_of(b).saturating_sub(1));
            while b < n && out.len() < height {
                let len = self.rows_of(b);
                while r < len && out.len() < height {
                    out.push((b, r));
                    r += 1;
                }
                if out.len() >= height {
                    break;
                }
                b += 1;
                r = 0;
            }
            if let (Some(first), Some(last)) = (out.first(), out.last()) {
                self.top = *first;
                self.bottom = *last;
                return out;
            }
        }
        let mut out = Vec::with_capacity(height);
        let mut b = n;
        while b > 0 && out.len() < height {
            b -= 1;
            let len = self.rows_of(b);
            for r in (0..len).rev() {
                out.push((b, r));
                if out.len() >= height {
                    break;
                }
            }
        }
        out.reverse();
        if let (Some(first), Some(last)) = (out.first(), out.last()) {
            self.top = *first;
            self.bottom = *last;
        }
        out
    }

    /// Scroll by `delta` rows: up when negative.
    pub fn scroll_by(&mut self, delta: i64) {
        let n = self.blocks.len();
        if n == 0 || delta == 0 {
            return;
        }
        let (mut b, mut r) = self.top;
        b = b.min(n - 1);
        if delta < 0 {
            let mut left = delta.unsigned_abs() as usize;
            while left > 0 {
                if r > 0 {
                    let step = r.min(left);
                    r -= step;
                    left -= step;
                } else if b > 0 {
                    b -= 1;
                    r = self.rows_of(b);
                } else {
                    break;
                }
            }
            if r >= self.rows_of(b) && b + 1 < n {
                b += 1;
                r = 0;
            }
        } else {
            if self.scroll == Scroll::Tail {
                return;
            }
            r += delta as usize;
            loop {
                let len = self.rows_of(b);
                if r < len {
                    break;
                }
                if b + 1 >= n {
                    r = len.saturating_sub(1);
                    break;
                }
                r -= len;
                b += 1;
            }
            // Following the tail is a scroll action, not a side effect of
            // changing the viewport (e.g. opening or closing the panel).
            let mut rows = self.rows_of(b).saturating_sub(r);
            for i in (b + 1)..n {
                if rows > self.height {
                    break;
                }
                rows += self.rows_of(i);
            }
            if rows <= self.height {
                self.follow_tail();
                return;
            }
        }
        self.scroll = Scroll::At(b, r);
        self.top = (b, r);
        self.dirty = true;
    }

    pub fn jump_top(&mut self) {
        self.scroll = Scroll::At(0, 0);
        self.pending_scroll = 0;
        self.dirty = true;
    }

    pub fn follow_tail(&mut self) {
        self.scroll = Scroll::Tail;
        self.pending_scroll = 0;
        self.unseen = false;
        self.dirty = true;
    }

    fn wheel(&mut self, direction: i64) {
        let fine = self.last_wheel.is_some_and(|at| at.elapsed() < FINE_WHEEL);
        self.last_wheel = Some(Instant::now());
        self.pending_scroll += direction * if fine { 1 } else { NOTCH };
        self.dirty = true;
    }

    /// One frame's share of the wheel's scrolling: half of what is left,
    /// so a notch eases out over a few frames.
    pub fn step_scroll(&mut self) {
        if self.pending_scroll == 0 {
            return;
        }
        let p = self.pending_scroll;
        let step = if p.abs() <= 1 {
            p
        } else {
            p / 2 + p.signum() * (p.abs() % 2)
        };
        self.pending_scroll -= step;
        self.scroll_by(step);
    }

    pub fn panel_width(&self, columns: u16) -> u16 {
        if self.panel_open && columns >= PANEL_SPLIT_MIN {
            44
        } else {
            0
        }
    }

    pub fn replace_panel(&mut self, panel: Arc<pb::Panel>) {
        self.sidebar.replace(panel);
        self.dirty |= self.panel_open;
    }

    fn toggle_panel(&mut self) {
        self.panel_open = !self.panel_open;
        if !self.panel_open {
            self.panel_overlay = false;
            self.map.sidebar = Rect::default();
        }
        self.dirty = true;
    }

    fn panel_keys(&mut self, key: KeyEvent, ctrl: bool, alt: bool) -> bool {
        match key.code {
            KeyCode::Char('g') if ctrl => self.toggle_panel(),
            KeyCode::Esc if self.panel_overlay => self.toggle_panel(),
            KeyCode::Up if alt && self.panel_open => self.sidebar.scroll(-1),
            KeyCode::Down if alt && self.panel_open => self.sidebar.scroll(1),
            KeyCode::Home if alt && self.panel_open => self.sidebar.home(),
            KeyCode::End if alt && self.panel_open => self.sidebar.end(),
            _ => return false,
        }
        true
    }

    /// Width changes can rewrap the transcript. Keep the top content and
    /// selection at their logical source positions rather than screen rows.
    pub fn resize(&mut self, columns: u16) {
        let width = columns
            .saturating_sub(self.panel_width(columns) + GUTTER + RIGHT)
            .max(8) as usize;
        if width == self.width {
            return;
        }
        let anchor = match self.scroll {
            Scroll::At(block, row) if block < self.blocks.len() => self
                .layout(block)
                .rows
                .get(row)
                .map(|r| (block, row, r.logical, r.src.0 as usize)),
            _ => None,
        };
        let selection = self.selection.and_then(|selection| {
            let (start, end) = selection.ordered();
            Some((
                self.source_pos(start, false)?,
                self.source_pos(end, true)?,
                selection.anchor == start,
            ))
        });
        self.width = width;
        self.press = None;
        self.clicked = false;
        self.selecting = false;
        self.autoscroll = 0;
        if let Some((block, row, logical, byte)) = anchor {
            let layout = self.layout(block);
            let row = if logical == crate::blocks::NONE {
                row.min(layout.rows.len().saturating_sub(1))
            } else {
                source_row(layout, logical, byte, false).unwrap_or(0)
            };
            self.scroll = Scroll::At(block, row);
        }
        self.selection = selection.and_then(|(start, end, forward)| {
            let (start, end) = (self.screen_pos(start, false)?, self.screen_pos(end, true)?);
            Some(if forward {
                Selection {
                    anchor: start,
                    head: end,
                }
            } else {
                Selection {
                    anchor: end,
                    head: start,
                }
            })
        });
        self.dirty = true;
    }

    fn source_pos(&mut self, pos: Pos, end: bool) -> Option<SelectionEdge> {
        if pos.block >= self.blocks.len() {
            return None;
        }
        let layout = self.layout(pos.block);
        Some(
            match layout.piece(pos.row, pos.col, pos.col.saturating_add(1)) {
                Some((logical, start, stop)) => SelectionEdge::Text {
                    block: pos.block,
                    logical,
                    byte: if end { stop } else { start },
                    text: layout.logical[logical as usize].clone(),
                },
                None => SelectionEdge::Decoration(pos),
            },
        )
    }

    fn screen_pos(&mut self, edge: SelectionEdge, end: bool) -> Option<Pos> {
        let (block, logical, byte, text) = match edge {
            SelectionEdge::Text {
                block,
                logical,
                byte,
                text,
            } => (block, logical, byte, text),
            SelectionEdge::Decoration(mut pos) => {
                pos.row = pos
                    .row
                    .min(self.layout(pos.block).rows.len().saturating_sub(1));
                return Some(pos);
            }
        };
        let layout = self.layout(block);
        // A rendered table row can have different text at the same logical index.
        if layout.logical.get(logical as usize)? != &text {
            return None;
        }
        screen_cell(layout, block, logical, byte, end)
    }

    /// Scroll so block `b` is on screen.
    fn reveal(&mut self, b: usize) {
        if b < self.top.0
            || b > self.bottom.0
            || (b == self.bottom.0 && self.bottom.1 + 1 < self.rows_of(b))
        {
            let mut remaining = self.height;
            for i in b..self.blocks.len() {
                let rows = self.rows_of(i);
                if rows > remaining {
                    self.scroll = Scroll::At(b, 0);
                    return;
                }
                remaining -= rows;
            }
            self.follow_tail();
        }
    }

    // ------------------------------------------------------------ selection

    /// The transcript cell under the screen cell `x, y`; with `clamp`, the
    /// nearest one when outside it.
    fn pos_at(&self, x: u16, y: u16, clamp: bool) -> Option<Pos> {
        let area = self.map.transcript;
        if !clamp && !area.contains((x, y).into()) {
            return None;
        }
        let col = x.saturating_sub(self.map.content_x) as usize;
        if y < area.y {
            if !clamp {
                return None;
            }
            let (block, row) = self.map.rows.iter().flatten().next().copied()?;
            return Some(Pos { block, row, col: 0 });
        }
        let i = (y - area.y) as usize;
        match self.map.rows.get(i) {
            Some(Some((block, row))) => Some(Pos {
                block: *block,
                row: *row,
                col,
            }),
            _ if clamp => {
                let (block, row) = self.map.rows.iter().flatten().last().copied()?;
                Some(Pos {
                    block,
                    row,
                    col: usize::MAX / 2,
                })
            }
            _ => None,
        }
    }

    /// The selected text, as text: logical lines, without furniture.
    pub fn selected_text(&mut self) -> String {
        let Some(selection) = self.selection else {
            return String::new();
        };
        let (a, b) = selection.ordered();
        let mut lines: Vec<String> = Vec::new();
        for block in a.block..=b.block.min(self.blocks.len().saturating_sub(1)) {
            let layout = layout_of(&mut self.blocks, block, &self.look, self.width, self.frame);
            let first = if block == a.block { a.row } else { 0 };
            let last = if block == b.block {
                b.row.min(layout.rows.len().saturating_sub(1))
            } else {
                layout.rows.len().saturating_sub(1)
            };
            let mut current: Option<(u32, usize, usize)> = None;
            for r in first..=last {
                let from = if block == a.block && r == a.row {
                    a.col
                } else {
                    0
                };
                let to = if block == b.block && r == b.row {
                    b.col.saturating_add(1)
                } else {
                    usize::MAX
                };
                let Some((logical, start, end)) = layout.piece(r, from, to) else {
                    continue;
                };
                match &mut current {
                    Some((l, s, e)) if *l == logical => {
                        *s = (*s).min(start);
                        *e = (*e).max(end);
                    }
                    _ => {
                        if let Some((l, s, e)) = current.take() {
                            lines.push(layout.logical[l as usize][s..e].to_string());
                        }
                        current = Some((logical, start, end));
                    }
                }
            }
            if let Some((l, s, e)) = current {
                lines.push(layout.logical[l as usize][s..e].to_string());
            }
        }
        lines.join("\n").trim_matches('\n').to_string()
    }

    /// Select the word under `pos`.
    fn select_word(&mut self, pos: Pos) {
        let Some(row) = self.layout(pos.block).rows.get(pos.row) else {
            return;
        };
        let text = wrap::text(&row.line);
        let mut col = 0;
        let mut words: Vec<(usize, usize, bool)> = Vec::new();
        for g in text.graphemes(true) {
            let w = wrap::width(g);
            let word = g
                .chars()
                .all(|c| c.is_alphanumeric() || "_-./:~@#".contains(c));
            match words.last_mut() {
                Some(last) if last.2 == word && word => last.1 = col + w,
                _ => words.push((col, col + w, word)),
            }
            col += w;
        }
        let Some(&(from, to, _)) = words
            .iter()
            .find(|(from, to, _)| pos.col >= *from && pos.col < *to)
        else {
            return;
        };
        self.selection = Some(Selection {
            anchor: Pos { col: from, ..pos },
            head: Pos {
                col: to.saturating_sub(1),
                ..pos
            },
        });
    }

    /// Select the whole logical line under `pos`: every row it wraps to.
    fn select_line(&mut self, pos: Pos) {
        let layout = self.layout(pos.block);
        let Some(row) = layout.rows.get(pos.row) else {
            return;
        };
        let logical = row.logical;
        let (mut first, mut last) = (pos.row, pos.row);
        if logical != crate::blocks::NONE {
            while first > 0 && layout.rows[first - 1].logical == logical {
                first -= 1;
            }
            while last + 1 < layout.rows.len() && layout.rows[last + 1].logical == logical {
                last += 1;
            }
        }
        self.selection = Some(Selection {
            anchor: Pos {
                row: first,
                col: 0,
                ..pos
            },
            head: Pos {
                row: last,
                col: usize::MAX / 2,
                ..pos
            },
        });
    }

    fn copy_selection(&mut self) -> Action {
        let text = self.selected_text();
        if text.is_empty() {
            return Action::None;
        }
        Action::Copy(text)
    }

    pub fn toast(&mut self, text: String) {
        self.toast = Some((text, Instant::now()));
        self.anims.push(Anim {
            target: Target::Toast,
            effect: fx::sequence(&[
                fx::fade_from_fg(theme::BG, (180, Interpolation::QuadOut)),
                fx::sleep(TOAST.as_millis() as u32 - 600),
                fx::fade_to_fg(theme::BG, (400, Interpolation::QuadIn)),
            ]),
        });
        self.dirty = true;
    }

    pub fn toast_expired(&mut self) -> bool {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= TOAST)
        {
            self.toast = None;
            self.dirty = true;
            return true;
        }
        false
    }

    pub fn toast_due(&self) -> Option<Instant> {
        self.toast.as_ref().map(|(_, at)| *at + TOAST)
    }

    pub fn toggle(&mut self, b: usize) {
        if !self.blocks.get(b).is_some_and(Block::toggleable) {
            return;
        }
        let heading = self.layout(b).heading.unwrap_or(0);
        let screen_row = self
            .map
            .rows
            .iter()
            .position(|row| *row == Some((b, heading)));
        let block = &mut self.blocks[b];
        block.expanded = !block.expanded;
        block.invalidate();
        let (expanded, id) = (block.expanded, block.id);
        // The heading stays where it was on screen; the rows open below it.
        if let Some(y) = screen_row {
            self.top = (b, heading);
            self.scroll = Scroll::At(b, heading);
            self.scroll_by(-(y as i64));
        }
        if expanded {
            self.anims.push(Anim {
                target: Target::Block {
                    id,
                    from: heading + 1,
                    to: usize::MAX,
                },
                effect: fx::sweep_in(
                    tachyonfx::Motion::UpToDown,
                    6,
                    0,
                    theme::CARD,
                    (240, Interpolation::QuadOut),
                ),
            });
        }
        self.selection = None;
        self.dirty = true;
    }

    fn focus_block(&mut self, b: usize) {
        if self.focused == Some(b) {
            return;
        }
        self.focused = Some(b);
        let id = self.blocks[b].id;
        self.anims.push(Anim {
            target: Target::Block {
                id,
                from: 0,
                to: usize::MAX,
            },
            effect: fx::fade_from(theme::TEXT, theme::FLASH, (220, Interpolation::QuadOut)),
        });
        self.reveal(b);
    }

    // ----------------------------------------------------------------- input

    pub fn event(&mut self, event: Event) -> Action {
        // The transcript mouse handler decides whether its event needs a redraw.
        if self.overlay.is_some() || !matches!(event, Event::Mouse(_)) {
            self.dirty = true;
        }
        if let Some(host) = &mut self.overlay {
            let step = match event {
                Event::Key(key) => host.key(key),
                Event::Mouse(mouse) => host.mouse(mouse),
                Event::Paste(text) => {
                    host.panel.paste(&text);
                    return Action::None;
                }
                Event::Resize(columns, _) => {
                    host.panel.resized();
                    self.resize(columns);
                    return Action::None;
                }
                _ => return Action::None,
            };
            return self.overlay_step(step);
        }
        if self.search_event(&event) {
            return Action::None;
        }
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
            Event::Mouse(mouse) => self.mouse(mouse),
            // Typed text would land inside the dictated words.
            Event::Paste(_) if self.dictation.is_some() => Action::None,
            Event::Paste(text) => {
                self.restore_input();
                self.composer.paste(&text);
                Action::None
            }
            Event::Resize(columns, _) => {
                self.resize(columns);
                Action::None
            }
            _ => Action::None,
        }
    }

    /// What a key in the panel did.
    pub fn overlay_step(&mut self, step: bruh_tui::overlays::Step) -> Action {
        use bruh_tui::overlays::Step;
        match step {
            Step::Stay => {}
            Step::Close => self.close_overlay(),
            Step::Copy(text) => return Action::Copy(text),
            Step::Setup { action, greeting } => {
                self.pending_setup = Some((action, greeting));
                self.close_overlay();
                self.message = Some("provider switch queued".into());
            }
            Step::Said(said) => {
                self.close_overlay();
                self.message = Some(said);
            }
            Step::SelectSession { generation, path } => {
                self.close_overlay();
                return Action::SelectSession { generation, path };
            }
            Step::SelectBrowserProfile(source) => {
                self.close_overlay();
                return Action::BrowserProfile(Some(source));
            }
            Step::View(name) => {
                self.close_overlay();
                return Action::Command(Command::View(name));
            }
        }
        Action::None
    }

    // A panel or Find can swallow the mouse-up of an ongoing drag.
    fn cancel_drag(&mut self) {
        self.selection = None;
        self.press = None;
        self.clicked = false;
        self.selecting = false;
        self.autoscroll = 0;
    }

    pub fn open_overlay(&mut self, panel: Box<dyn bruh_tui::overlays::Overlay>) {
        self.cancel_drag();
        self.overlay = Some(crate::overlay::Host::new(panel));
        self.anims.push(Anim {
            target: Target::Overlay,
            effect: fx::fade_from(theme::PANEL, theme::PANEL, (160, Interpolation::QuadOut)),
        });
        self.dirty = true;
    }

    pub fn close_overlay(&mut self) {
        self.overlay = None;
        self.restore_input();
        self.anims
            .retain(|anim| !matches!(anim.target, Target::Overlay));
        self.dirty = true;
    }

    fn quit_choice(&mut self, key: KeyEvent) -> Action {
        let choice = match key.code {
            KeyCode::Char(c) => c.to_ascii_lowercase(),
            KeyCode::Esc => 'c',
            _ => ' ',
        };
        match choice {
            'b' => {
                self.quit.prompt = false;
                Action::QuitBackground
            }
            's' => {
                self.quit.prompt = false;
                Action::QuitStop
            }
            'c' => {
                self.quit.prompt = false;
                self.message = Some("not quitting".into());
                Action::None
            }
            _ => Action::None,
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Action {
        if self.quit.prompt {
            return self.quit_choice(key);
        }
        // Before Esc stops a turn: while dictating, it stops listening.
        if self.dictation.is_some() || dictation_toggle(&key) {
            self.dictation_key(key);
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if self.panel_keys(key, ctrl, alt) {
            return Action::None;
        }
        self.message = None;
        match key.code {
            // A draft is not thrown away with the conversation.
            KeyCode::Char('d') if ctrl => {
                return if self.composer.is_empty() {
                    Action::Quit
                } else {
                    Action::None
                };
            }
            KeyCode::Char('l') if ctrl => return Action::Redraw,
            // In a draft it deletes a word.
            KeyCode::Char('w') if ctrl && self.composer.is_empty() => {
                return Action::Open(Panel::Diagnostics);
            }
            KeyCode::Char('c') | KeyCode::Char('C') if ctrl && shift => {
                return self.copy_selection();
            }
            KeyCode::Char('c') if ctrl => {
                if self.composer.is_empty() {
                    return Action::Quit;
                }
                self.composer.clear();
                return Action::None;
            }
            KeyCode::Char('m') if alt => return Action::ToggleMouse,
            KeyCode::Char('p') if ctrl => return Action::Open(Panel::Models),
            KeyCode::Char('s') if ctrl => return Action::Open(Panel::Sessions),
            KeyCode::Char('k') if ctrl => return Action::Open(Panel::Skills),
            KeyCode::Char('m') if ctrl => return Action::Open(Panel::Mcp),
            KeyCode::Char('b') if ctrl => return Action::Open(Panel::Tasks),
            KeyCode::Char('t') if ctrl => return Action::Open(Panel::Agents),
            KeyCode::Char('r') if ctrl => return Action::Open(Panel::Outputs),
            KeyCode::Char('f') if ctrl => return self.fork(),
            KeyCode::Char('n') if ctrl => return Action::Browser,
            KeyCode::F(1) => return Action::Open(Panel::Help),
            KeyCode::Char('?') if self.composer.is_empty() || self.focus == Focus::Transcript => {
                return Action::Open(Panel::Help);
            }
            KeyCode::BackTab => return Action::CycleEffort,
            KeyCode::PageUp => {
                self.scroll_by(-(self.height.saturating_sub(2).max(1) as i64));
                return Action::None;
            }
            KeyCode::PageDown => {
                self.scroll_by(self.height.saturating_sub(2).max(1) as i64);
                return Action::None;
            }
            KeyCode::Up if shift || ctrl => {
                self.scroll_by(-1);
                return Action::None;
            }
            KeyCode::Down if shift || ctrl => {
                self.scroll_by(1);
                return Action::None;
            }
            KeyCode::Home if ctrl => {
                self.jump_top();
                return Action::None;
            }
            KeyCode::End if ctrl => {
                self.follow_tail();
                return Action::None;
            }
            KeyCode::Esc => {
                if self.selection.take().is_some() {
                    return Action::None;
                }
                if self.viewing.is_some() {
                    self.view_root();
                    return Action::None;
                }
                if self.running_turn.is_some() {
                    self.message = Some("stopping…".into());
                    return Action::Stop;
                }
                if self.focus == Focus::Composer {
                    if kit::is_command(self.composer.text()) {
                        self.composer.clear();
                        self.completion = None;
                    }
                    return Action::Stop;
                }
                self.focus = Focus::Composer;
                return Action::None;
            }
            _ => {}
        }
        match self.focus {
            Focus::Composer => self.composer_key(key, ctrl, alt, shift),
            Focus::Transcript => self.transcript_key(key),
        }
    }

    /// A key while dictating, or Ctrl-Space to start (`docs/specs/speech.md`).
    fn dictation_key(&mut self, key: KeyEvent) {
        self.message = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(dictating) = &mut self.dictation else {
            if kit::is_command(self.composer.text()) {
                self.message = Some("dictation fills the message, not the command line".into());
                return;
            }
            let Some(engine) = self.speech.clone() else {
                self.message = Some("dictation is not available in this terminal".into());
                return;
            };
            self.restore_input();
            match bruh_tui::dictation::Dictating::start(engine.as_ref(), &self.composer) {
                Ok(dictating) => self.dictation = Some(dictating),
                Err(error) => self.message = Some(format!("dictation: {error}")),
            }
            return;
        };
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if let Some(mut dictating) = self.dictation.take() {
                    dictating.splice.remove(&mut self.composer);
                }
            }
            KeyCode::Char(' ') if ctrl => dictating.stop(),
            KeyCode::Esc => dictating.stop(),
            KeyCode::Enter => {
                dictating.send = !self.composer.confirm_root_send;
                dictating.stop();
            }
            _ => {}
        }
    }

    /// What the running dictation reports: words into the composer, and the
    /// message sent when Enter stopped it.
    pub fn dictation_news(&mut self, news: Option<bruh_tui::dictation::News>) -> Action {
        use bruh_tui::dictation::News;
        let Some(dictating) = self.dictation.as_mut() else {
            return Action::None;
        };
        self.dirty = true;
        match news {
            Some(News::Speech(bruh_speech::Event::Text(text))) => {
                // An empty interim update doesn't discard the draft.
                let confirm = self.composer.confirm_root_send;
                dictating
                    .splice
                    .show(&mut self.composer, &text.committed, &text.tentative);
                self.composer.confirm_root_send = confirm;
                Action::None
            }
            Some(News::Speech(bruh_speech::Event::Done(text))) => {
                dictating.splice.show(&mut self.composer, &text, "");
                let send = dictating.send;
                self.dictation = None;
                if send {
                    self.composer_key(
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        false,
                        false,
                        false,
                    )
                } else {
                    Action::None
                }
            }
            Some(News::Speech(bruh_speech::Event::Failed(error)) | News::Recorder(error)) => {
                self.message = Some(format!("dictation: {error}"));
                self.dictation = None;
                self.composer.confirm_root_send &= !self.composer.is_empty();
                Action::None
            }
            None => {
                self.dictation = None;
                self.composer.confirm_root_send &= !self.composer.is_empty();
                Action::None
            }
        }
    }

    fn composer_key(&mut self, key: KeyEvent, ctrl: bool, alt: bool, shift: bool) -> Action {
        if key.code != KeyCode::Tab {
            self.completion = None;
        }
        match key.code {
            KeyCode::Enter if shift || alt || ctrl => self.composer.insert("\n"),
            KeyCode::Char('j') if ctrl => self.composer.insert("\n"),
            KeyCode::Enter => {
                let text = self.composer.text().to_string();
                if text.trim().is_empty() {
                    return if key.modifiers.is_empty() {
                        Action::RetryConnection
                    } else {
                        Action::None
                    };
                }
                if std::mem::take(&mut self.composer.confirm_root_send) {
                    self.say("recipient changed · Enter again to send to root");
                    return Action::None;
                }
                self.composer.edit(Input::submit);
                if kit::is_command(&text) {
                    if commands::is_plugins(&text, &self.beside.commands) {
                        return Action::Plugin(text);
                    }
                    return match commands::parse(&text) {
                        Command::Find(query) => self.find(query),
                        Command::Quit => Action::Quit,
                        Command::Fork => self.fork(),
                        Command::TogglePanel => {
                            self.toggle_panel();
                            Action::None
                        }
                        Command::Browser => Action::Browser,
                        Command::Redraw => Action::Redraw,
                        Command::BrowserProfile(source) => Action::BrowserProfile(source),
                        Command::Open(panel) => Action::Open(panel),
                        Command::Say(said) => {
                            self.message = (!said.is_empty()).then_some(said);
                            Action::None
                        }
                        command => Action::Command(command),
                    };
                }
                self.selection = None;
                return Action::Submit(text);
            }
            // What Ctrl-H always meant to a terminal, and some Backspace keys send.
            KeyCode::Char('h') if ctrl => self.composer.edit(Input::backspace),
            KeyCode::Backspace => self.composer.edit(Input::backspace),
            KeyCode::Delete => self.composer.edit(Input::delete),
            KeyCode::Left => self.composer.go(Input::left),
            KeyCode::Right => self.composer.go(Input::right),
            KeyCode::Home => self.composer.go(Input::home),
            KeyCode::End => self.composer.go(Input::end),
            KeyCode::Char('a') if ctrl => self.composer.go(Input::home),
            KeyCode::Char('e') if ctrl => self.composer.go(Input::end),
            KeyCode::Char('u') if ctrl => self.composer.edit(Input::kill_to_start),
            KeyCode::Char('w') if ctrl => self.composer.delete_word(),
            // A wheel with mouse reporting off arrives as arrows: past the
            // draft's lines they scroll, and recall nothing into it.
            KeyCode::Up if !self.mouse => {
                if !self.composer.go(Input::up) {
                    self.scroll_by(-NOTCH);
                }
            }
            KeyCode::Down if !self.mouse => {
                if !self.composer.go(Input::down) {
                    self.scroll_by(NOTCH);
                }
            }
            KeyCode::Up => {
                if !self.composer.up() && !self.blocks.is_empty() {
                    self.focus = Focus::Transcript;
                    self.focus_block(self.blocks.len() - 1);
                }
            }
            KeyCode::Down => self.composer.down(),
            KeyCode::Tab if kit::is_command(self.composer.text()) => self.complete(),
            KeyCode::Tab if !self.blocks.is_empty() => {
                self.focus = Focus::Transcript;
                let b = self
                    .focused
                    .unwrap_or(self.bottom.0)
                    .min(self.blocks.len() - 1);
                self.focused = None;
                self.focus_block(b);
            }
            KeyCode::Char(c) if !ctrl => {
                let mut buf = [0u8; 4];
                self.composer.insert(c.encode_utf8(&mut buf));
            }
            _ => {}
        }
        Action::None
    }

    /// Tab after `:`: the next command name that fits what was typed.
    fn complete(&mut self) {
        let typed = self.composer.text()[1..].to_string();
        if typed.contains(char::is_whitespace) {
            return;
        }
        let (prefix, index) = match self.completion.take() {
            Some((prefix, index))
                if commands::completions(&prefix, &self.beside.commands)
                    .get(index)
                    .is_some_and(|n| *n == typed) =>
            {
                (prefix, index + 1)
            }
            _ => (typed, 0),
        };
        let names = commands::completions(&prefix, &self.beside.commands);
        if names.is_empty() {
            self.message = Some(format!("no command starts with :{prefix}"));
            return;
        }
        let index = index % names.len();
        let completed = format!(":{}", names[index]);
        self.composer.clear();
        self.composer.insert(&completed);
        self.completion = Some((prefix, index));
    }

    fn transcript_key(&mut self, key: KeyEvent) -> Action {
        if self.blocks.is_empty() || key.modifiers.contains(KeyModifiers::CONTROL) {
            return Action::None;
        }
        let last = self.blocks.len() - 1;
        let focused = self.focused.unwrap_or(last).min(last);
        match key.code {
            KeyCode::Char('/') => return self.find(String::new()),
            KeyCode::Char('n' | 'N') if self.search.is_some() => {
                self.repeat_find(key.code == KeyCode::Char('N'));
            }
            KeyCode::Char('j') | KeyCode::Down => self.focus_block((focused + 1).min(last)),
            KeyCode::Char('k') | KeyCode::Up => self.focus_block(focused.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => {
                self.focus_block(0);
                self.jump_top();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.focus_block(last);
                self.follow_tail();
            }
            KeyCode::Enter | KeyCode::Char(' ') => self.toggle(focused),
            KeyCode::Char('y') => {
                if self.selection.is_some() {
                    return self.copy_selection();
                }
                return Action::Copy(self.blocks[focused].copy_all());
            }
            KeyCode::Char('c') => return Action::Copy(self.blocks[focused].copy_all()),
            KeyCode::Tab | KeyCode::Char('i') => {
                self.restore_input();
            }
            KeyCode::Char(c) => {
                self.restore_input();
                let mut buf = [0u8; 4];
                self.composer.insert(c.encode_utf8(&mut buf));
            }
            _ => {}
        }
        Action::None
    }

    fn marker_at(&self, x: u16, y: u16) -> Option<Marker> {
        self.map
            .markers
            .iter()
            .find(|(rect, _)| rect.contains((x, y).into()))
            .map(|(_, marker)| *marker)
    }

    pub fn mouse(&mut self, mouse: MouseEvent) -> Action {
        let was_dirty = self.dirty;
        self.dirty = true;
        let (x, y) = (mouse.column, mouse.row);
        if self.panel_open && self.map.sidebar.contains((x, y).into()) {
            match mouse.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    self.sidebar
                        .scroll(if mouse.kind == MouseEventKind::ScrollUp {
                            -3
                        } else {
                            3
                        });
                    return Action::None;
                }
                // A transcript drag can finish anywhere, including over the panel.
                MouseEventKind::Drag(_) | MouseEventKind::Up(_)
                    if self.press.is_some() || self.selecting => {}
                _ => return Action::None,
            }
        } else if self.panel_overlay && matches!(mouse.kind, MouseEventKind::Down(_)) {
            self.toggle_panel();
            return Action::None;
        }
        let shift = mouse.modifiers.contains(KeyModifiers::SHIFT);
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(-1),
            MouseEventKind::ScrollDown => self.wheel(1),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(marker) = self.marker_at(x, y) {
                    self.selecting = false;
                    self.clicked = false;
                    self.press = None;
                    return match marker {
                        Marker::CopyRun(b, run) => {
                            let text = self.layout(b).runs.get(run).map(|run| run.text.clone());
                            text.map_or(Action::None, Action::Copy)
                        }
                        Marker::CopyBlock(b) => Action::Copy(self.blocks[b].copy_all()),
                        Marker::Toggle(b) => {
                            self.toggle(b);
                            Action::None
                        }
                    };
                }
                if self.map.below.is_some_and(|r| r.contains((x, y).into())) {
                    self.follow_tail();
                    return Action::None;
                }
                if self.map.composer.contains((x, y).into()) {
                    self.restore_input();
                    return Action::None;
                }
                let Some(pos) = self.pos_at(x, y, false) else {
                    return Action::None;
                };
                if shift && let Some(selection) = &mut self.selection {
                    selection.head = pos;
                    return self.copy_selection();
                }
                let again = self
                    .clicks
                    .at
                    .is_some_and(|(at, cx, cy)| at.elapsed() < MULTI_CLICK && cx == x && cy == y);
                self.clicks.count = if again {
                    (self.clicks.count % 3) + 1
                } else {
                    1
                };
                self.clicks.at = Some((Instant::now(), x, y));
                match self.clicks.count {
                    1 => {
                        self.selection = None;
                        self.press = Some(pos);
                        self.clicked = true;
                        self.focused = Some(pos.block);
                    }
                    2 => {
                        self.press = None;
                        self.selecting = true;
                        self.select_word(pos);
                    }
                    _ => {
                        self.press = None;
                        self.selecting = true;
                        self.select_line(pos);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some(press) = self.press else {
                    return Action::None;
                };
                let area = self.map.transcript;
                // The terminal cannot report above row zero. Reaching it from
                // below scrolls; dragging along it is an ordinary selection.
                let head = self.pos_at(x, y, true);
                self.autoscroll = if y < area.y
                    || (y == area.y
                        && head.is_some_and(|p| (p.block, p.row) != (press.block, press.row)))
                {
                    -1
                } else if y >= area.y + area.height {
                    1
                } else {
                    0
                };
                if let Some(head) = head {
                    if head != press {
                        self.clicked = false;
                        self.selecting = true;
                    }
                    self.selection = Some(Selection {
                        anchor: press,
                        head,
                    });
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.autoscroll = 0;
                let press = self.press.take();
                if self.clicked {
                    self.clicked = false;
                    if let Some(press) = press
                        && self.blocks.get(press.block).is_some_and(Block::toggleable)
                        && self.layout(press.block).heading == Some(press.row)
                    {
                        self.toggle(press.block);
                    }
                    return Action::None;
                }
                if std::mem::take(&mut self.selecting) && self.selection.is_some() {
                    return self.copy_selection();
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                // xterm's extend: where Shift-click is the terminal's own.
                let pos = self.pos_at(x, y, true);
                if let (Some(selection), Some(pos)) = (&mut self.selection, pos) {
                    let (a, b) = selection.ordered();
                    *selection = if pos < a {
                        Selection {
                            anchor: b,
                            head: pos,
                        }
                    } else {
                        Selection {
                            anchor: a,
                            head: pos,
                        }
                    };
                    return self.copy_selection();
                }
            }
            MouseEventKind::Moved => {
                let hover = self.pos_at(x, y, false).map(|pos| pos.block);
                if hover == self.hover {
                    self.dirty = was_dirty;
                }
                self.hover = hover;
            }
            _ => self.dirty = was_dirty,
        }
        Action::None
    }

    /// Dragging past an edge: scroll, and extend the selection to the edge.
    pub fn autoscroll_tick(&mut self) {
        if self.autoscroll == 0 {
            return;
        }
        self.scroll_by(self.autoscroll * 2);
        // The selection can change even if the viewport is already at an edge.
        self.dirty = true;
        if let (Some(press), Some(selection)) = (self.press, &mut self.selection) {
            selection.anchor = press;
            selection.head = if self.autoscroll < 0 {
                Pos {
                    block: self.top.0,
                    row: self.top.1,
                    col: 0,
                }
            } else {
                Pos {
                    block: self.bottom.0,
                    row: self.bottom.1,
                    col: usize::MAX / 2,
                }
            };
        }
    }

    pub fn animating(&self) -> bool {
        !self.anims.is_empty() || self.pending_scroll != 0
    }

    /// A stop must finish before quitting, unless the host cannot answer.
    pub fn exit_ready(&self, offline: bool) -> bool {
        self.quit.requested && (self.running_turn.is_none() || offline)
    }
}

/// Ctrl-Space, which starts and stops dictation. Terminals send it as NUL,
/// which arrives as a control space.
fn dictation_toggle(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL)
}
