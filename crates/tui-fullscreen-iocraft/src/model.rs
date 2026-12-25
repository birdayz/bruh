//! What the full-screen terminal shows and how it reacts: the transcript's
//! blocks, the viewport over them, the selection, the prompt. Everything
//! here is plain state; `ui` draws it with iocraft and `lib` wires it to the
//! connection.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bruh_proto::pb;
use bruh_tui::kit::{self, EntryKind, Origin, Palette, Places, Role, Status};
use bruh_tui::link::{self, Change};
use iocraft::{
    FullscreenMouseEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind, TerminalEvent,
};
use ratatui::style::{Color as RColor, Modifier, Style};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

use crate::blocks::{self, Block, Context, Kind, Rendered, Tool};
use crate::composer::Composer;
use crate::rows::Row;

/// Rows the prompt may take before it scrolls under the caret.
const PROMPT_MAX: usize = 10;
/// Rows under the transcript besides the prompt: the rule above it, the
/// status bar, the hint line.
const CHROME_ROWS: usize = 3;

/// The handles the terminal acts through: the connection's.
pub struct Links {
    pub inbox: Arc<dyn link::Queue>,
    pub commands: Arc<dyn link::CommandSource>,
    pub tasks: Arc<dyn link::TaskView>,
    pub connection: Option<Arc<dyn link::Connection>>,
    pub execution_calls: Option<Arc<dyn link::ExecutionCalls>>,
    pub root: Option<link::Root>,
    /// The terminal owns the conversation (an embedded host): quitting stops
    /// or suspends its turn, rather than detaching.
    pub owned: bool,
    pub daemon: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Composer,
    /// Moving between blocks: j/k, Enter opens, y copies.
    Browse,
}

/// Where the viewport is: following the newest output, or pinned to a row
/// of a block.
#[derive(Clone, Copy, Debug)]
pub struct Viewport {
    pub follow: bool,
    /// The block at the top, and how many of its rows (margin included) are
    /// above the screen.
    pub anchor: usize,
    pub offset: usize,
    /// Output arrived below while pinned.
    pub unseen: bool,
}

/// A block on screen this frame.
pub struct Placed {
    pub block: usize,
    /// Screen row of its first row (after its margin); negative when its
    /// top is scrolled off.
    pub top: i32,
    pub margin: usize,
    pub rendered: Arc<Rendered>,
}

/// A place in the transcript: block, segment, row, column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pos {
    pub block: usize,
    pub seg: usize,
    pub row: usize,
    pub col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Pos,
    pub head: Pos,
}

impl Selection {
    pub fn range(&self) -> (Pos, Pos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// What a copy marker copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Marker {
    pub block: usize,
    pub seg: usize,
    /// The row it sits on, and the rows it copies.
    pub row: usize,
    pub last: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quit {
    No,
    /// Asked (b)ackground / (s)top / (c)ancel.
    Asking,
    /// Waiting for the stopped turn to end.
    Stopping,
}

/// Everything the screen shows besides the transcript, this frame.
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub transcript: usize,
    pub placed: Vec<PlacedView>,
    pub prompt: Vec<Row>,
    pub status: Row,
    pub hint: Row,
    pub unseen: bool,
    pub mouse: bool,
    pub exit: bool,
}

/// A placed block with what is drawn over it.
pub struct PlacedView {
    pub block: usize,
    pub margin: i32,
    pub rendered: Arc<Rendered>,
    /// Per segment: the selected cells, start inclusive, end exclusive.
    pub selected: Vec<Option<crate::ui::Span2>>,
    pub marker: Option<(usize, usize)>,
    pub focused: bool,
}

/// A page of a script's calls, from the call log.
pub type Page = (String, anyhow::Result<pb::ListExecutionCallsResponse>);

pub struct Model {
    pub blocks: Vec<Block>,
    tools: HashMap<String, usize>,
    pub status: Status,
    cost: pb::Cost,
    turn_base: pb::Cost,
    turn_started: Option<Instant>,
    turn_tools: usize,
    tools_progress: (usize, usize),
    last_usage: Option<pb::StepUsage>,
    seen_call: Option<String>,
    pub running_turn: Option<u64>,
    context_known: bool,
    pub composer: Composer,
    pub focus: Focus,
    pub cursor: Option<usize>,
    pub view: Viewport,
    pub placed: Vec<Placed>,
    width: usize,
    transcript: usize,
    pub selection: Option<Selection>,
    dragging: bool,
    /// Where a drag left the transcript: -1 above, 1 below.
    pub drag_edge: i32,
    drag_at: (u16, u16),
    last_click: Option<(Instant, u16, u16, u8)>,
    hover: Option<Pos>,
    pub message: Option<String>,
    pub mouse: bool,
    quit: Quit,
    pub exit: bool,
    pub suspended: bool,
    pub suspend_requested: bool,
    pub palette: Palette,
    places: Places,
    pwd: String,
    pub frame: usize,
    pub links: Links,
    /// Text to put on the clipboard (OSC 52), drained by the frontend.
    pub copied: Vec<String>,
    pages: mpsc::UnboundedSender<Page>,
    wheel_at: Option<Instant>,
    dirty: bool,
    /// Human turns before the first entry shown, for numbering.
    pub human_turns: usize,
}

impl Model {
    pub fn new(
        start: &link::Start,
        palette: Palette,
        links: Links,
    ) -> (Self, mpsc::UnboundedReceiver<Page>) {
        let places = Places {
            cwd: Some(start.cwd.clone()),
            home: start.home.clone(),
            agents: palette.agents.clone(),
            markdown: palette.markdown.clone(),
        };
        let mut status =
            Status::new(start.provider.clone(), start.model.clone()).with_cost(&start.cost);
        status.effort = start.effort.clone().unwrap_or_else(|| "default".into());
        status.phase = kit::phase(start.status.phase.as_known());
        status.window = start.status.context_window;
        let (pages, pages_rx) = mpsc::unbounded_channel();
        let mut model = Model {
            blocks: Vec::new(),
            tools: HashMap::new(),
            status,
            cost: start.cost.clone(),
            turn_base: start.cost.clone(),
            turn_started: None,
            turn_tools: 0,
            tools_progress: (0, 0),
            last_usage: start.status.last_step_usage.as_option().cloned(),
            seen_call: None,
            running_turn: start.status.running_turn,
            context_known: start.cost.steps == 0 || start.context_measured,
            composer: Composer::default(),
            focus: Focus::Composer,
            cursor: None,
            view: Viewport {
                follow: true,
                anchor: 0,
                offset: 0,
                unseen: false,
            },
            placed: Vec::new(),
            width: 80,
            transcript: 20,
            selection: None,
            dragging: false,
            drag_edge: 0,
            drag_at: (0, 0),
            last_click: None,
            hover: None,
            message: None,
            mouse: true,
            quit: Quit::No,
            exit: false,
            suspended: false,
            suspend_requested: false,
            pwd: kit::pwd(&start.cwd, start.home.as_deref()),
            palette,
            places,
            frame: 0,
            links,
            copied: Vec::new(),
            pages,
            wheel_at: None,
            dirty: true,
            human_turns: start.human_turns,
        };
        model.blocks.push(Block::new(Kind::Banner(kit::startup(
            &start.model,
            &start.cwd,
            start.daemon.as_deref(),
            start.session_path.as_deref(),
            &start.context_files,
            start.home.as_deref(),
        ))));
        kit::prewarm(&start.items);
        model.extend_history(&start.items);
        (model, pages_rx)
    }

    /// Take whether anything changed since the last frame was asked for.
    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn mark(&mut self) {
        self.dirty = true;
    }

    /// Something is moving: a spinner, a stream, a drag at the edge.
    pub fn animating(&self) -> bool {
        self.drag_edge != 0
            || self.running_turn.is_some()
            || self.blocks.iter().rev().take(8).any(Block::pending)
    }

    // ---- the transcript ----

    fn push(&mut self, block: Block) {
        if !self.view.follow {
            self.view.unseen = true;
        }
        self.blocks.push(block);
    }

    /// Settled entries, appended as blocks.
    fn extend_history(&mut self, items: &[pb::Entry]) {
        for item in items {
            self.settle(item.clone());
        }
    }

    /// History before what was shown, arrived after the first frame:
    /// prepended under the banner, the viewport kept where it was.
    pub fn prepend_history(&mut self, items: Vec<pb::Entry>) {
        if items.is_empty() {
            return;
        }
        let banner = self.blocks.remove(0);
        let rest = std::mem::take(&mut self.blocks);
        let tools = std::mem::take(&mut self.tools);
        self.blocks.push(banner);
        let follow = self.view.follow;
        self.view.follow = true;
        self.extend_history(&items);
        self.view.follow = follow;
        let added = self.blocks.len() - 1;
        self.blocks.extend(rest);
        for (id, at) in tools {
            self.tools.insert(id, at + added);
        }
        if self.view.anchor > 0 {
            self.view.anchor += added;
        }
        if let Some(cursor) = &mut self.cursor {
            *cursor += added;
        }
        if let Some(sel) = &mut self.selection {
            sel.anchor.block += added;
            sel.head.block += added;
        }
        self.mark();
    }

    /// One settled entry.
    fn settle(&mut self, item: pb::Entry) {
        if item.failed_attempt.unwrap_or(false) {
            return;
        }
        match item.kind {
            Some(EntryKind::ToolCall(call)) => {
                if !self.tools.contains_key(&call.id) {
                    self.tools.insert(call.id.clone(), self.blocks.len());
                    self.push(Block::new(Kind::Tool(Box::new(Tool {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        args: call.args.clone(),
                        ..Default::default()
                    }))));
                }
            }
            Some(EntryKind::ToolResult(result)) => {
                if result.synthetic.is_some() && !self.tools.contains_key(&result.id) {
                    return;
                }
                match self.tools.get(&result.id).copied() {
                    Some(at) if at < self.blocks.len() => {
                        if let Some(tool) = self.blocks[at].tool_mut() {
                            tool.result = Some(*result);
                        }
                        self.blocks[at].touch();
                    }
                    _ => {
                        self.tools.insert(result.id.clone(), self.blocks.len());
                        self.push(Block::new(Kind::Tool(Box::new(Tool {
                            id: result.id.clone(),
                            name: result.id.clone(),
                            result: Some(*result),
                            ..Default::default()
                        }))));
                    }
                }
            }
            Some(EntryKind::Message(message)) => {
                if kit::role(&message) == Role::Assistant {
                    let live = self.take_live();
                    if message.text.trim().is_empty() {
                        return;
                    }
                    let block = Block::new(Kind::Assistant {
                        text: message.text.clone(),
                    });
                    match live {
                        Some(at) => {
                            self.blocks[at] = block;
                        }
                        None => self.push(block),
                    }
                } else {
                    let label = match kit::origin(&message) {
                        None => None,
                        Some(Origin::Runtime) => Some("RUNTIME".to_string()),
                        Some(Origin::Compaction) => Some("CONTEXT".to_string()),
                        Some(_) => Some(match message.sender.as_option() {
                            Some(sender) if !sender.name.is_empty() => {
                                format!("FROM {}", sender.name.to_uppercase())
                            }
                            _ => "AGENT".to_string(),
                        }),
                    };
                    self.push(Block::new(Kind::User {
                        text: message.text.clone(),
                        label,
                    }));
                }
            }
            Some(EntryKind::Reasoning(reasoning)) => {
                let live = self
                    .blocks
                    .iter()
                    .rposition(|b| matches!(b.kind, Kind::Reasoning { live: true, .. }));
                if reasoning.text.trim().is_empty() {
                    if let Some(at) = live {
                        self.blocks.remove(at);
                        self.reindex(at);
                    }
                    return;
                }
                let block = Block::new(Kind::Reasoning {
                    text: reasoning.text.clone(),
                    ms: reasoning.thinking_ms,
                    live: false,
                });
                match live {
                    Some(at) => self.blocks[at] = block,
                    None => self.push(block),
                }
            }
            None => {}
        }
    }

    /// The streaming answer's block, if one is open: its index.
    fn take_live(&mut self) -> Option<usize> {
        self.blocks
            .iter()
            .rposition(|b| matches!(b.kind, Kind::Live(_)))
    }

    /// Block indices after `removed` moved down by one.
    fn reindex(&mut self, removed: usize) {
        for at in self.tools.values_mut() {
            if *at > removed {
                *at -= 1;
            }
        }
        self.selection = None;
    }

    fn note(&mut self, lines: Vec<Line<'static>>) {
        self.push(Block::new(Kind::Note(lines)));
    }

    fn delta(&mut self, kind: pb::delta::Kind, text: &str) {
        if kind == pb::delta::Kind::KIND_REASONING {
            match self.blocks.last_mut() {
                Some(Block {
                    kind:
                        Kind::Reasoning {
                            text: t,
                            live: true,
                            ..
                        },
                    ..
                }) => {
                    t.push_str(text);
                    self.blocks.last_mut().unwrap().touch();
                }
                _ => self.push(Block::new(Kind::Reasoning {
                    text: text.to_string(),
                    ms: None,
                    live: true,
                })),
            }
        } else {
            if !matches!(self.blocks.last().map(|b| &b.kind), Some(Kind::Live(_))) {
                self.push(Block::new(Kind::Live(Box::default())));
            }
            let block = self.blocks.last_mut().unwrap();
            if let Kind::Live(live) = &mut block.kind {
                live.push(text);
            }
            block.touch();
            if !self.view.follow {
                self.view.unseen = true;
            }
        }
    }

    /// News from the root's conversation.
    pub fn news(&mut self, news: link::News) {
        self.mark();
        match news {
            link::News::Started(turn) => {
                self.running_turn = Some(turn);
                self.turn_started = Some(Instant::now());
                self.turn_base = self.cost.clone();
                self.turn_tools = 0;
            }
            link::News::Root(change) => self.change(change),
            link::News::Title { .. } => {}
            link::News::Switch(switch) => {
                self.message = Some(format!("session switch: {}", switch.target_label));
            }
        }
    }

    fn change(&mut self, change: Change) {
        match change {
            Change::Status(status) => self.root_status(&status),
            Change::Delta(delta) => {
                if let Some(kind) = delta.kind.as_known() {
                    self.delta(kind, &delta.text);
                }
            }
            Change::Entry(entry) => self.settle(*entry),
            Change::Notice(notice) => {
                use pb::notice::Level;
                let line = match notice.level.as_known() {
                    Some(Level::LEVEL_ERROR) => kit::error(&notice.text),
                    Some(Level::LEVEL_RETRY) => Line::styled(
                        format!("  ↻ {}", notice.text),
                        Style::default().fg(RColor::Yellow),
                    ),
                    _ => kit::note(&notice.text),
                };
                self.note(vec![line]);
            }
            Change::Progress(progress) => {
                self.message = Some(if progress.total > 0 {
                    format!(
                        "{} {}/{}",
                        progress.purpose, progress.completed, progress.total
                    )
                } else {
                    progress.purpose.clone()
                });
            }
            Change::NestedCall(call) => {
                if let Some(&at) = self.tools.get(&call.id)
                    && let Some(tool) = self.blocks.get_mut(at).and_then(Block::tool_mut)
                {
                    let index = call.index as usize;
                    if index < tool.nested.len() {
                        tool.nested[index] = *call;
                    } else {
                        tool.nested.push(*call);
                    }
                    self.blocks[at].touch();
                }
            }
            Change::TurnEnded(ended) => self.turn_ended(*ended),
            Change::Delivery(_) => {}
        }
    }

    fn root_status(&mut self, status: &pb::AgentStatus) {
        if let Some(cost) = status.cost.as_option()
            && *cost != self.cost
        {
            self.cost = cost.clone();
            self.status.set_cost(cost);
        }
        if let Some(window) = status.context_window {
            self.status.window = Some(window);
        }
        if let Some(usage) = status.last_step_usage.as_option()
            && self.last_usage.as_ref() != Some(usage)
        {
            self.last_usage = Some(usage.clone());
            if !usage.auxiliary {
                self.context_known = true;
                let (elapsed, ttft) = kit::step_timing(usage);
                self.note(vec![kit::step_usage(usage, elapsed, ttft)]);
            }
        }
        if let Some(id) = status.provider.as_option() {
            self.status.provider = link::provider_id(id);
            if !status.model.is_empty() {
                self.status.model = status.model.clone();
            }
            self.status.effort = if status.effort.is_empty() {
                "default".into()
            } else {
                status.effort.clone()
            };
        }
        self.status.phase = kit::phase(status.phase.as_known());
        match status
            .activity
            .as_option()
            .and_then(|call| Some((call.id.as_deref().filter(|id| !id.is_empty())?, call)))
        {
            Some((id, call)) if self.seen_call.as_deref() != Some(id) => {
                self.seen_call = Some(id.to_string());
                self.tools_progress.1 = call.of.unwrap_or(1).max(1) as usize;
                self.turn_tools += 1;
                if !self.tools.contains_key(id) {
                    self.tools.insert(id.to_string(), self.blocks.len());
                    self.push(Block::new(Kind::Tool(Box::new(Tool {
                        id: id.to_string(),
                        name: call.tool.clone(),
                        args: call.args.clone(),
                        ..Default::default()
                    }))));
                }
            }
            None => self.seen_call = None,
            _ => {}
        }
    }

    fn turn_ended(&mut self, ended: pb::TurnEnded) {
        use pb::turn_ended::Reason;
        self.running_turn = None;
        self.status.phase = kit::phase(ended.phase.and_then(|p| p.as_known()));
        if let Some(cost) = ended.cost.as_option()
            && cost.steps > 0
        {
            self.cost = cost.clone();
            self.status.set_cost(cost);
        }
        // Whatever streamed and never settled stays as it was shown.
        if let Some(at) = self.take_live()
            && let Kind::Live(live) = &self.blocks[at].kind
        {
            let text = live.text.clone();
            self.blocks[at] = Block::new(Kind::Assistant { text });
        }
        if !ended.error.is_empty() {
            self.note(vec![kit::error(&ended.error)]);
        }
        let stopped = ended.reason.as_known() == Some(Reason::REASON_STOPPED);
        if stopped {
            self.note(vec![kit::error("interrupted")]);
        }
        for item in ended.interrupted {
            self.settle(item);
        }
        let label = match ended.reason.as_known() {
            Some(Reason::REASON_STOPPED) => "stopped",
            Some(Reason::REASON_FAILED) => "failed",
            _ => "done",
        };
        let turn = kit::cost_since(&self.cost, &self.turn_base);
        let elapsed = self
            .turn_started
            .take()
            .map_or(Duration::ZERO, |t| t.elapsed());
        let footer = kit::turn_footer(label, &turn, self.turn_tools, elapsed);
        let text: String = footer.spans.iter().map(|s| s.content.as_ref()).collect();
        let footer = Line::from(vec![
            Span::styled("▣ ", Style::default().fg(RColor::Rgb(122, 162, 247))),
            Span::styled(
                text.trim_start().to_string(),
                Style::default().add_modifier(Modifier::DIM),
            ),
        ]);
        self.note(vec![footer]);
        self.tools_progress = (0, 0);
        if self.quit == Quit::Stopping {
            self.exit = true;
        }
    }

    /// A replacement snapshot: after falling behind, reconnecting, a switch.
    pub fn recover(&mut self, recovery: link::Recovery) {
        let banner = self.blocks.remove(0);
        self.blocks = vec![banner];
        self.tools.clear();
        self.selection = None;
        self.cursor = None;
        self.view.follow = true;
        self.human_turns = recovery.human_turns;
        self.extend_history(&recovery.items);
        if !recovery.streaming_reasoning.is_empty() {
            self.delta(
                pb::delta::Kind::KIND_REASONING,
                &recovery.streaming_reasoning,
            );
        }
        if !recovery.streaming_text.is_empty() {
            self.delta(pb::delta::Kind::KIND_TEXT, &recovery.streaming_text);
        }
        self.running_turn = recovery.running_turn;
        self.root_status(&recovery.status);
        if let Some(reconnected) = &recovery.reconnected {
            self.message = Some(format!("reconnected after {:?}", reconnected.after));
        }
        if let Some(applied) = recovery.applied {
            let _ = applied.send(());
        }
        self.mark();
    }

    /// A page of a script's calls arrived.
    pub fn page(&mut self, (id, result): Page) {
        let Some(&at) = self.tools.get(&id) else {
            return;
        };
        if let Some(tool) = self.blocks.get_mut(at).and_then(Block::tool_mut) {
            tool.paging = false;
            match result {
                Ok(page) if page.calls.is_empty() => {
                    tool.page_error = Some("not in the call log".into());
                }
                Ok(page) => tool.paged.extend(page.calls),
                Err(error) => tool.page_error = Some(format!("{error:#}")),
            }
            self.blocks[at].touch();
            self.mark();
        }
    }

    fn request_page(&mut self, at: usize) {
        let Some(calls) = self.links.execution_calls.clone() else {
            return;
        };
        let Some(tool) = self.blocks.get_mut(at).and_then(Block::tool_mut) else {
            return;
        };
        let Some((have, total)) = tool.unpaged() else {
            return;
        };
        if tool.paging || tool.page_error.is_some() {
            return;
        }
        tool.paging = true;
        let id = tool.id.clone();
        let future = calls.page(link::CallsRequest {
            agent: None,
            call_id: id.clone(),
            offset: have,
            limit: 200,
            expected_total: total,
        });
        let pages = self.pages.clone();
        tokio::spawn(async move {
            let _ = pages.send((id, future.await));
        });
    }

    // ---- layout ----

    /// Block `i` laid out at the current width.
    pub fn rendered(&mut self, i: usize) -> Arc<Rendered> {
        let cx = Context {
            palette: &self.palette,
            places: &self.places,
            frame: self.frame,
        };
        self.blocks[i].render(self.width, &cx)
    }

    fn margin(&self, i: usize) -> usize {
        self.blocks[i].margin(i.checked_sub(1).map(|j| &self.blocks[j]))
    }

    /// Rows block `i` takes, margin included.
    fn full_height(&mut self, i: usize) -> usize {
        self.rendered(i).height + self.margin(i)
    }

    /// Lay the visible blocks out for a transcript `height` rows tall.
    fn place(&mut self) {
        let height = self.transcript as i64;
        self.placed.clear();
        if self.blocks.is_empty() {
            return;
        }
        if !self.view.follow {
            self.view.anchor = self.view.anchor.min(self.blocks.len() - 1);
            // Pinned: from the anchor down, unless that leaves the bottom
            // short, which is following.
            let mut y = -(self.view.offset as i64);
            let mut i = self.view.anchor;
            while i < self.blocks.len() && y < height {
                y += self.full_height(i) as i64;
                i += 1;
            }
            if y >= height || (self.view.anchor == 0 && self.view.offset == 0) {
                let mut y = -(self.view.offset as i64);
                for i in self.view.anchor..self.blocks.len() {
                    if y >= height {
                        break;
                    }
                    let margin = self.margin(i);
                    let rendered = self.rendered(i);
                    let h = rendered.height + margin;
                    self.placed.push(Placed {
                        block: i,
                        top: (y + margin as i64) as i32,
                        margin,
                        rendered,
                    });
                    y += h as i64;
                }
                return;
            }
            self.view.follow = true;
            self.view.unseen = false;
        }
        // Following: from the newest block up.
        let mut y = height;
        let mut i = self.blocks.len();
        let mut placed = Vec::new();
        while i > 0 && y > 0 {
            i -= 1;
            let margin = self.margin(i);
            let rendered = self.rendered(i);
            y -= (rendered.height + margin) as i64;
            placed.push(Placed {
                block: i,
                top: (y + margin as i64) as i32,
                margin,
                rendered,
            });
        }
        placed.reverse();
        // Shorter than the screen: top-aligned.
        if y > 0 {
            for p in &mut placed {
                p.top -= y as i32;
            }
        }
        self.placed = placed;
    }

    /// Pin the viewport where it is now.
    fn pin(&mut self) {
        if let Some(first) = self.placed.first() {
            self.view.anchor = first.block;
            self.view.offset = (first.margin as i32 - first.top).max(0) as usize;
        }
        self.view.follow = false;
    }

    /// Scroll by `delta` rows: up when negative.
    pub fn scroll(&mut self, delta: i64) {
        if delta == 0 || self.blocks.is_empty() {
            return;
        }
        if self.view.follow {
            if delta > 0 {
                return;
            }
            self.pin();
        }
        let mut offset = self.view.offset as i64 + delta;
        let mut anchor = self.view.anchor;
        while offset < 0 && anchor > 0 {
            anchor -= 1;
            offset += self.full_height(anchor) as i64;
        }
        offset = offset.max(0);
        while anchor + 1 < self.blocks.len() {
            let h = self.full_height(anchor) as i64;
            if offset < h {
                break;
            }
            offset -= h;
            anchor += 1;
        }
        self.view.anchor = anchor;
        self.view.offset = offset as usize;
        // At the bottom: following again.
        let mut below = -offset;
        let mut i = anchor;
        while i < self.blocks.len() && below <= self.transcript as i64 {
            below += self.full_height(i) as i64;
            i += 1;
        }
        if below <= self.transcript as i64 {
            self.view.follow = true;
            self.view.unseen = false;
        }
        self.mark();
    }

    pub fn jump_top(&mut self) {
        self.view = Viewport {
            follow: false,
            anchor: 0,
            offset: 0,
            unseen: self.view.unseen,
        };
        self.mark();
    }

    pub fn jump_bottom(&mut self) {
        self.view.follow = true;
        self.view.unseen = false;
        self.mark();
    }

    /// Bring block `i` into view.
    fn reveal(&mut self, i: usize) {
        let visible = self
            .placed
            .iter()
            .find(|p| p.block == i)
            .map(|p| (p.top, p.top + p.rendered.height as i32));
        match visible {
            Some((top, bottom)) if top >= 0 && bottom <= self.transcript as i32 => {}
            Some((top, _)) if top < 0 => self.scroll(top as i64),
            _ => {
                // Put its bottom at the screen's bottom, or its top at the
                // top when it is taller.
                self.view.follow = false;
                self.view.anchor = i;
                self.view.offset = 0;
                let h = self.full_height(i) as i64;
                let up = (self.transcript as i64 - h).max(0);
                self.scroll(-up);
            }
        }
        self.mark();
    }

    // ---- hit testing and selection ----

    /// The transcript position under screen cell `x`, `y`; clamped into the
    /// nearest row when `clamp`.
    pub fn hit(&self, x: u16, y: u16, clamp: bool) -> Option<Pos> {
        let y = y as i32;
        let mut nearest: Option<(i32, Pos)> = None;
        for placed in &self.placed {
            let mut seg_top = placed.top;
            for (s, seg) in placed.rendered.segments.iter().enumerate() {
                let pad = seg.chrome.pad() as i32;
                let first = seg_top + pad;
                let rows = seg.rows.len() as i32;
                let col = (x as usize).saturating_sub(seg.chrome.left());
                if rows > 0 {
                    if y >= first && y < first + rows {
                        return Some(Pos {
                            block: placed.block,
                            seg: s,
                            row: (y - first) as usize,
                            col,
                        });
                    }
                    if clamp {
                        let (distance, row) = if y < first {
                            (first - y, 0)
                        } else {
                            (y - (first + rows - 1), rows as usize - 1)
                        };
                        if nearest.is_none_or(|(d, _)| distance < d) {
                            let col = if y < first { 0 } else { usize::MAX / 2 };
                            nearest = Some((
                                distance,
                                Pos {
                                    block: placed.block,
                                    seg: s,
                                    row,
                                    col,
                                },
                            ));
                        }
                    }
                }
                seg_top += seg.height() as i32;
            }
        }
        nearest.map(|(_, pos)| pos)
    }

    fn row(&mut self, pos: Pos) -> Option<Row> {
        if pos.block >= self.blocks.len() {
            return None;
        }
        let rendered = self.rendered(pos.block);
        rendered.segments.get(pos.seg)?.rows.get(pos.row).cloned()
    }

    /// The selected text, as it copies.
    pub fn selection_text(&mut self) -> String {
        let Some(sel) = self.selection else {
            return String::new();
        };
        let (start, end) = sel.range();
        let mut pieces: Vec<(Row, usize, usize)> = Vec::new();
        for b in start.block..=end.block.min(self.blocks.len().saturating_sub(1)) {
            let rendered = self.rendered(b);
            for (s, seg) in rendered.segments.iter().enumerate() {
                for (r, row) in seg.rows.iter().enumerate() {
                    let here = Pos {
                        block: b,
                        seg: s,
                        row: r,
                        col: 0,
                    };
                    let row_start = Pos { col: 0, ..here };
                    let row_end = Pos {
                        col: usize::MAX,
                        ..here
                    };
                    if row_end < start || row_start > end {
                        continue;
                    }
                    let from = if (b, s, r) == (start.block, start.seg, start.row) {
                        start.col
                    } else {
                        0
                    };
                    let to = if (b, s, r) == (end.block, end.seg, end.row) {
                        end.col
                    } else {
                        usize::MAX
                    };
                    let mut row = row.clone();
                    // A new block or segment is a new line.
                    if r == 0 {
                        row.join = bruh_md::Join::Line;
                    }
                    pieces.push((row, from, to));
                }
            }
        }
        blocks::copy_text(pieces.iter().map(|(row, from, to)| (row, *from, *to)))
    }

    fn copy(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        let chars = text.chars().count();
        let lines = text.lines().count();
        self.message = Some(format!(
            "copied {chars} character{} ({lines} line{}) to the clipboard",
            if chars == 1 { "" } else { "s" },
            if lines == 1 { "" } else { "s" }
        ));
        self.copied.push(text);
    }

    /// The rows `marker` copies, as text.
    fn marker_text(&mut self, marker: Marker) -> String {
        let rendered = self.rendered(marker.block);
        let Some(seg) = rendered.segments.get(marker.seg) else {
            return String::new();
        };
        let mut rows: Vec<Row> =
            seg.rows[marker.row..=marker.last.min(seg.rows.len() - 1)].to_vec();
        if let Some(first) = rows.first_mut() {
            first.join = bruh_md::Join::Line;
        }
        // A whole block: every segment.
        if marker.row == 0 && marker.last == usize::MAX {
            rows.clear();
            for seg in &rendered.segments {
                for (r, row) in seg.rows.iter().enumerate() {
                    let mut row = row.clone();
                    if r == 0 {
                        row.join = bruh_md::Join::Line;
                    }
                    rows.push(row);
                }
            }
        }
        blocks::copy_text(rows.iter().map(|row| (row, 0, usize::MAX)))
    }

    /// The copy marker under the pointer: on a code block's first row when
    /// over code, else on the block's first row.
    pub fn marker(&mut self) -> Option<Marker> {
        let hover = self.hover?;
        let block = self.blocks.get(hover.block)?;
        if !matches!(
            block.kind,
            Kind::Assistant { .. } | Kind::User { .. } | Kind::Tool(_) | Kind::Reasoning { .. }
        ) {
            return None;
        }
        let rendered = self.rendered(hover.block);
        let seg = rendered.segments.get(hover.seg)?;
        let row = seg.rows.get(hover.row)?;
        if row.code {
            let mut first = hover.row;
            while first > 0 && seg.rows[first - 1].code {
                first -= 1;
            }
            let mut last = hover.row;
            while last + 1 < seg.rows.len() && seg.rows[last + 1].code {
                last += 1;
            }
            return Some(Marker {
                block: hover.block,
                seg: hover.seg,
                row: first,
                last,
            });
        }
        Some(Marker {
            block: hover.block,
            seg: 0,
            row: 0,
            last: usize::MAX,
        })
    }

    // ---- input ----

    pub fn event(&mut self, event: TerminalEvent) {
        match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
            TerminalEvent::FullscreenMouse(mouse) => self.mouse(mouse),
            TerminalEvent::BracketedPaste(text) => {
                if self.quit != Quit::No {
                    return;
                }
                self.focus = Focus::Composer;
                self.composer.insert(&text);
                self.mark();
            }
            TerminalEvent::Resize(..) => {
                self.selection = None;
                self.mark();
            }
            _ => {}
        }
    }

    fn prompt_width(&self) -> usize {
        self.width.saturating_sub(3).max(1)
    }

    fn key(&mut self, key: KeyEvent) {
        self.mark();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if self.quit == Quit::Asking {
            self.quit_choice(key);
            return;
        }
        if !matches!(key.code, KeyCode::Char('c') if ctrl) {
            self.message = None;
        }
        // Everywhere.
        match key.code {
            KeyCode::Char('c') if ctrl && shift => {
                let text = self.selection_text();
                self.copy(text);
                return;
            }
            KeyCode::Char('c') if ctrl => {
                if self.quit == Quit::Stopping {
                    // Asked twice: leave without waiting.
                    self.exit = true;
                } else if self.selection.is_some_and(|s| !s.is_empty()) {
                    let text = self.selection_text();
                    self.copy(text);
                    self.selection = None;
                } else if !self.composer.is_empty() {
                    self.composer.clear();
                } else {
                    self.request_quit();
                }
                return;
            }
            KeyCode::Char('d')
                if ctrl && self.composer.is_empty() && self.focus == Focus::Composer =>
            {
                self.request_quit();
                return;
            }
            KeyCode::F(2) => {
                self.mouse = !self.mouse;
                self.message = Some(if self.mouse {
                    "mouse on: drag selects, wheel scrolls".into()
                } else {
                    "mouse off: the terminal selects and copies natively (F2 to turn back on)"
                        .into()
                });
                return;
            }
            KeyCode::PageUp => {
                self.scroll(-(self.transcript.saturating_sub(2).max(1) as i64));
                return;
            }
            KeyCode::PageDown => {
                self.scroll(self.transcript.saturating_sub(2).max(1) as i64);
                return;
            }
            KeyCode::Home if ctrl => {
                self.jump_top();
                return;
            }
            KeyCode::End if ctrl => {
                self.jump_bottom();
                return;
            }
            KeyCode::Up if shift => {
                self.scroll(-1);
                return;
            }
            KeyCode::Down if shift => {
                self.scroll(1);
                return;
            }
            KeyCode::Char('l') if ctrl => {
                for block in &mut self.blocks {
                    block.touch();
                }
                return;
            }
            KeyCode::Esc if self.running_turn.is_some() && self.focus == Focus::Composer => {
                self.stop_turn();
                return;
            }
            KeyCode::Esc if self.selection.is_some() => {
                self.selection = None;
                return;
            }
            KeyCode::Tab if !self.composer.text().starts_with(':') => {
                self.focus = match self.focus {
                    Focus::Composer => {
                        if self.cursor.is_none() {
                            self.cursor = self.placed.last().map(|p| p.block);
                        }
                        Focus::Browse
                    }
                    Focus::Browse => Focus::Composer,
                };
                return;
            }
            _ => {}
        }
        match self.focus {
            Focus::Browse => self.browse_key(key),
            Focus::Composer => self.composer_key(key, ctrl, shift || alt),
        }
    }

    fn composer_key(&mut self, key: KeyEvent, ctrl: bool, newline: bool) {
        let width = self.prompt_width();
        let c = &mut self.composer;
        match key.code {
            KeyCode::Enter if newline => c.insert("\n"),
            KeyCode::Char('j') if ctrl => c.insert("\n"),
            KeyCode::Enter => self.submit(),
            KeyCode::Char('u') if ctrl => c.kill_to_start(),
            KeyCode::Char('k') if ctrl => c.kill_to_end(),
            KeyCode::Char('w') if ctrl => c.delete_word(),
            KeyCode::Char('a') if ctrl => c.home(),
            KeyCode::Char('e') if ctrl => c.end(),
            KeyCode::Char('h') if ctrl => c.backspace(),
            KeyCode::Char(_) if ctrl => {}
            KeyCode::Char(ch) => {
                let mut buf = [0; 4];
                c.insert(ch.encode_utf8(&mut buf));
            }
            KeyCode::Backspace => c.backspace(),
            KeyCode::Delete => c.delete(),
            KeyCode::Left => c.left(),
            KeyCode::Right => c.right(),
            KeyCode::Home => c.home(),
            KeyCode::End => c.end(),
            KeyCode::Up => {
                // With the mouse off, the terminal turns the wheel into
                // arrows: on an empty prompt they scroll.
                if !self.mouse && c.is_empty() {
                    self.scroll(-3);
                } else {
                    c.up(width);
                }
            }
            KeyCode::Down => {
                if !self.mouse && c.is_empty() {
                    self.scroll(3);
                } else {
                    c.down(width);
                }
            }
            _ => {}
        }
    }

    fn browse_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let half = (self.transcript / 2).max(1) as i64;
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.move_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_cursor(-1),
            KeyCode::Char('d') if ctrl => self.scroll(half),
            KeyCode::Char('u') if ctrl => self.scroll(-half),
            KeyCode::Char('g') | KeyCode::Home => {
                self.jump_top();
                self.cursor = Some(0);
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.jump_bottom();
                self.cursor = Some(self.blocks.len().saturating_sub(1));
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(at) = self.cursor {
                    self.toggle(at);
                }
            }
            KeyCode::Char('y') if self.selection.is_some_and(|s| !s.is_empty()) => {
                let text = self.selection_text();
                self.copy(text);
            }
            KeyCode::Char('y') => {
                if let Some(at) = self.cursor {
                    let text = self.marker_text(Marker {
                        block: at,
                        seg: 0,
                        row: 0,
                        last: usize::MAX,
                    });
                    self.copy(text);
                }
            }
            KeyCode::Char('m') => {
                self.mouse = !self.mouse;
            }
            KeyCode::Esc | KeyCode::Char('i') | KeyCode::Char('q') => self.focus = Focus::Composer,
            KeyCode::Char(ch) if !ctrl => {
                // Typing goes to the prompt.
                self.focus = Focus::Composer;
                let mut buf = [0; 4];
                self.composer.insert(ch.encode_utf8(&mut buf));
            }
            _ => {}
        }
    }

    fn move_cursor(&mut self, by: i64) {
        let len = self.blocks.len();
        if len == 0 {
            return;
        }
        let mut at = self.cursor.unwrap_or(len - 1) as i64;
        loop {
            at += by;
            if at < 0 || at >= len as i64 {
                return;
            }
            if !matches!(self.blocks[at as usize].kind, Kind::Note(_)) {
                break;
            }
        }
        self.cursor = Some(at as usize);
        self.reveal(at as usize);
    }

    /// Open or close block `at` in place.
    pub fn toggle(&mut self, at: usize) {
        let Some(block) = self.blocks.get_mut(at) else {
            return;
        };
        if !block.expandable() {
            return;
        }
        block.expanded = !block.expanded;
        block.touch();
        let expanded = block.expanded;
        self.selection = None;
        if expanded {
            self.request_page(at);
        }
        // Keep the block's top where it was when it opens above the fold.
        if let Some(p) = self.placed.iter().find(|p| p.block == at)
            && p.top < 0
            && self.view.follow
        {
            self.pin();
        }
        self.mark();
    }

    fn submit(&mut self) {
        let Some(text) = self.composer.take() else {
            return;
        };
        let line = text.trim();
        if line.starts_with(':') {
            match line {
                ":q" | ":quit" | ":exit" => self.request_quit(),
                _ => match self.links.commands.prepare(line) {
                    Ok(Some(response)) => {
                        self.message = response.message.clone().filter(|m| !m.is_empty());
                    }
                    Ok(None) => {
                        self.message = Some(format!(
                            "{line}: not available in the full-screen prototype (use the inline terminal)"
                        ));
                    }
                    Err(error) => {
                        self.composer.restore(&text);
                        self.message = Some(format!("{error:#}"));
                    }
                },
            }
            return;
        }
        if let Err(error) = self.links.inbox.push_user(text.clone()) {
            self.composer.restore(&text);
            self.message = Some(format!("not sent: {error:#}"));
            return;
        }
        self.jump_bottom();
    }

    fn stop_turn(&mut self) {
        if let (Some(turn), Some(root)) = (self.running_turn, &self.links.root) {
            root.stop(turn);
            self.message = Some(format!("stopping turn {turn}…"));
        }
    }

    fn offline(&self) -> bool {
        self.links
            .connection
            .as_ref()
            .is_some_and(|c| !c.state().is_connected())
    }

    /// Ctrl-C on an empty prompt, Ctrl-D, `:q`.
    pub fn request_quit(&mut self) {
        if !self.links.owned || self.running_turn.is_none() || self.offline() {
            self.exit = true;
            return;
        }
        if self.links.daemon {
            self.quit = Quit::Asking;
            self.message = Some(
                "A turn is still running: (b)ackground (the daemon continues it) / (s)top / (c)ancel"
                    .into(),
            );
            return;
        }
        self.quit_stop();
    }

    fn quit_stop(&mut self) {
        self.quit = Quit::Stopping;
        self.stop_turn();
        self.message =
            Some("stopping the turn before quitting… (Ctrl-C again to leave now)".into());
    }

    fn quit_choice(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('b') | KeyCode::Char('B') => {
                if let Some(root) = self.links.root.take() {
                    root.suspend();
                }
                self.suspended = true;
                self.suspend_requested = true;
                self.exit = true;
            }
            KeyCode::Char('s') | KeyCode::Char('S') => self.quit_stop(),
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Esc => {
                self.quit = Quit::No;
                self.message = Some("not quitting".into());
            }
            _ => {}
        }
    }

    /// The host asked the terminal to end (a signal).
    pub fn exit_request(&mut self, request: bruh_tui::ExitRequest) {
        match request {
            bruh_tui::ExitRequest::Suspend => {
                if let Some(root) = self.links.root.take() {
                    root.suspend();
                }
                self.suspended = self.running_turn.is_some();
                self.suspend_requested = true;
            }
            bruh_tui::ExitRequest::Stop => self.stop_turn(),
        }
        self.exit = true;
        self.mark();
    }

    fn mouse(&mut self, event: FullscreenMouseEvent) {
        let (x, y) = (event.column, event.row);
        let in_transcript = (y as usize) < self.transcript;
        match event.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                // A notch is three rows; a high-resolution wheel or a
                // touchpad sends a burst of events, each a row.
                let now = Instant::now();
                let burst = self
                    .wheel_at
                    .is_some_and(|at| now.duration_since(at) < Duration::from_millis(15));
                self.wheel_at = Some(now);
                let rows = if burst { 1 } else { 3 };
                let up = matches!(event.kind, MouseEventKind::ScrollUp);
                self.scroll(if up { -rows } else { rows });
                if self.dragging
                    && let Some(pos) = self.hit(x, y, true)
                    && let Some(sel) = &mut self.selection
                {
                    sel.head = pos;
                }
            }
            MouseEventKind::Down(MouseButton::Left) if in_transcript => {
                self.mark();
                let Some(pos) = self.hit(x, y, true) else {
                    self.selection = None;
                    return;
                };
                // The copy marker.
                if let Some(marker) = self.marker()
                    && pos.block == marker.block
                    && pos.seg == marker.seg
                    && pos.row == marker.row
                    && self.on_marker(pos)
                {
                    let text = self.marker_text(marker);
                    self.copy(text);
                    return;
                }
                let now = Instant::now();
                let count = match self.last_click {
                    Some((at, cx, cy, n))
                        if now.duration_since(at) < Duration::from_millis(400)
                            && cx == x
                            && cy == y =>
                    {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                self.last_click = Some((now, x, y, count));
                if event.modifiers.contains(KeyModifiers::SHIFT)
                    && let Some(sel) = &mut self.selection
                {
                    sel.head = pos;
                    self.dragging = true;
                    return;
                }
                self.selection = Some(match count {
                    2 => {
                        let (from, to) = self
                            .row(pos)
                            .map_or((pos.col, pos.col), |r| r.word_at(pos.col));
                        Selection {
                            anchor: Pos { col: from, ..pos },
                            head: Pos { col: to, ..pos },
                        }
                    }
                    3 => self.line_at(pos),
                    _ => Selection {
                        anchor: pos,
                        head: pos,
                    },
                });
                self.dragging = true;
                self.drag_at = (x, y);
            }
            // Shift-click is the terminal's own (native selection), so a
            // right click extends the selection, as in xterm.
            MouseEventKind::Down(MouseButton::Right) if in_transcript => {
                if let (Some(pos), Some(sel)) = (self.hit(x, y, true), &mut self.selection) {
                    sel.head = pos;
                    let text = self.selection_text();
                    self.copy(text);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                self.mark();
                self.drag_at = (x, y);
                self.drag_edge = if y == 0 {
                    -1
                } else if y as usize >= self.transcript.saturating_sub(1) {
                    1
                } else {
                    0
                };
                if let Some(pos) =
                    self.hit(x, y.min(self.transcript.saturating_sub(1) as u16), true)
                    && let Some(sel) = &mut self.selection
                {
                    sel.head = pos;
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.dragging => {
                self.mark();
                self.dragging = false;
                self.drag_edge = 0;
                match self.selection {
                    Some(sel) if !sel.is_empty() => {
                        let text = self.selection_text();
                        self.copy(text);
                    }
                    Some(sel) => {
                        // A click: on a heading it opens the block.
                        self.selection = None;
                        let pos = sel.anchor;
                        self.cursor = Some(pos.block);
                        if pos.seg == 0 && pos.row == 0 {
                            self.toggle(pos.block);
                        }
                    }
                    None => {}
                }
            }
            MouseEventKind::Moved | MouseEventKind::Drag(_) => {
                let hover = if in_transcript {
                    self.hit(x, y, false)
                } else {
                    None
                };
                let before = (self.hover.map(|h| (h.block, h.seg, h.row)), self.marker());
                self.hover = hover;
                if before != (hover.map(|h| (h.block, h.seg, h.row)), self.marker()) {
                    self.mark();
                }
            }
            _ => {}
        }
    }

    /// Whether `pos` is on the copy marker's cells.
    fn on_marker(&self, pos: Pos) -> bool {
        let Some(p) = self.placed.iter().find(|p| p.block == pos.block) else {
            return false;
        };
        let Some(seg) = p.rendered.segments.get(pos.seg) else {
            return false;
        };
        let width = seg.chrome.content_width(self.width);
        pos.col + 3 >= width
    }

    /// A triple click: the logical line under `pos`, wrapped rows and all.
    fn line_at(&mut self, pos: Pos) -> Selection {
        let rendered = self.rendered(pos.block);
        let Some(seg) = rendered.segments.get(pos.seg) else {
            return Selection {
                anchor: pos,
                head: pos,
            };
        };
        let mut first = pos.row;
        while first > 0 && seg.rows[first].join != bruh_md::Join::Line {
            first -= 1;
        }
        let mut last = pos.row;
        while last + 1 < seg.rows.len() && seg.rows[last + 1].join != bruh_md::Join::Line {
            last += 1;
        }
        Selection {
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
        }
    }

    /// One step of scrolling while a drag is held past an edge.
    pub fn drag_tick(&mut self) {
        if self.drag_edge == 0 || !self.dragging {
            return;
        }
        self.scroll(self.drag_edge as i64 * 2);
        let y = if self.drag_edge < 0 {
            0
        } else {
            self.transcript.saturating_sub(1) as u16
        };
        if let Some(pos) = self.hit(self.drag_at.0, y, true)
            && let Some(sel) = &mut self.selection
        {
            sel.head = pos;
        }
    }

    // ---- the frame ----

    /// Lay out a frame `width` by `height`.
    pub fn frame(&mut self, width: usize, height: usize) -> Frame {
        let width = width.max(20);
        if width != self.width {
            self.width = width;
            self.selection = None;
        }
        let prompt = self.prompt_rows();
        self.transcript = height.saturating_sub(prompt.len() + CHROME_ROWS).max(1);
        self.place();
        let marker = self.marker();
        let selection = self.selection.map(|s| s.range());
        let placed = self
            .placed
            .iter()
            .enumerate()
            .map(|(n, p)| PlacedView {
                block: p.block,
                margin: if n == 0 { p.top } else { p.margin as i32 },
                rendered: p.rendered.clone(),
                selected: p
                    .rendered
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(s, seg)| {
                        let (start, end) = selection?;
                        let first = Pos {
                            block: p.block,
                            seg: s,
                            row: 0,
                            col: 0,
                        };
                        let last = Pos {
                            block: p.block,
                            seg: s,
                            row: seg.rows.len().saturating_sub(1),
                            col: usize::MAX,
                        };
                        if end < first || start > last || seg.rows.is_empty() {
                            return None;
                        }
                        let a = if start < first {
                            (0, 0)
                        } else {
                            (start.row, start.col)
                        };
                        let b = if end > last {
                            (seg.rows.len() - 1, usize::MAX)
                        } else {
                            (end.row, end.col)
                        };
                        Some((a, b))
                    })
                    .collect(),
                marker: marker
                    .filter(|m| m.block == p.block)
                    .map(|m| (m.seg, m.row)),
                focused: self.focus == Focus::Browse && self.cursor == Some(p.block),
            })
            .collect();
        Frame {
            width,
            height,
            transcript: self.transcript,
            placed,
            prompt,
            status: self.status_row(),
            hint: self.hint_row(),
            unseen: self.view.unseen && !self.view.follow,
            mouse: self.mouse,
            exit: self.exit,
        }
    }

    fn prompt_rows(&self) -> Vec<Row> {
        let accent = Style::default().fg(RColor::Rgb(122, 162, 247));
        let caret = Style::default().add_modifier(Modifier::REVERSED);
        let focused = self.focus == Focus::Composer && self.quit == Quit::No;
        if self.composer.is_empty() {
            let mut spans = vec![Span::styled("> ", accent)];
            if focused {
                spans.push(Span::styled(" ", caret));
            }
            let placeholder = match (self.running_turn.is_some(), self.focus) {
                (_, Focus::Browse) => " browsing the transcript · Tab or Esc to write",
                (true, _) => " queue a message · Esc stops the turn",
                (false, _) => " Ask anything · Shift-Enter for a new line",
            };
            spans.push(Span::styled(
                placeholder,
                Style::default().add_modifier(Modifier::DIM),
            ));
            return vec![Row::new(Line::from(spans))];
        }
        let layout = self.composer.layout(self.prompt_width());
        let first = layout.caret.0.saturating_sub(PROMPT_MAX - 1);
        let first = first.min(layout.rows.len().saturating_sub(PROMPT_MAX));
        layout
            .rows
            .iter()
            .enumerate()
            .skip(first)
            .take(PROMPT_MAX)
            .map(|(r, text)| {
                // Rows scrolled off above: say so where the marker was.
                let mark = if r == 0 {
                    "> "
                } else if r == first {
                    "↑ "
                } else {
                    "  "
                };
                let mut spans = vec![Span::styled(mark, accent)];
                if focused && r == layout.caret.0 {
                    let col = layout.caret.1;
                    let row = Row::new(Line::from(text.clone()));
                    let before = row.columns(0, col);
                    let at = row.columns(col, col + 1);
                    let after = if at.is_empty() {
                        String::new()
                    } else {
                        row.columns(col + UnicodeWidthStr::width(at.as_str()), usize::MAX)
                    };
                    spans.push(Span::raw(before));
                    spans.push(Span::styled(
                        if at.is_empty() { " ".to_string() } else { at },
                        caret,
                    ));
                    spans.push(Span::raw(after));
                } else {
                    spans.push(Span::raw(text.clone()));
                }
                Row::new(Line::from(spans))
            })
            .collect()
    }

    fn status_row(&self) -> Row {
        let activity = kit::Activity {
            tasks: self.links.tasks.tally(),
            tools: self.tools_progress,
            agents: Vec::new(),
            plugins: self.links.commands.statuses(),
        };
        Row::new(kit::status_line(
            &self.status,
            activity,
            &self.pwd,
            self.width,
            &self.palette,
            self.context_known,
            self.offline(),
        ))
    }

    fn hint_row(&self) -> Row {
        let dim = Style::default().add_modifier(Modifier::DIM);
        if let Some(message) = &self.message {
            return Row::new(Line::from(vec![
                Span::styled(" › ", Style::default().fg(RColor::Yellow)),
                Span::raw(kit::clip_columns(message, self.width.saturating_sub(4))),
            ]));
        }
        let mut hints: Vec<&str> = Vec::new();
        match self.focus {
            Focus::Browse => hints.extend([
                "j/k move",
                "enter open",
                "y copy",
                "g/G top/bottom",
                "esc write",
            ]),
            Focus::Composer => {
                if self.running_turn.is_some() {
                    hints.push("esc stop");
                }
                hints.extend(["tab browse", "pgup/pgdn scroll", "drag copies"]);
                hints.push(if self.mouse {
                    "F2 native select"
                } else {
                    "F2 mouse on"
                });
                hints.push("ctrl+c quit");
            }
        }
        let mut spans = vec![Span::raw(" ")];
        if !self.mouse {
            spans.push(Span::styled(
                "MOUSE OFF ",
                Style::default().fg(RColor::Yellow),
            ));
        }
        if !self.view.follow {
            spans.push(Span::styled("SCROLLED ", Style::default().fg(RColor::Cyan)));
        }
        spans.push(Span::styled(hints.join(" · "), dim));
        Row::new(Line::from(spans))
    }

    /// How the terminal ended, for its owner.
    pub fn final_session(&self) -> bruh_tui::FinalSession {
        let snapshot = self.links.inbox.snapshot();
        bruh_tui::FinalSession {
            path: link::path(&snapshot.session_path),
            provider: self.status.provider.clone(),
            model: self.status.model.clone(),
            effort: (self.status.effort != "default").then(|| self.status.effort.clone()),
            steps: self.cost.steps,
            suspended: self.suspended,
            suspend_requested: self.suspend_requested,
        }
    }

    /// The newest blocks taking at most `rows` rows at `width`, for printing
    /// to the normal screen on exit.
    pub fn tail_blocks(&mut self, width: usize, rows: usize) -> Vec<(i32, Arc<Rendered>)> {
        self.width = width.max(20);
        let mut out = Vec::new();
        let mut used = 0;
        let mut i = self.blocks.len();
        while i > 0 && used < rows {
            i -= 1;
            let rendered = self.rendered(i);
            let margin = self.margin(i);
            used += rendered.height + margin;
            out.push((margin as i32, rendered));
        }
        out.reverse();
        if let Some(first) = out.first_mut() {
            first.0 = 0;
        }
        out
    }
}
