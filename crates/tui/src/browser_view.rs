//! The agent's browser, live in the terminal: Ctrl-N or `:browser`.
//!
//! Frames are JPEGs of the page (`LiveBrowser::frame`), drawn with kitty
//! graphics, sixel or half blocks (`graphics`). Clicking the picture takes
//! control as the web view's takeover does; then the mouse and keyboard go to
//! the page, and what the human does is recorded for their next message.

use super::*;
use bruh_browser::live as page;
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use futures_util::future::BoxFuture;
use graphics::{Caps, Placement, Protocol};
use image::RgbImage;
use ratatui::style::{Color, Modifier, Style};
use std::io::Write as _;

#[cfg(test)]
mod tests;

/// What the terminal needs of a conversation's browsers. In process this is
/// the `BrowserCatalog` itself; an attached terminal would proxy it.
pub trait BrowserView: Send + Sync {
    /// Agents with a browser, in the order they were created.
    fn agents(&self) -> Vec<String>;
    /// Bumped whenever a status may have changed.
    fn changes(&self) -> tokio::sync::watch::Receiver<u64>;
    fn status(&self, agent: &str) -> BoxFuture<'static, Option<page::Status>>;
    fn open(&self, agent: &str) -> BoxFuture<'static, Result<()>>;
    fn frame(
        &self,
        agent: &str,
        since: Option<String>,
    ) -> BoxFuture<'static, Result<Option<page::Frame>>>;
    fn take_control(&self, agent: &str) -> BoxFuture<'static, Result<()>>;
    fn release_control(&self, agent: &str) -> BoxFuture<'static, Result<()>>;
    fn set_private(&self, agent: &str, on: bool) -> Result<()>;
    fn mark(&self, agent: &str, note: String) -> BoxFuture<'static, Result<()>>;
    fn input(&self, agent: &str, events: Vec<page::Input>) -> BoxFuture<'static, Result<()>>;
    /// What the human did and has not yet told `agent`, now handed over.
    fn take_activity(&self, agent: &str) -> BoxFuture<'static, Option<page::Activity>>;
    /// Put taken steps back: the message they were going with was refused.
    fn restore_activity(&self, activity: page::Activity);
}

impl BrowserView for bruh_browser::BrowserCatalog {
    fn agents(&self) -> Vec<String> {
        self.browsers()
            .iter()
            .map(|b| b.agent().to_string())
            .collect()
    }

    fn changes(&self) -> tokio::sync::watch::Receiver<u64> {
        bruh_browser::BrowserCatalog::changes(self)
    }

    fn status(&self, agent: &str) -> BoxFuture<'static, Option<page::Status>> {
        let browser = self.get(agent);
        Box::pin(async move { Some(browser?.status().await) })
    }

    fn open(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        let browser = self.get(agent);
        Box::pin(async move { found(browser)?.open().await })
    }

    fn frame(
        &self,
        agent: &str,
        since: Option<String>,
    ) -> BoxFuture<'static, Result<Option<page::Frame>>> {
        let browser = self.get(agent);
        Box::pin(async move {
            found(browser)?
                .frame(None, FRAME_QUALITY, since.as_deref())
                .await
        })
    }

    fn take_control(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        let browser = self.get(agent);
        Box::pin(async move { found(browser)?.take_control().await })
    }

    fn release_control(&self, agent: &str) -> BoxFuture<'static, Result<()>> {
        let browser = self.get(agent);
        Box::pin(async move { found(browser)?.release_control().await })
    }

    fn set_private(&self, agent: &str, on: bool) -> Result<()> {
        found(self.get(agent))?.set_private(on)
    }

    fn mark(&self, agent: &str, note: String) -> BoxFuture<'static, Result<()>> {
        let browser = self.get(agent);
        Box::pin(async move { found(browser)?.mark(&note, None).await })
    }

    fn input(&self, agent: &str, events: Vec<page::Input>) -> BoxFuture<'static, Result<()>> {
        let browser = self.get(agent);
        Box::pin(async move { found(browser)?.input(None, events).await.map(|_| ()) })
    }

    fn take_activity(&self, agent: &str) -> BoxFuture<'static, Option<page::Activity>> {
        let catalog = self.clone();
        let agent = agent.to_string();
        Box::pin(async move { catalog.take_activity(&agent).await })
    }

    fn restore_activity(&self, activity: page::Activity) {
        bruh_browser::BrowserCatalog::restore_activity(self, activity);
    }
}

fn found(browser: Option<page::LiveBrowser>) -> Result<page::LiveBrowser> {
    browser.ok_or_else(|| anyhow::anyhow!("that agent has no browser any more"))
}

/// JPEG quality of a frame: text stays crisp, a frame stays small.
const FRAME_QUALITY: u8 = 85;
/// Polling an unchanged page backs off to this.
const IDLE_POLL: Duration = Duration::from_millis(250);
/// After input, the page is looked at again this soon.
const INPUT_POLL: Duration = Duration::from_millis(15);
/// How long a note stays in the footer.
const NOTE_FOR: Duration = Duration::from_secs(5);
/// Lines a wheel notch scrolls, in CSS pixels.
const WHEEL_STEP: f64 = 100.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// The agent drives; keys belong to the panel.
    Watching,
    /// Asked for control; input waits for it.
    Taking,
    /// The human drives: keys and pointer go to the page.
    Driving,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Prompt {
    Address,
    Mark,
}

#[derive(Debug, PartialEq)]
enum Outcome {
    Stay,
    Close,
    /// Something to do that the loop runs: it may wait on the browser.
    Do(Command),
}

#[derive(Debug, PartialEq)]
enum Command {
    Take,
    Release,
    Open,
    Mark(String),
    Private(bool),
    Agent(isize),
}

/// What is drawn of the page, rendered off the UI thread.
enum Picture {
    Bytes(Vec<u8>),
    Blocks(RgbImage),
}

struct Rendered {
    etag: String,
    at: Placement,
    picture: Picture,
}

/// The panel's state, apart from the terminal and the jobs in flight.
struct Panel {
    agent: String,
    caps: Caps,
    /// The pixels of one cell; (1, 2) for half blocks.
    cell: (u32, u32),
    status: Option<page::Status>,
    mode: Mode,
    prompt: Option<(Prompt, String)>,
    note: Option<(String, Instant)>,
    /// The last frame, kept to redraw at a new size without asking again.
    frame: Option<Arc<page::Frame>>,
    /// Where the picture goes at the current size, if there is one.
    target: Option<Placement>,
    /// What is on screen now.
    shown: Option<(String, Placement)>,
    /// The bytes on screen, to repaint after the screen was cleared.
    bytes: Option<Arc<Vec<u8>>>,
    blocks: Option<(Placement, RgbImage)>,
    /// The screen must be cleared before the next paint: the picture moved.
    clear: bool,
    pending: Vec<page::Input>,
    /// A button is held on the page, so a drag outside still reaches it.
    pressed: bool,
    /// This view took control and has not handed it back: closing must.
    took: bool,
    /// Bumped when control changes hands here: a status asked for before
    /// that is stale, whatever it says.
    epoch: u64,
    /// Until then, a status saying the agent drives may predate our take
    /// (an attached terminal's statuses arrive on their own stream).
    settled: Instant,
    /// A frame that could not be drawn, so it is not tried again.
    failed: Option<String>,
}

impl Panel {
    fn new(agent: String, caps: Caps) -> Self {
        let cell = match caps.protocol {
            Protocol::Blocks => (1, 2),
            _ => caps.cell.unwrap_or((8, 16)),
        };
        Panel {
            agent,
            caps,
            cell,
            status: None,
            mode: Mode::Watching,
            prompt: None,
            note: None,
            frame: None,
            target: None,
            shown: None,
            bytes: None,
            blocks: None,
            clear: true,
            pending: Vec::new(),
            pressed: false,
            took: false,
            epoch: 0,
            settled: Instant::now(),
            failed: None,
        }
    }

    fn running(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.running)
    }

    fn viewport(&self) -> (u32, u32) {
        self.status.as_ref().map_or((1280, 800), |s| s.viewport)
    }

    fn say(&mut self, note: impl Into<String>) {
        self.note = Some((note.into(), Instant::now()));
    }

    fn tabs(&self) -> &[page::Tab] {
        self.status.as_ref().map_or(&[], |s| &s.tabs)
    }

    fn active_tab(&self) -> Option<usize> {
        let status = self.status.as_ref()?;
        let active = status.active_tab.as_ref()?;
        status.tabs.iter().position(|t| &t.id == active)
    }

    /// The rows the picture may use: under the headline (and the tabs, when
    /// there are several), above the footer.
    fn area(&self, size: Rect) -> Rect {
        let top = 1 + u16::from(self.tabs().len() > 1);
        Rect::new(
            0,
            top.min(size.height),
            size.width,
            size.height.saturating_sub(top + 1),
        )
    }

    /// Recompute where the picture goes; a move clears the screen first.
    fn fit(&mut self, size: Rect) {
        let area = self.area(size);
        let source = self
            .frame
            .as_ref()
            .map_or(self.viewport(), |f| (f.width, f.height));
        let target = graphics::place(
            (area.x, area.y, area.width, area.height),
            self.cell,
            source,
            self.caps.protocol,
        );
        if target != self.target {
            self.target = target;
            self.forget_picture();
        }
    }

    /// The picture on screen is no longer right: clear it away.
    fn forget_picture(&mut self) {
        if self.shown.take().is_some() || self.bytes.is_some() {
            self.clear = true;
        }
        self.bytes = None;
        self.blocks = None;
    }

    /// The page point under a mouse event, in viewport CSS pixels, and whether
    /// it is on the picture at all. Outside, the point is clamped to its edge.
    fn page_point(&self, event: &MouseEvent) -> Option<((f64, f64), bool)> {
        let at = self.target?;
        let (cw, ch) = (f64::from(self.cell.0), f64::from(self.cell.1));
        let (px, py) = if self.caps.pixel_mouse && self.caps.protocol != Protocol::Blocks {
            // crossterm takes one from every coordinate, as cells are
            // 1-based; a 0-based pixel 0 wraps to the top of the range.
            let unwrap = |v: u16| if v >= u16::MAX - 1 { 0.0 } else { f64::from(v) };
            (unwrap(event.column), unwrap(event.row))
        } else {
            (
                f64::from(event.column) * cw + cw / 2.0,
                f64::from(event.row) * ch + ch / 2.0,
            )
        };
        let x = (px - f64::from(at.origin.0)) / f64::from(at.width);
        let y = (py - f64::from(at.origin.1)) / f64::from(at.height);
        let inside = (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y);
        let (vw, vh) = self.viewport();
        let clamp = |v: f64, max: u32| {
            (v.clamp(0.0, 1.0) * f64::from(max))
                .min(f64::from(max) - 1.0)
                .max(0.0)
        };
        Some(((clamp(x, vw), clamp(y, vh)), inside))
    }

    fn queue(&mut self, input: page::Input) {
        // Only the latest of a run of moves matters.
        if let (
            page::Input::Pointer {
                kind: page::Pointer::Move,
                ..
            },
            Some(page::Input::Pointer {
                kind: page::Pointer::Move,
                ..
            }),
        ) = (&input, self.pending.last())
        {
            self.pending.pop();
        }
        self.pending.push(input);
    }

    fn mouse(&mut self, event: MouseEvent) -> Outcome {
        if self.prompt.is_some() {
            return Outcome::Stay;
        }
        let Some((point, inside)) = self.page_point(&event) else {
            return Outcome::Stay;
        };
        let (x, y) = point;
        let button = |b: MouseButton| match b {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
        };
        let driving = self.mode != Mode::Watching;
        match event.kind {
            MouseEventKind::Down(b) if inside => {
                self.pressed = true;
                self.queue(page::Input::Pointer {
                    kind: page::Pointer::Move,
                    x,
                    y,
                    button: 0,
                });
                self.queue(page::Input::Pointer {
                    kind: page::Pointer::Down,
                    x,
                    y,
                    button: button(b),
                });
                if !driving {
                    return Outcome::Do(Command::Take);
                }
            }
            MouseEventKind::Up(b) if driving && self.pressed => {
                self.pressed = false;
                self.queue(page::Input::Pointer {
                    kind: page::Pointer::Up,
                    x,
                    y,
                    button: button(b),
                });
            }
            MouseEventKind::Drag(_) if driving && self.pressed => {
                self.queue(page::Input::Pointer {
                    kind: page::Pointer::Move,
                    x,
                    y,
                    button: 0,
                });
            }
            MouseEventKind::Moved if driving && inside => {
                self.queue(page::Input::Pointer {
                    kind: page::Pointer::Move,
                    x,
                    y,
                    button: 0,
                });
            }
            MouseEventKind::ScrollUp
            | MouseEventKind::ScrollDown
            | MouseEventKind::ScrollLeft
            | MouseEventKind::ScrollRight
                if inside =>
            {
                if !driving {
                    self.say("click the page or press c to take control");
                    return Outcome::Stay;
                }
                let (dx, dy) = match event.kind {
                    MouseEventKind::ScrollUp => (0.0, -WHEEL_STEP),
                    MouseEventKind::ScrollDown => (0.0, WHEEL_STEP),
                    MouseEventKind::ScrollLeft => (-WHEEL_STEP, 0.0),
                    _ => (WHEEL_STEP, 0.0),
                };
                // Shift turns a vertical wheel sideways, as browsers do.
                let (dx, dy) = if event.modifiers.contains(KeyModifiers::SHIFT) {
                    (dy, dx)
                } else {
                    (dx, dy)
                };
                self.queue(page::Input::Wheel {
                    x,
                    y,
                    delta_x: dx,
                    delta_y: dy,
                });
            }
            _ => {}
        }
        Outcome::Stay
    }

    fn key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if ctrl && key.code == KeyCode::Char('n') {
            return Outcome::Close;
        }
        if let Some((prompt, text)) = &mut self.prompt {
            match key.code {
                KeyCode::Esc => self.prompt = None,
                KeyCode::Enter => {
                    let (prompt, text) = (*prompt, std::mem::take(text));
                    self.prompt = None;
                    let text = text.trim().to_string();
                    match prompt {
                        Prompt::Address if !text.is_empty() => {
                            self.queue(page::Input::Navigate(text));
                        }
                        Prompt::Mark => return Outcome::Do(Command::Mark(text)),
                        Prompt::Address => {}
                    }
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char(c) if !ctrl && !alt => text.push(c),
                _ => {}
            }
            return Outcome::Stay;
        }
        if self.mode == Mode::Watching {
            return self.watching_key(key);
        }
        let tabs = self.tabs().len();
        let tab = |panel: &Panel, step: isize| {
            let at = panel.active_tab()? as isize;
            let next = (at + step).rem_euclid(tabs.max(1) as isize) as usize;
            Some(panel.tabs()[next].id.clone())
        };
        match key.code {
            KeyCode::Char('g') if ctrl => return Outcome::Do(Command::Release),
            KeyCode::Char('l') if ctrl => {
                let url = self
                    .active_tab()
                    .map(|i| self.tabs()[i].url.clone())
                    .unwrap_or_default();
                self.prompt = Some((Prompt::Address, url));
            }
            KeyCode::F(5) => self.queue(page::Input::Reload),
            KeyCode::Char('r') if ctrl => self.queue(page::Input::Reload),
            KeyCode::Left if alt => self.queue(page::Input::Back),
            KeyCode::Right if alt => self.queue(page::Input::Forward),
            KeyCode::PageUp | KeyCode::PageDown if ctrl => {
                let step = if key.code == KeyCode::PageUp { -1 } else { 1 };
                if let Some(id) = tab(self, step) {
                    self.queue(page::Input::SelectTab(id));
                }
            }
            KeyCode::Char('t') if ctrl => self.queue(page::Input::NewTab(None)),
            KeyCode::Char('w') if ctrl => {
                if tabs > 1
                    && let Some(i) = self.active_tab()
                {
                    let id = self.tabs()[i].id.clone();
                    self.queue(page::Input::CloseTab(id));
                } else {
                    self.say("the last tab stays open");
                }
            }
            KeyCode::F(2) => {
                let on = !self.status.as_ref().is_some_and(|s| s.private_mode);
                return Outcome::Do(Command::Private(on));
            }
            KeyCode::F(3) => self.prompt = Some((Prompt::Mark, String::new())),
            _ => {
                for input in page_keys(key) {
                    self.queue(input);
                }
            }
        }
        Outcome::Stay
    }

    fn watching_key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
            KeyCode::Char('c') | KeyCode::Enter => {
                if self.running() {
                    Outcome::Do(Command::Take)
                } else {
                    Outcome::Do(Command::Open)
                }
            }
            KeyCode::Char('o') if !self.running() => Outcome::Do(Command::Open),
            KeyCode::Char('m') if self.running() => {
                self.prompt = Some((Prompt::Mark, String::new()));
                Outcome::Stay
            }
            KeyCode::Char(']') | KeyCode::Tab => Outcome::Do(Command::Agent(1)),
            KeyCode::Char('[') | KeyCode::BackTab => Outcome::Do(Command::Agent(-1)),
            _ => Outcome::Stay,
        }
    }

    fn draw(&mut self, frame: &mut ratatui::Frame) {
        let size = frame.area();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let width = usize::from(size.width);
        // Headline: what this is, whose, where it is, who drives.
        let status = self.status.as_ref();
        let (badge, badge_style) = match (self.mode, status) {
            (Mode::Driving, Some(s)) if s.private_mode => (
                " YOU DRIVE · PRIVATE ",
                Style::default().fg(Color::Black).bg(Color::Magenta),
            ),
            (Mode::Driving, _) => (
                " YOU DRIVE ",
                Style::default().fg(Color::Black).bg(Color::Yellow),
            ),
            (Mode::Taking, _) => (" taking control… ", Style::default().fg(Color::Yellow)),
            (Mode::Watching, Some(s)) if s.human => {
                (" paused for you ", Style::default().fg(Color::Yellow))
            }
            (Mode::Watching, Some(s)) if s.running => (" watching ", panel::muted()),
            _ => (" not running ", panel::muted()),
        };
        let place = self
            .active_tab()
            .map(|i| {
                let tab = &self.tabs()[i];
                if tab.title.trim().is_empty() {
                    tab.url.clone()
                } else {
                    format!("{} · {}", tab.title.trim(), tab.url)
                }
            })
            .unwrap_or_default();
        let head = format!("Browser · {}", self.agent);
        let room = width.saturating_sub(head.width() + badge.width() + 3);
        let place = panel::fit(&place, room as u16);
        let gap = width.saturating_sub(head.width() + 3 + place.width() + badge.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(head, panel::title()),
                Span::styled(" · ", panel::muted()),
                Span::raw(place),
                Span::raw(" ".repeat(gap)),
                Span::styled(badge, badge_style.add_modifier(Modifier::BOLD)),
            ])),
            Rect::new(0, 0, size.width, 1),
        );
        if self.tabs().len() > 1 {
            let active = self.active_tab();
            let mut spans = Vec::new();
            for (i, tab) in self.tabs().iter().enumerate() {
                let name = if tab.title.trim().is_empty() {
                    &tab.url
                } else {
                    tab.title.trim()
                };
                let label = format!(" {} {} ", i + 1, panel::fit(name, 24));
                spans.push(if Some(i) == active {
                    Span::styled(label, panel::selected())
                } else {
                    Span::styled(label, panel::muted())
                });
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect::new(0, 1, size.width, 1),
            );
        }
        let area = self.area(size);
        if let Some((at, image)) = &self.blocks {
            let buffer = frame.buffer_mut();
            for row in 0..at.height / 2 {
                for col in 0..at.width {
                    let (x, y) = (at.col + col as u16, at.row + row as u16);
                    if x >= size.width || y >= area.y + area.height {
                        continue;
                    }
                    let top = image.get_pixel(col, row * 2).0;
                    let bottom = image.get_pixel(col, row * 2 + 1).0;
                    if let Some(cell) = buffer.cell_mut((x, y)) {
                        cell.set_symbol("▀")
                            .set_fg(Color::Rgb(top[0], top[1], top[2]))
                            .set_bg(Color::Rgb(bottom[0], bottom[1], bottom[2]));
                    }
                }
            }
        } else if self.shown.is_none() && area.height > 0 {
            let text = match (status, self.mode) {
                (None, _) => "Looking for the browser…".to_string(),
                (Some(s), _) if !s.running => format!(
                    "{}'s browser is not running.  Press o to start Firefox.",
                    self.agent
                ),
                _ => "Waiting for the first frame…".to_string(),
            };
            let y = area.y + area.height / 2;
            frame.render_widget(
                Paragraph::new(Line::styled(text, panel::muted()))
                    .alignment(ratatui::layout::Alignment::Center),
                Rect::new(0, y, size.width, 1),
            );
        }
        // Footer: a prompt, else a note, else the keys.
        let footer = Rect::new(0, size.height - 1, size.width, 1);
        let line = if let Some((prompt, text)) = &self.prompt {
            let label = match prompt {
                Prompt::Address => "Go to: ",
                Prompt::Mark => "Mark this moment, with a note: ",
            };
            Line::from(vec![
                Span::styled(label, Style::default().fg(panel::ACCENT)),
                Span::raw(text.clone()),
                Span::styled("█", Style::default().fg(panel::ACCENT)),
                Span::styled("   Enter ok · Esc cancel", panel::muted()),
            ])
        } else if let Some((note, _)) = &self.note {
            Line::styled(note.clone(), Style::default().fg(Color::Yellow))
        } else {
            match self.mode {
                Mode::Watching if self.running() => panel::hints(&[
                    ("click/c", "take control"),
                    ("m", "mark"),
                    ("[ ]", "agent"),
                    ("Esc/Ctrl-N", "close"),
                ]),
                Mode::Watching => panel::hints(&[
                    ("o", "start Firefox"),
                    ("[ ]", "agent"),
                    ("Esc/Ctrl-N", "close"),
                ]),
                _ => panel::hints(&[
                    ("Ctrl-G", "hand back"),
                    ("Ctrl-L", "address"),
                    ("Alt-←/→", "history"),
                    ("F5", "reload"),
                    ("Ctrl-PgUp/PgDn", "tabs"),
                    ("F2", "private"),
                    ("F3", "mark"),
                    ("Ctrl-N", "close"),
                ]),
            }
        };
        frame.render_widget(Paragraph::new(line), footer);
    }
}

/// A key as the page would get it: modifiers pressed around it, as DOM
/// `KeyboardEvent.key` values. Keys a page cannot be sent give nothing.
fn page_keys(key: KeyEvent) -> Vec<page::Input> {
    let mut shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let name = match key.code {
        KeyCode::Char(c) => {
            // A typed capital already carries its shift.
            if !c.is_alphabetic() || c.is_uppercase() {
                shift = false;
            }
            c.to_string()
        }
        KeyCode::Enter => "Enter".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => {
            shift = true;
            "Tab".into()
        }
        KeyCode::Esc => "Escape".into(),
        KeyCode::Left => "ArrowLeft".into(),
        KeyCode::Right => "ArrowRight".into(),
        KeyCode::Up => "ArrowUp".into(),
        KeyCode::Down => "ArrowDown".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PageUp".into(),
        KeyCode::PageDown => "PageDown".into(),
        KeyCode::Delete => "Delete".into(),
        KeyCode::Insert => "Insert".into(),
        KeyCode::F(n) if (1..=12).contains(&n) => format!("F{n}"),
        _ => return Vec::new(),
    };
    let mut held = Vec::new();
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        held.push("Control");
    }
    if key.modifiers.contains(KeyModifiers::ALT) {
        held.push("Alt");
    }
    if key.modifiers.contains(KeyModifiers::SUPER) {
        held.push("Meta");
    }
    if shift {
        held.push("Shift");
    }
    let mut out = Vec::new();
    for m in &held {
        out.push(page::Input::Key {
            down: true,
            key: (*m).into(),
        });
    }
    out.push(page::Input::Key {
        down: true,
        key: name.clone(),
    });
    out.push(page::Input::Key {
        down: false,
        key: name,
    });
    for m in held.iter().rev() {
        out.push(page::Input::Key {
            down: false,
            key: (*m).into(),
        });
    }
    out
}

/// Mouse reporting for the panel's lifetime: buttons, drags and motion, in
/// SGR encoding, in pixels when the terminal can.
struct Mouse {
    pixels: bool,
}

impl Mouse {
    fn capture(pixels: bool) -> Result<Self> {
        let mut out = std::io::stdout();
        out.write_all(b"\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h")?;
        if pixels {
            out.write_all(b"\x1b[?1016h")?;
        }
        out.flush()?;
        Ok(Mouse { pixels })
    }
}

impl Drop for Mouse {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        if self.pixels {
            let _ = out.write_all(b"\x1b[?1016l");
        }
        let _ = out.write_all(b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l");
        let _ = out.flush();
    }
}

/// Wait for an optional job; never, when there is none. Cancel-safe: the job
/// stays where it is until it finishes.
async fn job<T>(slot: &mut Option<BoxFuture<'static, T>>) -> T {
    match slot {
        Some(future) => {
            let value = future.await;
            *slot = None;
            value
        }
        None => std::future::pending().await,
    }
}

fn render(frame: Arc<page::Frame>, at: Placement, protocol: Protocol) -> Result<Rendered> {
    let image = graphics::decode_scaled(&frame.jpeg, at.width, at.height)?;
    let picture = match protocol {
        Protocol::Kitty => Picture::Bytes(graphics::kitty(&image, &at)),
        Protocol::Sixel => Picture::Bytes(graphics::sixel(&image, &at)),
        Protocol::Blocks => Picture::Blocks(image),
    };
    Ok(Rendered {
        etag: frame.etag.clone(),
        at,
        picture,
    })
}

impl Ui {
    /// What the human did in `agent`'s browser and has not yet told it, as
    /// the block their message `line` carries, and the steps to put back if
    /// that message is refused. A command carries nothing.
    pub(super) async fn browser_activity(
        &self,
        agent: &str,
        line: &str,
    ) -> (String, Option<page::Activity>) {
        let Some(view) = &self.opts.browser else {
            return (String::new(), None);
        };
        if input::is_command(line) {
            return (String::new(), None);
        }
        match view.take_activity(agent).await {
            Some(activity) => (activity.prompt_block(), Some(activity)),
            None => (String::new(), None),
        }
    }

    /// The agent shown on screen, if it has a browser; else the root's.
    fn browser_agent(&self, view: &dyn BrowserView) -> String {
        let agents = view.agents();
        let wanted = self
            .viewing
            .as_ref()
            .map_or(bruh_agents::ROOT, |v| v.name.as_str());
        if agents.iter().any(|a| a == wanted) {
            wanted.to_string()
        } else {
            agents
                .into_iter()
                .next()
                .unwrap_or_else(|| bruh_agents::ROOT.to_string())
        }
    }

    /// What this terminal can draw, asked once.
    async fn graphics(&mut self, keys: &mut Keys) -> Caps {
        if let Some(caps) = self.graphics {
            return caps;
        }
        keys.pause().await;
        let replies = tokio::task::spawn_blocking(|| graphics::query(Duration::from_millis(500)))
            .await
            .unwrap_or_default();
        keys.resume();
        let fallback = crossterm::terminal::window_size().ok().and_then(|size| {
            (size.width > 0 && size.columns > 0 && size.rows > 0).then(|| {
                (
                    u32::from(size.width) / u32::from(size.columns),
                    u32::from(size.height) / u32::from(size.rows),
                )
            })
        });
        let caps = graphics::parse(
            &replies,
            std::env::var(graphics::OVERRIDE).ok().as_deref(),
            fallback,
        );
        self.graphics = Some(caps);
        caps
    }

    pub(super) async fn show_browser(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        let Some(view) = self.opts.browser.clone() else {
            self.message = Some("this session has no browser to show".into());
            return Ok(());
        };
        let agent = self.browser_agent(view.as_ref());
        let result = {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            // Asked on the alternate screen: a terminal that prints what it
            // does not understand prints it where nothing is kept.
            let caps = self.graphics(keys).await;
            // Pixel reports are 0-based in some terminals; crossterm's
            // parser subtracts one, which only an unoptimized build traps.
            let pixels = caps.pixel_mouse
                && caps.protocol != Protocol::Blocks
                && !cfg!(debug_assertions);
            let caps = Caps {
                pixel_mouse: pixels,
                ..caps
            };
            let _mouse = Mouse::capture(pixels)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut panel = Panel::new(agent, caps);
            let outcome = self
                .browser_loop(&mut term, &mut panel, view.as_ref(), keys, width)
                .await;
            if caps.protocol == Protocol::Kitty {
                let mut out = std::io::stdout();
                let _ = out.write_all(&graphics::kitty_delete());
                let _ = out.flush();
            }
            // Leaving hands the browser back: a human who closed the view is
            // not still driving a page they cannot see.
            let mut said = None;
            // Only control this view took: another viewer's is theirs.
            if (panel.took || panel.mode != Mode::Watching)
                && let Err(error) = view.release_control(&panel.agent).await
            {
                said = Some(format!("could not hand the browser back: {error:#}"));
            }
            if said.is_none()
                && let Some(status) = view.status(&panel.agent).await
                && status.recorded_steps > 0
            {
                let n = status.recorded_steps;
                said = Some(format!(
                    "{n} browser step{} will go to {} with your next message",
                    if n == 1 { "" } else { "s" },
                    panel.agent
                ));
            }
            if let Some(said) = said {
                self.message = Some(said);
            }
            outcome
        };
        self.refit_with_keys(screen, keys).await?;
        result
    }

    async fn browser_loop(
        &mut self,
        term: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        panel: &mut Panel,
        view: &dyn BrowserView,
        keys: &mut Keys,
        width: usize,
    ) -> Result<()> {
        let mut changes = view.changes();
        let status = |view: &dyn BrowserView, panel: &Panel| {
            let epoch = panel.epoch;
            let asked = view.status(&panel.agent);
            Some(Box::pin(async move { (epoch, asked.await) })
                as BoxFuture<'static, (u64, Option<page::Status>)>)
        };
        let mut status_job = status(view, panel);
        // A change arrived while a status was being asked for.
        let mut status_again = false;
        let mut frame_job: Option<BoxFuture<'static, Result<Option<page::Frame>>>> = None;
        let mut render_job: Option<BoxFuture<'static, (String, Result<Rendered>)>> = None;
        let mut input_job: Option<BoxFuture<'static, Result<()>>> = None;
        let mut command_job: Option<BoxFuture<'static, (Command, Result<()>)>> = None;
        let mut next_frame: Option<Instant> = None;
        let mut idle = INPUT_POLL;
        let mut status_due = Instant::now() + Duration::from_secs(1);
        let mut rerender = false;
        loop {
            // Lay out, start what is due, draw.
            let size = term.size()?;
            let size = Rect::new(0, 0, size.width, size.height);
            panel.fit(size);
            if panel
                .note
                .as_ref()
                .is_some_and(|(_, at)| at.elapsed() > NOTE_FOR)
            {
                panel.note = None;
            }
            if render_job.is_none()
                && let (Some(frame), Some(at)) = (panel.frame.clone(), panel.target)
                && panel.failed.as_ref() != Some(&frame.etag)
                && (rerender
                    || panel
                        .shown
                        .as_ref()
                        .is_none_or(|(etag, shown)| *etag != frame.etag || *shown != at))
            {
                rerender = false;
                let protocol = panel.caps.protocol;
                let etag = frame.etag.clone();
                render_job = Some(Box::pin(async move {
                    let rendered = tokio::task::spawn_blocking(move || render(frame, at, protocol))
                        .await
                        .map_err(anyhow::Error::from)
                        .and_then(|r| r);
                    (etag, rendered)
                }));
            }
            if !panel.running() {
                next_frame = None;
            }
            let can_fetch = frame_job.is_none() && render_job.is_none() && panel.running();
            if can_fetch && next_frame.is_none_or(|due| due <= Instant::now()) {
                let since = panel
                    .shown
                    .as_ref()
                    .filter(|(_, at)| Some(*at) == panel.target)
                    .map(|(etag, _)| etag.clone())
                    .or_else(|| panel.failed.clone());
                frame_job = Some(view.frame(&panel.agent, since));
                next_frame = None;
            }
            if input_job.is_none() && panel.mode == Mode::Driving && !panel.pending.is_empty() {
                let events = std::mem::take(&mut panel.pending);
                input_job = Some(view.input(&panel.agent, events));
            }
            if panel.mode == Mode::Watching && command_job.is_none() {
                // Input made while control was being taken, then refused.
                panel.pending.clear();
                panel.pressed = false;
            }
            self.paint_browser(term, panel)?;

            // Only a fetch that could start is waited for; else this spins.
            let can_fetch = frame_job.is_none() && render_job.is_none() && panel.running();
            let wait = next_frame
                .filter(|_| can_fetch)
                .map(tokio::time::Instant::from_std);
            tokio::select! {
                wake = self.panel_wake(keys, width) => {
                    let event = match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    };
                    let outcome = match event {
                        Some(Ok(TermEvent::Key(key))) if key.kind != KeyEventKind::Release => panel.key(key),
                        Some(Ok(TermEvent::Mouse(mouse))) => panel.mouse(mouse),
                        Some(Ok(TermEvent::Paste(text))) => {
                            if let Some((_, prompt)) = &mut panel.prompt {
                                prompt.push_str(&text.replace(['\n', '\r'], " "));
                            } else if panel.mode != Mode::Watching {
                                panel.queue(page::Input::Text(text));
                            }
                            Outcome::Stay
                        }
                        Some(Ok(TermEvent::Resize(..))) => {
                            if panel.caps.protocol != Protocol::Blocks
                                && let Ok(size) = crossterm::terminal::window_size()
                                && size.width > 0
                                && size.columns > 0
                                && size.rows > 0
                            {
                                panel.cell = (
                                    u32::from(size.width) / u32::from(size.columns),
                                    u32::from(size.height) / u32::from(size.rows),
                                );
                            }
                            panel.forget_picture();
                            panel.target = None;
                            Outcome::Stay
                        }
                        Some(Ok(_)) => Outcome::Stay,
                        Some(Err(_)) | None => Outcome::Close,
                    };
                    match outcome {
                        Outcome::Stay => {}
                        Outcome::Close => {
                                // What was typed or pressed last still lands,
                                // a held button included, before handing back.
                            if panel.mode == Mode::Driving {
                                let pending = std::mem::take(&mut panel.pending);
                                let last = (!pending.is_empty())
                                    .then(|| view.input(&panel.agent, pending));
                                let flush = async {
                                    if let Some(input) = input_job.take() {
                                        let _ = input.await;
                                    }
                                    if let Some(last) = last {
                                        let _ = last.await;
                                    }
                                };
                                let _ = tokio::time::timeout(Duration::from_secs(2), flush).await;
                            }
                            // A take still on its way would land after the
                            // release that follows, holding the browser for
                            // nobody (attached, they travel separately).
                            if panel.mode == Mode::Taking
                                && let Some(take) = command_job.take()
                            {
                                let _ = tokio::time::timeout(Duration::from_secs(15), take).await;
                            }
                            return Ok(());
                        }
                        Outcome::Do(Command::Agent(_)) if command_job.is_some() => {
                            panel.say("one moment…");
                        }
                        Outcome::Do(Command::Agent(step)) => {
                            match switch_agent(view, panel, step) {
                                // Nothing in flight may land on the new browser.
                                Ok(()) => {
                                    status_job = status(view, panel);
                                    frame_job = None;
                                    render_job = None;
                                    input_job = None;
                                    command_job = None;
                                    next_frame = Some(Instant::now());
                                }
                                Err(error) => panel.say(format!("{error:#}")),
                            }
                        }
                        Outcome::Do(command) if command_job.is_none() => {
                            command_job = Some(self.browser_command(view, panel, command));
                        }
                        Outcome::Do(_) => panel.say("one moment…"),
                    }
                    if !panel.pending.is_empty() {
                        idle = INPUT_POLL;
                        next_frame = Some(Instant::now() + INPUT_POLL);
                    }
                }
                _ = changes.changed() => {
                    if status_job.is_none() {
                        status_job = status(view, panel);
                    } else {
                        status_again = true;
                    }
                }
                (epoch, answer) = job(&mut status_job) => {
                    if std::mem::take(&mut status_again) || epoch != panel.epoch {
                        status_job = status(view, panel);
                    }
                    if epoch != panel.epoch {
                        continue;
                    }
                    let was_running = panel.running();
                    panel.status = answer;
                    status_due = Instant::now() + Duration::from_secs(2);
                    if let Some(answer) = &panel.status {
                        // Control returned elsewhere (another viewer).
                        if !answer.human
                            && panel.mode == Mode::Driving
                            && Instant::now() >= panel.settled
                        {
                            panel.mode = Mode::Watching;
                            panel.took = false;
                            panel.say("control went back to the agent");
                        }
                    }
                    if !panel.running() {
                        if panel.frame.take().is_some() {
                            panel.forget_picture();
                        }
                    } else if !was_running {
                        next_frame = Some(Instant::now());
                    }
                }
                frame = job(&mut frame_job) => {
                    match frame {
                        Ok(Some(frame)) => {
                            idle = INPUT_POLL;
                            panel.frame = Some(Arc::new(frame));
                        }
                        Ok(None) => {
                            idle = (idle * 2).min(IDLE_POLL);
                            next_frame = Some(Instant::now() + idle);
                        }
                        Err(_) => {
                            // Usually the browser closing: the status says.
                            next_frame = Some(Instant::now() + IDLE_POLL);
                            if status_job.is_none() {
                                status_job = status(view, panel);
                            }
                        }
                    }
                }
                (etag, rendered) = job(&mut render_job) => {
                    match rendered {
                        Ok(rendered) if Some(rendered.at) == panel.target => {
                            panel.failed = None;
                            match rendered.picture {
                                Picture::Bytes(bytes) => panel.bytes = Some(Arc::new(bytes)),
                                Picture::Blocks(image) => panel.blocks = Some((rendered.at, image)),
                            }
                            panel.shown = Some((rendered.etag, rendered.at));
                            self.paint_browser(term, panel)?;
                            if let Some(bytes) = &panel.bytes {
                                write_picture(bytes)?;
                            }
                        }
                        Ok(_) => rerender = true,
                        Err(error) => {
                            panel.failed = Some(etag);
                            next_frame = Some(Instant::now() + IDLE_POLL);
                            panel.say(format!("could not draw the page: {error:#}"));
                        }
                    }
                }
                result = job(&mut input_job) => {
                    if let Err(error) = result {
                        panel.say(format!("{error:#}"));
                    }
                    next_frame = Some(Instant::now() + INPUT_POLL);
                }
                done = job(&mut command_job) => {
                    let (command, result) = done;
                    match (&command, &result) {
                        (Command::Take, Ok(())) => {
                            panel.mode = Mode::Driving;
                            panel.took = true;
                            panel.epoch += 1;
                            panel.settled = Instant::now() + Duration::from_millis(1500);
                            panel.say("you have the browser · Ctrl-G hands it back");
                        }
                        (Command::Take, Err(error)) => {
                            panel.mode = Mode::Watching;
                            panel.say(format!("could not take control: {error:#}"));
                        }
                        (Command::Release, Ok(())) => {
                            panel.mode = Mode::Watching;
                            panel.took = false;
                            panel.epoch += 1;
                            panel.say("handed back to the agent");
                        }
                        (Command::Open, Ok(())) => next_frame = Some(Instant::now()),
                        (Command::Mark(_), Ok(())) => panel.say("marked"),
                        (Command::Private(on), Ok(())) => panel.say(if *on {
                            "private: nothing you do is recorded"
                        } else {
                            "recording again"
                        }),
                        (Command::Agent(_), Ok(())) => {}
                        (_, Err(error)) => panel.say(format!("{error:#}")),
                    }
                    if status_job.is_none() {
                        status_job = status(view, panel);
                    } else {
                        status_again = true;
                    }
                }
                _ = async {
                    match wait {
                        Some(due) => tokio::time::sleep_until(due).await,
                        None => std::future::pending().await,
                    }
                } => {}
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(status_due)) => {
                    status_due = Instant::now() + Duration::from_secs(2);
                    if status_job.is_none() {
                        status_job = status(view, panel);
                    }
                }
            }
        }
    }

    /// Start a command that may wait on the browser. Panel state that must
    /// change at once changes here; the rest when it is done.
    fn browser_command(
        &self,
        view: &dyn BrowserView,
        panel: &mut Panel,
        command: Command,
    ) -> BoxFuture<'static, (Command, Result<()>)> {
        let agent = panel.agent.clone();
        let done =
            |command: Command, result: Result<()>| -> BoxFuture<'static, (Command, Result<()>)> {
                Box::pin(async move { (command, result) })
            };
        match command {
            Command::Take => {
                panel.mode = Mode::Taking;
                let take = view.take_control(&agent);
                Box::pin(async move { (Command::Take, take.await) })
            }
            Command::Release => {
                let release = view.release_control(&agent);
                Box::pin(async move { (Command::Release, release.await) })
            }
            Command::Open => {
                panel.say("starting Firefox…");
                let open = view.open(&agent);
                Box::pin(async move { (Command::Open, open.await) })
            }
            Command::Mark(note) => {
                let mark = view.mark(&agent, note.clone());
                Box::pin(async move { (Command::Mark(note), mark.await) })
            }
            Command::Private(on) => {
                let result = view.set_private(&agent, on);
                done(Command::Private(on), result)
            }
            Command::Agent(_) => unreachable!("switched by the loop"),
        }
    }

    fn paint_browser(
        &mut self,
        term: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
        panel: &mut Panel,
    ) -> Result<()> {
        let _atomic = Synchronized::begin();
        if std::mem::take(&mut panel.clear) {
            if panel.caps.protocol == Protocol::Kitty {
                let mut out = std::io::stdout();
                out.write_all(&graphics::kitty_delete())?;
            }
            term.clear()?;
        }
        term.draw(|frame| panel.draw(frame))?;
        Ok(())
    }
}

/// Show the next (`step` 1) or previous (-1) agent's browser instead.
fn switch_agent(view: &dyn BrowserView, panel: &mut Panel, step: isize) -> Result<()> {
    if panel.mode != Mode::Watching {
        anyhow::bail!("hand the browser back (Ctrl-G) before switching");
    }
    let agents = view.agents();
    if agents.len() < 2 {
        anyhow::bail!("only {} has a browser", panel.agent);
    }
    let at = agents.iter().position(|a| *a == panel.agent).unwrap_or(0) as isize;
    let next = agents[(at + step).rem_euclid(agents.len() as isize) as usize].clone();
    // The cell size may have been measured again since the panel opened.
    let cell = panel.cell;
    *panel = Panel::new(next, panel.caps);
    panel.cell = cell;
    Ok(())
}

fn write_picture(bytes: &[u8]) -> Result<()> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)?;
    out.flush()?;
    Ok(())
}
