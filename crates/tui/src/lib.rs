//! Terminal frontend.
//!
//! An inline viewport: finished output is pushed into the terminal's own
//! scrollback and ordinary updates redraw only the bottom few lines. Settled
//! resizes rebuild native history from a retained display ledger. Exiting leaves the
//! transcript where you can scroll to it, which an alternate-screen app throws
//! away.
//!
//! This crate consumes the same `Event` stream the plain renderer does. Nothing
//! in `bruh-core` knows either of them exists.

mod activity;
mod agents;
mod backend;
mod browser_profiles;
mod browser_view;
mod command;
mod connection;
mod delivery;
mod diagnostics;
mod dictation;
mod entry;
mod execution;
mod frame;
mod graphics;
mod help;
mod highlight;
mod syntax;

pub use frame::{Accepted, Frame};
pub mod computers;
mod input;
mod keys;
pub mod link;
pub use link::SecretControl;
mod mcp;
mod metadata;
mod names;
mod output;
pub use output::{LinkRange, OutputRow};
mod outputs;
pub mod overlays;
mod panel;
mod picker;
mod quota;
mod resize;
pub mod result;
mod scripts;
mod secrets;
mod selection;
mod sessions;
mod skills;
mod sys;
mod tasks;
mod title;
mod tokens;
mod transcript;

mod view;
mod viewing;

pub use syntax::{COLORSCHEMES, DEFAULT_COLORSCHEME, Highlight};
pub use view::{
    AgentPalette, MarkdownPalette, Palette, StatePalette, StateStylePalette, StatusPalette,
    SyntaxPalette, TurnPalette, clip_columns,
};

/// The rows this terminal draws, for other terminal frontends to draw the
/// same: the full-screen renderers (`--renderer`) lay these out in a
/// viewport of their own instead of native scrollback.
pub mod kit {
    use bruh_proto::pb;
    use ratatui::text::Line;

    pub use crate::command::Places;
    pub use crate::output::OutputRow;
    pub use crate::view::{
        browser_activity_lines, md_lines_with_palette, phase, pwd, step_usage, tool_exchange_lines,
        turn_footer,
    };

    /// A call's heading as the transcript names it: `Explored …`, `Read …`.
    pub fn tool_heading(name: &str, args: &str, places: &Places) -> Line<'static> {
        crate::view::tool_heading(name, args, places)
    }

    /// A script call's source, from its arguments.
    pub fn script_source(name: &str, args: &str) -> Option<String> {
        crate::execution::source_from_args(name, args)
    }

    /// Source code, highlighted as the file `path` names would be: its
    /// lines' spans, unclipped and without a gutter.
    pub fn highlighted(
        path: &str,
        source: &str,
        syntax: &crate::SyntaxPalette,
    ) -> Vec<Vec<ratatui::text::Span<'static>>> {
        crate::highlight::lines(path, source, syntax).unwrap_or_else(|| {
            source
                .lines()
                .map(|line| vec![ratatui::text::Span::raw(line.to_string())])
                .collect()
        })
    }

    /// A script's calls, every one, repeats folded into runs as the
    /// transcript folds them.
    pub fn call_rows(
        calls: &[bruh_core::tool::ExecutionCall],
        places: &Places,
    ) -> Vec<Line<'static>> {
        crate::view::call_runs(calls, places)
            .into_iter()
            .flat_map(|(start, len)| {
                crate::view::call_run_lines(&calls[start..start + len], places)
            })
            .collect()
    }

    /// What `now` added to `base`: a turn's cost.
    pub fn turn_cost(now: &pb::Cost, base: &pb::Cost) -> pb::Cost {
        crate::tokens::since(now, base)
    }

    /// Whole-prompt input across the session, as the status bar counts it.
    pub fn input_tokens(cost: &pb::Cost) -> u64 {
        crate::tokens::input(cost)
    }

    /// The first frame is on screen: mark it, and write every startup mark
    /// where `BRUH_STARTUP_TRACE` says, once.
    pub fn first_frame() {
        static DONE: std::sync::Once = std::sync::Once::new();
        DONE.call_once(|| {
            bruh_core::startup::mark("first frame");
            let Some(path) = bruh_core::startup::trace_path() else {
                return;
            };
            let text: String = bruh_core::startup::take()
                .into_iter()
                .map(|(name, at)| format!("{:>8.1} ms  {name}\n", at.as_secs_f64() * 1000.0))
                .collect();
            let _ = std::fs::write(path, text);
        });
    }

    /// The running-call spinner's glyph for `frame`.
    pub fn spinner(frame: usize) -> &'static str {
        crate::view::SPINNER[frame % crate::view::SPINNER.len()]
    }
}

use std::collections::VecDeque;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
#[cfg(test)]
use bruh_core::event;
#[cfg(test)]
use bruh_core::event::Event;
use bruh_core::fmt;
use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::event::{Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use link::{ActionKind, Change};
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{TerminalOptions, Viewport};
use unicode_width::UnicodeWidthStr;
use view::Status;

use diagnostics::Severity;
use input::Input;
pub use keys::Keys;

/// Rows the idle live region occupies: the prompt, status bar, and Vim's mostly
/// empty command/message line. Output only takes rows while there is something
/// to show; no empty placeholder separates a finished footer from the prompt.
const BASE_LIVE: usize = 3;

/// Rows the open Markdown block may take in the live region.
///
/// A block is live until it closes, and a paragraph does not close until the
/// next one starts, so this is the window a long paragraph is read through
/// while it is written. Use every row not reserved for the prompt, status and
/// command line: cropping while four rows still sat unused made ordinary lists
/// lose their first items until the whole block landed.
const HEAD_MAX: usize = LIVE_MAX - 3;

/// The most it may ever grow to, before the terminal's own height is applied.
///
/// Everything past this scrolls inside the region rather than making it
/// taller. A prompt is for writing in, not for reading a document in, and rows
/// spent on it are rows taken from the conversation it is about.
const LIVE_MAX: usize = 15;

/// Rows the prompt itself may take before it starts scrolling under the caret.
const PROMPT_MAX: usize = 10;

/// Running tools listed in full before the rest become a count.
const RUNNING_TOOL_MAX: usize = 4;

/// The same for a running script that is calling things: its calls are the
/// progress worth watching.
const RUNNING_SCRIPT_MAX: usize = 14;
/// Rows the live region gives running agents before summarising the rest.
const AGENT_STRIP_MAX: usize = 3;

/// Queued messages listed in full before the rest become a count.
const QUEUE_MAX: usize = 3;

/// Bound ratatui's temporary `width × height` buffer when a large resumed
/// transcript is inserted. The terminal still receives every row in order.
const SCROLLBACK_CHUNK: usize = 1_024;

/// Coalesce model/tool updates for up to this long while the frame is dirty.
///
/// All text is retained; only redundant visual updates are skipped. This is
/// not an idle repaint loop. Keystrokes and end-of-turn flushes bypass it.
const FRAME: Duration = Duration::from_millis(33);

/// oh-my-pi advances its shared tool spinner every 80ms: faster repaints emit
/// duplicate frames, while slower ones stop reading as motion.
const SPINNER_FRAME: Duration = Duration::from_millis(80);

type Term = Terminal<backend::Known>;

/// Where rendered lines go.
///
/// Exists so the event pipeline can be driven without a terminal. Two render
/// bugs shipped while `Ui` could only talk to ratatui, invisible to the tests
/// because there was nothing to assert against.
pub trait Screen {
    /// Keep resize recovery and its replacement frame in one visible update.
    /// Recording screens use the inert default guard.
    fn begin_update(&self) -> Synchronized {
        Synchronized::default()
    }

    /// Submit history and its replacement live region together. The caller
    /// retains unaccepted history and prepares a fresh plan after a resize.
    fn present(&mut self, frame: Frame) -> Result<Accepted>;

    /// Replace native history and the live frame from source. Rejection leaves
    /// the frontend's pending source intact for another complete attempt.
    fn rebuild(
        &mut self,
        width: usize,
        max_height: usize,
        history: Vec<OutputRow>,
        live: Vec<OutputRow>,
        cursor: (u16, u16),
    ) -> Result<bool>;

    /// Update the terminal window/tab title independently of transcript rows.
    fn set_title(&mut self, _name: Option<&str>) -> Result<()> {
        Ok(())
    }

    fn width(&self) -> usize;

    /// Rows the live region currently has.
    fn height(&mut self) -> usize;

    /// Rows it is allowed to grow to, given the terminal it is in.
    fn max_height(&self) -> usize;

    /// Resize it after the terminal itself changed shape, locating the old
    /// live region independently of the replacement frame's layout.
    fn rebase(&mut self, rows: usize) -> Result<()>;

    /// The last placement no longer describes the terminal. Do not paint or
    /// insert transcript until the input reader can be paused for a rebase.
    fn needs_rebase(&self) -> bool {
        false
    }

    /// A panel can require placement without invalidating native history.
    fn needs_replay(&self) -> bool {
        true
    }

    /// Native rows may no longer be laid out for this terminal: its width
    /// changed, or it bounced back to the placed size through an unknown one
    /// that may have destroyed cells. A height change alone leaves them valid.
    fn rewrap_needed(&self) -> bool {
        true
    }

    /// Keep processing events, but defer inline writes while geometry moves.
    fn rebase_ready(&mut self) -> bool {
        true
    }

    fn take_warning(&mut self) -> Option<&'static str> {
        None
    }

    /// Prepare the primary savepoint before an alternate-screen panel borrows
    /// the terminal. Recording/non-terminal screens need no preparation.
    fn suspend(&mut self) -> Result<()> {
        Ok(())
    }
}

/// The real one.
struct TermScreen {
    term: Term,
    title: title::Title<std::io::Stdout>,
    /// Last written cursor offset from the live origin. Kitty's ordinary
    /// output uses this anchor too; a reservation or insertion leaves it zero.
    caret: (u16, u16),
    /// Last complete live frame. Scrollback insertion temporarily blanks the
    /// viewport so a terminal cannot strand this frame at its old position.
    live_rows: Vec<OutputRow>,
    live_cursor: Option<(u16, u16)>,
    unplaced: bool,
    query_cursor: bool,
    /// Do not restore a shell's unrelated savepoint if startup resized before
    /// the first live origin could be established.
    origin_saved: bool,
    /// Kitty copies marked prompt rows relative to the active cursor after
    /// reflow without moving DECSC to that copied origin. Foot instead reflows
    /// individual rows, for which DECSC is the only independent anchor.
    kitty_prompt: bool,
    /// Foot reports an origin above the viewport at the last row. Other
    /// terminals can legitimately clamp an origin below the viewport there.
    foot: bool,
    /// The last committed output includes a live frame, not just a cleared
    /// reservation. Cached rows alone cannot tell us what is on the terminal.
    live_present: bool,
    suspended: bool,
    resizes: resize::Resizes,
    quiet: resize::Quiet,
    placed_generation: u64,
    warning: Option<&'static str>,
}

/// Paint the whole frame or none of it.
///
/// DEC private mode 2026: the terminal buffers everything between begin and end
/// and shows it in one go, so a repaint is never seen half-done. Emitted
/// unconditionally — a terminal that does not know the mode ignores it and gets
/// today's behaviour, which is the worst case rather than a broken one.
///
/// A guard because the danger is an *unbalanced* begin: leave one open and the
/// terminal stops painting entirely, so the end has to survive an early return
/// or a panic between the two.
#[derive(Default)]
pub struct Synchronized {
    active: bool,
    // A guard must stay on its rendering thread, never across an async yield.
    _not_send: std::marker::PhantomData<std::rc::Rc<()>>,
}

thread_local! {
    static UPDATE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl Synchronized {
    fn begin() -> Self {
        UPDATE_DEPTH.with(|depth| {
            if depth.get() == 0 {
                let _ = crossterm::execute!(std::io::stdout(), BeginSynchronizedUpdate);
            }
            depth.set(depth.get() + 1);
        });
        Synchronized {
            active: true,
            _not_send: std::marker::PhantomData,
        }
    }
}

impl Drop for Synchronized {
    fn drop(&mut self) {
        if self.active {
            UPDATE_DEPTH.with(|depth| {
                depth.set(depth.get() - 1);
                if depth.get() == 0 {
                    let _ = crossterm::execute!(std::io::stdout(), EndSynchronizedUpdate);
                }
            });
        }
    }
}
impl TermScreen {
    /// Build a terminal whose inline viewport starts at `top`.
    ///
    /// `top` is where the caller has just put the cursor, and is handed to the
    /// backend rather than read back off the wire — see `backend::Known` for
    /// what asking costs.
    fn build(height: u16, top: u16, (width, rows): (u16, u16)) -> Result<Term> {
        // Ratatui clamps the viewport but appends the *requested* height's
        // newlines. Asking for four rows on a one-row screen scrolls three
        // copies of the clipped live frame into the conversation.
        let height = height.min(rows.max(1));
        Terminal::with_options(
            backend::Known::at(
                ratatui::layout::Position::new(0, top),
                ratatui::layout::Size::new(width, rows),
            ),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )
        .map_err(|e| anyhow::anyhow!("could not take a region of the terminal ({e})"))
    }

    /// The one honest question: where did the shell leave the cursor?
    ///
    /// Asked before any key reader exists. Later queries locate our saved
    /// origin after resize while the reader is paused; ordinary paints never
    /// ask. If there is room below the shell cursor, start at the
    /// bottom immediately instead of letting each line of conversation walk the
    /// status bar down there.
    fn new(height: u16) -> Result<Self> {
        let resizes = resize::Resizes::new()?;
        let placed_generation = resizes.generation();
        let at = crossterm::cursor::position().map_err(|e| {
            anyhow::anyhow!(
                "this terminal did not report its cursor position ({e}); run with --plain"
            )
        })?;
        let size = crossterm::terminal::size()?;
        let top = at.1.max(size.1.saturating_sub(height));
        crossterm::execute!(std::io::stdout(), crossterm::cursor::MoveTo(0, top))?;
        let mut screen = TermScreen {
            term: Self::build(height, top, size)?,
            title: title::Title::new(std::io::stdout()),
            caret: (0, 0),
            live_rows: Vec::new(),
            live_cursor: None,
            unplaced: false,
            query_cursor: true,
            origin_saved: false,
            kitty_prompt: std::env::var("TERM").is_ok_and(|term| term == "xterm-kitty"),
            foot: std::env::var("TERM").is_ok_and(|term| term.starts_with("foot")),
            live_present: false,
            suspended: false,
            resizes,
            quiet: resize::Quiet::default(),
            placed_generation,
            warning: None,
        };
        screen.restore_caret()?;
        Ok(screen)
    }

    fn paint_live(&mut self) -> Result<bool> {
        if self.needs_rebase() {
            return Ok(false);
        }
        self.paint_anchored()
    }

    /// Locate the origin without an absolute row. Kitty copies marked prompt
    /// rows relative to the active cursor, but leaves DECSC behind. Foot instead
    /// reflows the savepoint independently of the cursor. These movements stay
    /// valid even when the terminal resizes before consuming queued output.
    fn queue_origin(&mut self) -> Result<()> {
        let writer = self.term.backend_mut().writer();
        if !self.origin_saved {
            // A resize can interrupt startup before our first DECSC. The
            // active cursor is still in the initial blank reservation; the
            // terminal's saved position may belong to the shell.
            crossterm::queue!(writer, crossterm::cursor::MoveToColumn(0))?;
        } else if self.kitty_prompt {
            if self.caret.1 > 0 {
                crossterm::queue!(writer, crossterm::cursor::MoveUp(self.caret.1))?;
            }
            crossterm::queue!(writer, crossterm::cursor::MoveToColumn(0))?;
        } else {
            crossterm::queue!(writer, crossterm::cursor::RestorePosition)?;
        }
        Ok(())
    }

    /// Replace the live region relative to its terminal-specific origin. No
    /// old absolute row can become the new origin, and no live row can scroll.
    fn paint_anchored(&mut self) -> Result<bool> {
        use crossterm::{
            cursor::*,
            style::Print,
            terminal::{Clear, ClearType},
        };
        use std::io::Write;
        let area = self.term.get_frame().area();
        let rows = self
            .live_rows
            .iter()
            .take(area.height as usize)
            .cloned()
            .map(|line| backend::row(line, area.width))
            .collect::<std::io::Result<Vec<_>>>()?;
        let (x, y) = self.live_cursor.unwrap_or(self.caret);
        let caret = (
            x.min(area.width.saturating_sub(1)),
            y.min(area.height.saturating_sub(1)),
        );
        self.term.backend_mut().begin_batch();
        self.queue_origin()?;
        let writer = self.term.backend_mut().writer();
        crossterm::queue!(
            writer,
            SavePosition,
            Print("\x1b[?7l"),
            Hide,
            Clear(ClearType::FromCursorDown),
            crossterm::style::ResetColor,
            crossterm::style::SetAttribute(crossterm::style::Attribute::Reset)
        )?;
        for (i, row) in rows.iter().enumerate() {
            if i > 0 {
                crossterm::queue!(writer, MoveDown(1), MoveToColumn(0))?;
            }
            writer.write_all(row)?;
        }
        // A hidden caret still needs a known offset for the next origin lookup.
        crossterm::queue!(writer, RestorePosition)?;
        if caret.1 > 0 {
            crossterm::queue!(writer, MoveDown(caret.1))?;
        }
        crossterm::queue!(writer, MoveToColumn(caret.0))?;
        if self.live_cursor.is_some() {
            crossterm::queue!(writer, Show)?;
        }
        let valid = !self.needs_rebase();
        let accepted = self.term.backend_mut().commit_batch(valid)?;
        if accepted {
            self.live_present = true;
            self.caret = caret;
        } else {
            self.unplaced = true;
        }
        Ok(accepted)
    }

    /// Print finished rows where the live region was, then reserve and save a
    /// new live origin. CRLF and temporary autowrap preserve text even if the
    /// terminal reads this batch after changing size. Ordinary insertion has no
    /// scrolling-region boundary or absolute row. Only clipped-origin recovery
    /// starts at the top of the visible grid, as there is no saved origin left.
    fn append_anchored(
        &mut self,
        lines: Vec<OutputRow>,
        height: u16,
        clipped: bool,
    ) -> Result<bool> {
        use crossterm::{
            cursor::*,
            style::Print,
            terminal::{Clear, ClearType},
        };
        use std::io::Write;
        let area = self.term.get_frame().area();
        let size = self.term.size()?;
        let height = height.min(size.height.max(1));
        let top =
            (area.y as usize + lines.len()).min(size.height.saturating_sub(height) as usize) as u16;
        let rows = backend::rows(lines, area.width)?;
        self.term.backend_mut().begin_batch();
        if clipped {
            // Foot's saved origin fell above the visible grid. Keep this move
            // in the validated batch too: a rejected reservation must not
            // overwrite the old anchor before its live frame is cleared.
            crossterm::queue!(self.term.backend_mut().writer(), MoveTo(0, 0))?;
        } else {
            self.queue_origin()?;
        }
        let writer = self.term.backend_mut().writer();
        crossterm::queue!(
            writer,
            Clear(ClearType::FromCursorDown),
            crossterm::style::ResetColor,
            crossterm::style::SetAttribute(crossterm::style::Attribute::Reset),
            Print("\x1b[?7h")
        )?;
        for row in rows {
            writer.write_all(&row)?;
            writer.write_all(b"\r\n")?;
        }
        crossterm::queue!(writer, Print("\x1b[?7l"))?;
        if height > 1 {
            writer.write_all("\n".repeat(height as usize - 1).as_bytes())?;
            crossterm::queue!(writer, MoveUp(height - 1))?;
        }
        crossterm::queue!(
            writer,
            MoveToColumn(0),
            Print("\x1b]133;A;k=s\x1b\\"),
            SavePosition
        )?;
        let valid = !self.needs_rebase();
        if !self.term.backend_mut().commit_batch(valid)? {
            self.unplaced = true;
            return Ok(false);
        }
        self.live_present = false;
        self.caret = (0, 0);
        self.term = Terminal::with_options(
            backend::Known::at(ratatui::layout::Position::new(0, top), size),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, top, size.width, height)),
            },
        )?;
        self.origin_saved = true;
        Ok(true)
    }

    fn restore_caret(&mut self) -> Result<()> {
        // Insertion and draw flush internally. A resize during those writes
        // must not overwrite the terminal's reflowed anchor with stale CUPs.
        if self.needs_rebase() {
            return Ok(());
        }
        let area = self.term.get_frame().area();
        self.caret = (
            self.caret.0.min(area.width.saturating_sub(1)),
            self.caret.1.min(area.height.saturating_sub(1)),
        );
        // Save the origin independently of the editor caret: Foot reflows
        // their rows separately, so the painted offset cannot locate it later.
        // OSC 133 marks the whole replaceable tail, not just the input line.
        // Kitty otherwise reflows these rows despite DECAWM being off, then
        // clamps its cursor independently of the text we are trying to locate.
        // Marking and saving the origin and returning to the editor caret are
        // flushed together, without exposing an intermediate cursor position.
        crossterm::queue!(
            self.term.backend_mut().writer(),
            crossterm::cursor::MoveTo(area.x, area.y),
            crossterm::style::Print("\x1b]133;A;k=s\x1b\\"),
            crossterm::cursor::SavePosition,
        )?;
        self.term
            .backend_mut()
            .set_cursor_position((area.x + self.caret.0, area.y + self.caret.1))?;
        self.term.backend_mut().flush()?;
        self.origin_saved = true;
        Ok(())
    }

    /// Give the live region a different number of rows.
    ///
    /// Rebuild at the same known origin; no cursor query is needed. Growing
    /// scrolls to make room. Shrinking is allowed only when the caller inserts
    /// the rows that replace it immediately — see `Ui::draw`.
    fn set_height(&mut self, rows: usize) -> Result<()> {
        if self.needs_rebase() {
            return Ok(());
        }
        let want = rows.clamp(1, u16::MAX as usize) as u16;
        let area = self.term.get_frame().area();
        if want == area.height {
            return Ok(());
        }
        self.append_anchored(Vec::new(), want, false)?;
        Ok(())
    }

    /// Give the region back.
    ///
    /// The rows it occupied are wiped and the cursor is parked at the top of
    /// them, so whatever comes next — a resume line, the shell prompt — starts
    /// directly under the conversation. Without it the last frame stays on
    /// screen and the user is left with a dead prompt and a status bar for a
    /// program that has exited.
    ///
    /// This used to be impossible: `Terminal::clear` asks the terminal where
    /// the cursor is, and the answer arrived as input that the key reader ate.
    /// Nothing asks any more — see `backend::Known`.
    fn leave(&mut self) -> Result<()> {
        if !self.origin_saved {
            return Ok(());
        }
        self.queue_origin()?;
        crossterm::execute!(
            self.term.backend_mut().writer(),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown),
            crossterm::style::Print("\x1b]133;C\x1b\\"),
            crossterm::cursor::Show,
        )?;
        Ok(())
    }
}

impl Screen for TermScreen {
    fn rebuild(
        &mut self,
        width: usize,
        max_height: usize,
        history: Vec<OutputRow>,
        live: Vec<OutputRow>,
        cursor: (u16, u16),
    ) -> Result<bool> {
        use std::io::Write;
        let generation = self.resizes.generation();
        let (cols, rows) = crossterm::terminal::size()?;
        if cols == 0 || rows == 0 || cols as usize != width || self.max_height() != max_height {
            self.unplaced = true;
            return Ok(false);
        }
        let size = ratatui::layout::Size::new(cols, rows);
        let height = live.len().max(1).min(rows as usize) as u16;
        let top = rows - height;
        let cursor = (cursor.0.min(cols - 1), cursor.1.min(height - 1));
        let bytes = backend::replay(history, &live, cursor, size)?;
        // Ordinary frames use relative full-row writes, not ratatui's cell
        // diffs or insert_before. Only the known viewport needs replacement.
        let term = Terminal::with_options(
            backend::Known::at(ratatui::layout::Position::new(0, top), size),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, top, cols, height)),
            },
        )?;
        if self.resizes.generation() != generation || crossterm::terminal::size()? != (cols, rows) {
            self.unplaced = true;
            return Ok(false);
        }
        let _atomic = Synchronized::begin();
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&bytes)?;
        stdout.flush()?;
        self.term = term;
        self.live_rows = live;
        self.live_cursor = Some(cursor);
        self.caret = cursor;
        self.origin_saved = true;
        self.live_present = true;
        self.unplaced = false;
        self.suspended = false;
        self.placed_generation = generation;
        Ok(true)
    }

    fn set_title(&mut self, name: Option<&str>) -> Result<()> {
        self.title.set(name)?;
        Ok(())
    }

    fn begin_update(&self) -> Synchronized {
        Synchronized::begin()
    }

    fn present(&mut self, frame: Frame) -> Result<Accepted> {
        if self.needs_rebase() {
            return Ok(Accepted::default());
        }
        if frame.width != self.term.get_frame().area().width as usize {
            self.unplaced = true;
            return Ok(Accepted::default());
        }
        let _atomic = Synchronized::begin();
        // Cache the replacement first. No part of this transaction may repaint
        // the old tail containing rows that are now entering history.
        self.live_rows = frame.live;
        self.live_cursor = frame.cursor;
        self.set_height(self.live_rows.len())?;
        if self.needs_rebase() {
            return Ok(Accepted::default());
        }
        if !frame.history.is_empty() {
            let height = self.term.get_frame().area().height;
            if !self.append_anchored(frame.history, height, false)? {
                return Ok(Accepted::default());
            }
        }
        // A resize here cannot un-write accepted history. Report each outcome
        // independently so the retry replaces only what did not reach the wire.
        Ok(Accepted {
            history: true,
            live: self.paint_live()?,
        })
    }

    fn suspend(&mut self) -> Result<()> {
        // 1049 saves the entry cursor. Entering at the editor caret overwrites
        // DECSC's live origin, so closing a resized panel would locate the old
        // frame below its actual start and strand its upper rows as history.
        if self.origin_saved {
            self.queue_origin()?;
            crossterm::execute!(
                self.term.backend_mut().writer(),
                crossterm::terminal::Clear(crossterm::terminal::ClearType::FromCursorDown),
            )?;
            self.caret = (0, 0);
        }
        self.live_present = false;
        self.suspended = true;
        Ok(())
    }

    fn width(&self) -> usize {
        crossterm::terminal::size()
            .map(|(w, _)| w as usize)
            .unwrap_or(80)
    }

    fn needs_rebase(&self) -> bool {
        self.suspended || self.needs_replay()
    }

    fn needs_replay(&self) -> bool {
        self.unplaced
            || self.resizes.generation() != self.placed_generation
            || crossterm::terminal::size().is_ok_and(|(w, h)| {
                self.term
                    .size()
                    .is_ok_and(|size| size.width != w || size.height != h)
            })
    }

    fn rewrap_needed(&self) -> bool {
        self.unplaced
            || crossterm::terminal::size().is_ok_and(|(w, h)| {
                self.term.size().is_ok_and(|size| {
                    size.width != w
                        || (size.height == h && self.resizes.generation() != self.placed_generation)
                })
            })
    }

    fn rebase_ready(&mut self) -> bool {
        if !self.needs_replay() {
            return true;
        }
        crossterm::terminal::size().is_ok_and(|size| {
            self.quiet
                .ready(size, self.resizes.generation(), Instant::now())
        })
    }

    fn take_warning(&mut self) -> Option<&'static str> {
        self.warning.take()
    }

    fn height(&mut self) -> usize {
        self.term.get_frame().area().height as usize
    }

    fn max_height(&self) -> usize {
        // An ioctl, not a query on the wire: this is asked on every keystroke
        // and a round trip to the terminal per character would be absurd.
        let rows = crossterm::terminal::size().map(|(_, h)| h).unwrap_or(24) as usize;
        // Two rows of conversation left visible at the very least. A prompt
        // that can grow until it owns the screen is one that hides the answer
        // it was written in reply to.
        LIVE_MAX.min(rows.saturating_sub(2)).max(BASE_LIVE)
    }

    /// Find the region again after the terminal has reflowed it.
    ///
    /// A horizontal resize can move and rewrap the old live rows. Foot's editor
    /// caret can move independently of the origin, so query its saved position.
    /// Kitty copies the marked region relative to the cursor instead; its last
    /// written offset remains the anchor even for a cleared reservation.
    ///
    /// The owned key reader has acknowledged its pause before this is called.
    /// No global input lock or shutdown wake can race this query.
    fn rebase(&mut self, rows: usize) -> Result<()> {
        self.unplaced = true;
        let mut generation = self.resizes.generation();
        let mut size = crossterm::terminal::size()?;
        let mut cursor = None;
        let prompt_offset = if self.kitty_prompt && self.origin_saved {
            Some(self.caret.1)
        } else {
            None
        };
        if self.query_cursor {
            // A report describes the grid at query time, not the grid at reply
            // time. Never act on a reply that crossed a geometry change.
            for _ in 0..3 {
                if self.origin_saved && prompt_offset.is_none() {
                    crossterm::execute!(std::io::stdout(), crossterm::cursor::RestorePosition)?;
                }
                // Before the first saved origin, the caret is still in the
                // blank region reserved at startup. Clearing only from there
                // is conservative; restoring an unrelated shell savepoint is not.
                match crossterm::cursor::position() {
                    Ok((_, row)) => cursor = Some(row.saturating_sub(prompt_offset.unwrap_or(0))),
                    Err(_) => {
                        self.query_cursor = false;
                        self.warning = Some(
                            "cursor query timed out; resize recovery is conservative until restart",
                        );
                        generation = self.resizes.generation();
                        size = crossterm::terminal::size()?;
                        break;
                    }
                }
                let now = crossterm::terminal::size()?;
                let changed = self.resizes.generation();
                if now != size {
                    // The caller laid out `rows` at the previous width/height.
                    // Retry through the UI as well, not just the query, or a
                    // transient narrow layout becomes permanently held rows.
                    return Ok(());
                }
                if changed == generation {
                    break;
                }
                generation = changed;
                cursor = None;
            }
            if cursor.is_none() && self.query_cursor {
                return Ok(()); // still moving; leave output queued for a retry
            }
        }
        let screen = size.1;
        let want = (rows.clamp(1, u16::MAX as usize) as u16).min(screen.max(1));
        // Relative transports still have their on-wire anchor without a query
        // reply. This default is only cached layout, never a cursor address.
        let cursor_row = cursor.unwrap_or(0);
        // Foot wraps a negative saved row through its scrollback ring before
        // clamping it, so an origin above the viewport is reported at the LAST
        // row. A present multi-row live frame cannot start there. Clear its
        // visible remainder from row zero before reserving any new rows, or
        // build() will scroll the old status/prompt into permanent history.
        // A blank reservation (including a suspended panel's primary screen)
        // can legitimately start at the bottom and must not clear transcript.
        let old_top = if self.foot
            && self.live_present
            && self.term.get_frame().area().height > 1
            && cursor_row == screen.saturating_sub(1)
        {
            0
        } else {
            cursor_row
        };

        // A cursor reply is only a snapshot. Even recovery bytes can wait
        // in the PTY until AFTER another reflow. Locate and clear the live
        // origin again on the wire; never resave it from this old CUP.
        self.term = Terminal::with_options(
            backend::Known::at(
                ratatui::layout::Position::new(0, old_top),
                ratatui::layout::Size::new(size.0, size.1),
            ),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, old_top, size.0, want)),
            },
        )?;
        self.placed_generation = generation;
        self.unplaced = false;
        self.suspended = false;
        self.append_anchored(Vec::new(), want, old_top != cursor_row)?;
        Ok(())
    }
}

/// Restores the terminal however we leave — error, panic, or Ctrl-D.
///
/// Without this a crash in raw mode leaves the user with no echo and no line
/// discipline, which looks like a hung shell.
struct RawGuard;

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// The alternate screen, restored on drop.
///
/// A guard rather than a call at the end: an error return in the picker loop
/// would otherwise leave the user staring at a blank buffer with no prompt.
struct AltScreen;

impl AltScreen {
    fn enter(screen: &mut dyn Screen) -> Result<Self> {
        let _atomic = screen.begin_update();
        screen.suspend()?;
        crossterm::execute!(std::io::stdout(), EnterAlternateScreen)?;
        Ok(AltScreen)
    }
}

impl Drop for AltScreen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), LeaveAlternateScreen);
    }
}

fn paint_panel(
    term: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    render: impl FnOnce(&mut ratatui::Frame),
) -> Result<()> {
    let _atomic = Synchronized::begin();
    term.draw(render)?;
    Ok(())
}

/// Panel presentation is separate from catalog/auth routing so recording panels
/// can exercise the same loops without a controlling terminal.
trait ProviderPanel {
    fn draw(&mut self, render: impl FnOnce(&mut ratatui::Frame)) -> Result<()>;

    fn copy_url(&mut self, _url: &str) -> Result<()> {
        Ok(())
    }
}

struct TerminalProviderPanel {
    term: Terminal<CrosstermBackend<std::io::Stdout>>,
    _alt: AltScreen,
}

impl TerminalProviderPanel {
    fn open(screen: &mut dyn Screen) -> Result<Self> {
        let alt = AltScreen::enter(screen)?;
        let term = Terminal::with_options(
            CrosstermBackend::new(std::io::stdout()),
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        )?;
        Ok(Self { term, _alt: alt })
    }
}

impl ProviderPanel for TerminalProviderPanel {
    fn draw(&mut self, render: impl FnOnce(&mut ratatui::Frame)) -> Result<()> {
        paint_panel(&mut self.term, render)
    }

    fn copy_url(&mut self, url: &str) -> Result<()> {
        use crossterm::clipboard::CopyToClipboard;
        crossterm::execute!(
            std::io::stdout().lock(),
            CopyToClipboard::to_clipboard_from(url)
        )?;
        Ok(())
    }
}

pub type SaveSelection = dyn Fn(&ProviderId, &str, Option<&str>) -> Result<()> + Send + Sync;

pub use browser_profiles::{BrowserProfile, apply as apply_browser_profile};
pub use browser_view::{BrowserGraphics, BrowserView, BrowserWake};

/// Ctrl-M's actions on the conversation's MCP servers.
pub trait McpControl: Send + Sync {
    /// Run `action` on server `id` as it was at `generation`, where it runs.
    fn action(
        &self,
        id: String,
        generation: u64,
        action: bruh_proto::pb::McpAction,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>>;
    /// Open server `id`'s authorization link `url` again, on this machine,
    /// where the human is: refused once it is not the one shown for
    /// `generation`.
    fn open_authorization(
        &self,
        id: String,
        generation: u64,
        url: String,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>>;
}

/// Clone the conversation's MCP servers as last reported. Called repeatedly
/// while Ctrl-M is open; providers must not do I/O or reconciliation here.
pub type McpRuntime = dyn Fn() -> std::sync::Arc<[bruh_proto::pb::McpServer]> + Send + Sync;

/// The `tui` scrollback settings, as the frontend applies them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scrollback {
    /// Rebuild native scrollback after a settled width change.
    pub rebuild: bool,
    /// Newest display entries one rebuild or resume writes; 0 writes them all.
    pub items: usize,
}

impl Default for Scrollback {
    fn default() -> Self {
        Self {
            rebuild: true,
            items: 30,
        }
    }
}

pub struct Options {
    /// The host's providers: Ctrl-P's picker, the status bar's model metadata
    /// and sign-in. `None` offers none.
    pub providers: Option<Arc<dyn link::Providers>>,
    /// The host's saved conversations, for Ctrl-S, `:sessions` and `:name`.
    /// `None` when it keeps none.
    pub sessions: Option<Arc<dyn link::Sessions>>,
    /// Frontend-owned persistence for an interactive provider/model/effort pick.
    pub save_selection: Option<std::sync::Arc<SaveSelection>>,
    pub show_reasoning: bool,
    /// How settled resizes and resumes treat native scrollback.
    pub scrollback: tokio::sync::watch::Receiver<Scrollback>,
    /// Live semantic colours for the status bar.
    pub palette: tokio::sync::watch::Receiver<Palette>,
    /// Frontend warnings retained in the diagnostics panel.
    pub notices: Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
    /// Current configured MCP generations and their actual runtime state.
    pub mcp_runtime: Option<std::sync::Arc<McpRuntime>>,
    pub mcp_control: Option<Arc<dyn McpControl>>,
    /// Frontend-owned, for `:browser-profile`. `None` in a build with no
    /// browser, where the command says so rather than doing nothing.
    pub browser_profile: Option<std::sync::Arc<dyn BrowserProfile>>,
    /// The conversation's browsers, to watch and drive (Ctrl-N, `:browser`).
    pub browser: Option<Arc<dyn BrowserView>>,
    /// The session's other agents, when this build runs any.
    pub agents: Option<link::Agents>,
    /// Secret manager control for approval/unlock prompts and `:secrets`.
    pub secrets: Option<std::sync::Arc<dyn SecretControl>>,
    /// Dictation into the prompt with Ctrl-Space: this process's engine, or
    /// the daemon an attached terminal records for.
    pub speech: Option<Arc<dyn bruh_speech::Dictate>>,
    /// Whether a bruh daemon is running for this user and would adopt a
    /// suspended turn. Quitting mid-turn offers to leave it running in the
    /// background only when this answers yes (RFC 0035).
    pub daemon: Option<Arc<DaemonProbe>>,
    /// The host asking the terminal to end now, for a signal. See [`exit_channel`].
    pub exit: Option<tokio::sync::watch::Receiver<Option<ExitRequest>>>,
    /// Where a script's calls past its itemized ones are paged from (Ctrl-O).
    /// `None` pages none: the detail shows only the itemized calls.
    pub execution_calls: Option<Arc<dyn link::ExecutionCalls>>,
}

/// Whether a bruh daemon answers; checked when the human quits mid-turn.
pub type DaemonProbe = dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync;

/// How the host wants the terminal to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRequest {
    /// The human did not ask to stop (terminal closed, `SIGTERM`): running
    /// turns are suspended, left running in their journals for the next
    /// executor to continue.
    Suspend,
    /// The human asked to end it (`SIGINT`): running turns are stopped.
    Stop,
}

/// A way for the host to end a running terminal from outside, as a signal does.
pub fn exit_channel() -> (
    tokio::sync::watch::Sender<Option<ExitRequest>>,
    tokio::sync::watch::Receiver<Option<ExitRequest>>,
) {
    tokio::sync::watch::channel(None)
}

/// What quitting a running turn asks, when a daemon could take it over.
const QUIT_PROMPT: &str =
    "A turn is still running: (b)ackground (the daemon continues it) / (s)top / (c)ancel";

/// The next exit the host asked for, or never.
async fn next_exit(
    watch: &mut Option<tokio::sync::watch::Receiver<Option<ExitRequest>>>,
) -> Option<ExitRequest> {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    loop {
        if let Some(request) = *watch.borrow_and_update() {
            return Some(request);
        }
        if watch.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

impl Options {
    async fn next_notice(&mut self) -> Option<String> {
        match &mut self.notices {
            Some(notices) => notices.recv().await,
            None => std::future::pending().await,
        }
    }
}

/// Ask the terminal for the extra key reporting Shift-Enter needs, if it has it.
///
/// Without the keyboard-enhancement protocol, Shift-Enter and Enter are the
/// same byte on the wire — there is no amount of parsing that tells them apart,
/// because nothing different was sent. With it, modifiers come through and the
/// obvious binding works. Restored on drop, or the shell inherits a keyboard
/// reporting mode it never asked for.
///
/// Probed rather than pushed blind: a terminal that does not support it answers
/// nothing, and the query has to be made before any reader exists to eat the
/// reply. `Alt-Enter` and `Ctrl-J` work either way, so this only decides whether
/// the nicest binding is available, not whether newlines are.
struct Enhanced(bool);

impl Enhanced {
    fn enable() -> Self {
        let ok = matches!(
            crossterm::terminal::supports_keyboard_enhancement(),
            Ok(true)
        );
        if ok {
            let _ = crossterm::execute!(
                std::io::stdout(),
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
            );
        }
        Enhanced(ok)
    }
}

impl Drop for Enhanced {
    fn drop(&mut self) {
        if self.0 {
            let _ = crossterm::execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
        }
    }
}

/// Bracketed paste, restored on drop.
///
/// Without it a pasted paragraph arrives as keystrokes and submits at its first
/// newline, losing the rest. With it, the terminal wraps the payload so it can
/// be told apart from typing and inserted whole.
struct Bracketed;

impl Bracketed {
    fn enable() -> Result<Self> {
        crossterm::execute!(std::io::stdout(), EnableBracketedPaste)?;
        Ok(Bracketed)
    }
}

impl Drop for Bracketed {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    }
}

/// Keep frontend-owned rows physical while the inline UI is active.
///
/// Ratatui positions and wraps every row itself. If terminal autowrap remains
/// enabled, a full-width paint may mark adjacent rows as one soft-wrapped line;
/// Foot then reflows transcript and live-frame cells together on resize before
/// we can reconcile the frame. Disabling DECAWM prevents that destructive
/// second wrapping pass. Anchored transcript insertion temporarily enables
/// wrapping only while appending finished rows, then disables it before saving
/// the next live origin. The normal shell mode is restored on drop.
struct NoAutoWrap;

impl NoAutoWrap {
    fn enable() -> Result<Self> {
        crossterm::execute!(std::io::stdout(), crossterm::style::Print("\x1b[?7l"))?;
        Ok(NoAutoWrap)
    }
}

impl Drop for NoAutoWrap {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::style::Print("\x1b[?7h"));
    }
}

/// The next change to the agents table, or never without agents.
async fn agent_news(watch: &mut Option<tokio::sync::watch::Receiver<u64>>) -> Option<()> {
    match watch {
        Some(watch) => watch.changed().await.ok(),
        None => std::future::pending().await,
    }
}

/// The next change to secret vaults, pending requests, or leases.
async fn secret_news(watch: &mut Option<tokio::sync::watch::Receiver<u64>>) -> Option<()> {
    match watch {
        Some(watch) => watch.changed().await.ok(),
        None => std::future::pending().await,
    }
}

/// Start building, in the background, the grammars nearly every transcript
/// draws, so the first frame of a restored one does not wait for them:
/// call it as early as a terminal is certain.
pub fn prewarm_highlighting() {
    highlight::prewarm_tools();
}

/// Display a path with the user's home abbreviated, like context-file paths.
pub fn display_path(path: &Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    view::pwd(path, home.as_deref().map(Path::new))
}

/// Final active session summary returned when an interactive terminal exits,
/// so the printed resume hint names whichever session was active last.
#[derive(Debug, Clone)]
pub struct FinalSession {
    pub path: Option<std::path::PathBuf>,
    pub provider: ProviderId,
    pub model: String,
    pub effort: Option<String>,
    pub steps: u32,
    /// A running turn was left for a daemon (or `--resume`) to continue.
    pub suspended: bool,
    /// The terminal suspended its roots instead of stopping them, whether or
    /// not a turn was running: a host it owns (RFC 0037) suspends what it
    /// still runs, agents included, rather than stopping it.
    pub suspend_requested: bool,
}

/// The terminal on a conversation whose loop runs somewhere else: a daemon
/// this process attached to (RFC 0028). Dropping `root` when the human quits
/// detaches; the conversation's owner decides what happens to it then.
pub async fn run_attached(start: link::Start, root: link::Root, opts: Options) -> Result<()> {
    terminal(start, root, opts, RootLocation::Attached)
        .await
        .map(|_| ())
}

/// The terminal on a conversation its own process hosts behind
/// `BruhService` (RFC 0037): reached as an attached terminal reaches a
/// daemon's, but owned by the terminal. Ending decides whether a running
/// turn stops or is suspended, and the returned [`FinalSession`] says which,
/// so the host's owner can close it the same way.
pub async fn run_embedded(
    start: link::Start,
    root: link::Root,
    opts: Options,
) -> Result<FinalSession> {
    terminal(start, root, opts, RootLocation::Embedded).await
}

/// Where the root's loop runs, which decides who owns it.
#[derive(Clone, Copy)]
enum RootLocation {
    /// In this process's embedded host, reached through `BruhService`
    /// (RFC 0037). Owned by the terminal: its end stops or suspends turns.
    Embedded,
    /// In a daemon: the terminal only watches and drives it.
    Attached,
}

impl RootLocation {
    /// Whether the root belongs to this terminal: its end stops or suspends
    /// the root's turn, where an attached terminal only detaches.
    fn owned(self) -> bool {
        !matches!(self, RootLocation::Attached)
    }
}

/// Raw mode, the inline viewport and the key reader around the interface.
async fn terminal(
    start: link::Start,
    root: link::Root,
    opts: Options,
    location: RootLocation,
) -> Result<FinalSession> {
    enable_raw_mode()?;
    let raw = RawGuard;

    // Both ask the terminal something and read the answer, so both happen
    // before any key reader exists to swallow it — same rule as the viewport.
    let enhanced = Enhanced::enable();
    let bracketed = Bracketed::enable()?;
    let no_auto_wrap = NoAutoWrap::enable()?;

    // Built before any key reader exists: an inline viewport asks the terminal
    // where the cursor is, and a reader would eat the reply.
    let mut screen = TermScreen::new(BASE_LIVE as u16)?;
    bruh_core::startup::mark("terminal: screen set up");
    let mut ui = Ui::new(start, opts, screen.width().max(1)).await?;
    bruh_core::startup::mark("terminal: ui built");
    ui.root = Some(root);
    let mut keys = Keys::start();
    let result = ui.interact(&mut screen, &mut keys, location).await;
    // A failing terminal is not the human asking to stop: leave the turns for
    // whoever continues the journal, rather than stopping them.
    if result.is_err() && location.owned() {
        ui.suspend();
    }
    ui.abandon_fork_open();
    // Explicit Quit has already stopped and folded a running turn. Terminal
    // loss suspends the embedded host, but only detaches from a daemon.
    let finished = ui.finish(&mut screen, &mut keys).await;
    let final_session = ui.final_session();
    ui.root.take();
    drop(keys);
    let given_back = screen.leave();
    drop(screen);
    // A long conversation's ledger takes milliseconds to free, and nothing
    // waits on that: the process is leaving.
    let ledger = std::mem::take(&mut ui.transcript);
    std::thread::spawn(move || drop(ledger));
    drop(no_auto_wrap);
    drop(bracketed);
    drop(enhanced);
    drop(raw);
    result.and(finished).and(given_back).map(|()| final_session)
}

impl Ui {
    async fn new(start: link::Start, opts: Options, width: usize) -> Result<Self> {
        // Grammars for the restored history compile while the terminal is set up.
        highlight::prewarm(&start.items);
        let effort = start.effort.as_deref().unwrap_or("default").to_string();
        let metadata = metadata::Load::start(
            opts.providers
                .clone()
                .filter(|providers| listed(&providers.list(), &start.provider).is_some())
                .ok_or_else(|| anyhow::anyhow!("startup provider is not registered"))?,
            start.inbox.generation(),
            bruh_core::action::Settings {
                provider: start.provider.clone(),
                model: start.model.clone(),
                effort: start.effort.clone(),
            },
        );
        let cwd = start.cwd.clone();
        let home = start.home.clone();
        let pwd = view::pwd(&cwd, home.as_deref());
        let places = view::Places {
            cwd: Some(cwd.clone()),
            home: home.clone(),
            agents: opts.palette.borrow().agents.clone(),
            markdown: opts.palette.borrow().markdown.clone(),
        };
        let (session_name, session_name_revision) =
            sessions::session_name(opts.sessions.clone(), start.session_path.clone()).await;

        let startup = view::startup(
            &start.model,
            &cwd,
            start.daemon.as_deref(),
            start.session_path.as_deref(),
            &start.context_files,
            home.as_deref(),
        );

        let cost = start.cost;
        let seen = Seen {
            settings: Some((
                start.provider.clone(),
                start.model.clone(),
                start.effort.clone(),
            )),
            phase: view::phase(start.status.phase.as_known()),
            activity: start
                .status
                .activity
                .as_option()
                .and_then(|call| call.id.clone())
                .filter(|id| !id.is_empty()),
        };
        let mut ui = Ui {
            input: Input::new(),
            session_inputs: std::collections::HashMap::new(),
            pending: frame::Pending::default(),
            context_known: cost.steps == 0 || start.context_measured,
            cost: cost.clone(),
            seen,
            md: None,
            transcript: transcript::Transcript::default(),
            diagnostics: diagnostics::Diagnostics::default(),
            rebuild_requested: false,
            full_rebuild: false,
            streaming: String::new(),
            drawn: view::Drawn::default(),
            attempt_output: false,
            turn_cost: pb::Cost::default(),
            turn_base: cost.clone(),
            turn_started: None,
            turn_tools: 0,
            turn_failed: None,
            conversation: view::Conversation::default(),
            picker: None,
            message: None,
            progress: None,
            switch_ui: None,
            command_completion: None,
            tasks: start.tasks,
            task_rx: start.task_news,
            tools: (0, 0),
            tool_transcript: view::ToolTranscript::new(places.clone()),
            places,
            previous_dir: None,
            inbox: start.inbox,
            commands: start.commands,
            dirty: false,
            painted: Instant::now(),
            pwd,
            session_name,
            session_name_revision,
            metadata,
            status: Status {
                effort,
                ..Status::new(start.provider.clone(), &start.model).with_cost(&cost)
            },
            palette: opts.palette.clone(),
            palette_closed: false,
            selection_saves: selection::Saves::new(opts.save_selection.clone()),
            name_saves: names::Saves::new(opts.sessions.clone()),
            quit_requested: false,
            quit_prompt: false,
            suspended: false,
            suspend_requested: false,
            viewing: None,
            graphics: BrowserGraphics::default(),
            root: None,
            running_turn: None,
            sign_in_due: false,
            recoveries: start.recoveries,
            connection_seen: start
                .connection
                .as_ref()
                .map_or(link::ConnectionState::Connected, |c| c.state()),
            connection: start.connection,
            daemon: start.daemon.clone(),
            earlier: None,
            pending_fork: None,
            dictation: None,
            opts,
            #[cfg(test)]
            projection: None,
        };

        // Resume restores core state before the frontend exists. Project that same
        // history into terminal scrollback once; do not synthesize events, which
        // would make it look new or append it to the session again.
        ui.emit(startup);
        ui.emit_history(width, &start.items, start.human_turns, start.earlier);
        if let Some(agents) = &ui.opts.agents {
            let entries = agents.entries();
            if !entries.is_empty() {
                let palette = ui.palette.borrow().agents.clone();
                let mut spans = vec![Span::styled("agents   ", view::dim())];
                for (i, entry) in entries.iter().enumerate() {
                    if i > 0 {
                        spans.push(Span::styled(", ", view::dim()));
                    }
                    spans.push(Span::styled(entry.name.clone(), palette.style(&entry.name)));
                }
                spans.push(Span::styled(" · restored idle · Ctrl-T", view::dim()));
                ui.emit(vec![Line::from(spans)]);
            }
        }

        Ok(ui)
    }
}

impl Ui {
    /// The terminal's loop: keys, the root's news, and everything else that
    /// changes what is drawn. Explicit Quit waits for the root's turn to end;
    /// terminal loss returns immediately, suspending only owned roots.
    async fn interact(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
        location: RootLocation,
    ) -> Result<()> {
        let mut agents_watch = self.opts.agents.as_ref().map(|agents| agents.subscribe());
        let mut secrets_watch = self
            .opts
            .secrets
            .as_ref()
            .map(|secrets| secrets.subscribe());
        let mut tasks_watch = self.tasks.subscribe_tally();
        let mut tally = self.tasks.tally();
        let mut plugins_watch = self.commands.subscribe();
        let mut connection_watch = self.connection.as_ref().map(|c| c.subscribe());
        let mut exit_watch = self.opts.exit.clone();
        self.draw(screen)?;
        loop {
            // A session switch is accepted synchronously by the queue. Apply
            // its queued projection before a key can use the old turn or child
            // with the newly selected queue.
            if let Some(recovery) = self
                .recoveries
                .as_mut()
                .and_then(|recoveries| recoveries.try_recv().ok())
            {
                self.recover(recovery, screen.width().max(1))?;
                continue;
            }
            // Quitting mid-turn stops the turn and waits for its end, so the
            // repairs and footer reach scrollback before the terminal goes.
            // Without a connection neither the stop nor the end can arrive:
            // detach at once and leave the turn to its host.
            if self.quit_requested && (self.running_turn.is_none() || self.offline()) {
                return Ok(());
            }
            if !self.quit_requested
                && self
                    .opts
                    .secrets
                    .as_ref()
                    .is_some_and(|secrets| secrets::any_pending(&secrets.state()))
            {
                let alive = self.show_secret_requests(screen, keys).await?;
                if !alive {
                    self.quit_requested = true;
                    if location.owned() {
                        self.stop_turn();
                    }
                    return Ok(());
                }
                if let Some(watch) = &mut secrets_watch {
                    watch.borrow_and_update();
                }
                self.draw_now(screen)?;
                continue;
            }
            if self.sign_in_due {
                self.sign_in_due = false;
                self.offer_sign_in(screen, keys).await?;
            }
            if screen.needs_rebase() || self.rebuild_requested {
                self.refit_with_keys(screen, keys).await?;
            }
            // Only a resize still settling needs a clock: `rebase_ready` waits
            // for a quiet period, and nothing else would wake us when it ends.
            let settling = screen.needs_rebase() || self.rebuild_requested;
            // What the frame budget deferred has to be drawn by something, and
            // events are not it: they stop for as long as the slowest tool
            // takes.
            let due = self
                .dirty
                .then(|| FRAME.saturating_sub(self.painted.elapsed()));
            // Running calls and other agents' rows animate; nothing else does.
            let animating = self.tool_transcript.has_pending() || self.agents_running();
            let animation_due = SPINNER_FRAME.saturating_sub(self.painted.elapsed());
            // The listening clock's next second.
            let dictation_tick = self
                .dictation
                .as_ref()
                .filter(|d| !d.finishing)
                .map(|d| d.tick());
            let ev = tokio::select! {
                _ = tokio::time::sleep(FRAME), if settling => continue,
                // A turn's end must not wait for the frame budget.
                Some(recovery) = next_recovery(&mut self.recoveries) => {
                    self.recover(recovery, screen.width().max(1))?;
                    // Do not append a replacement snapshot to native history;
                    // the next loop rebuilds it with the key reader paused.
                    continue;
                }
                Some(news) = next_news(&mut self.root) => {
                    let width = screen.width().max(1);
                    let ended = matches!(news, link::News::Root(Change::TurnEnded(_)));
                    let started = matches!(news, link::News::Started(_));
                    self.root_news(news, width)?;
                    if ended || started {
                        // A turn's edges paint at once: the prompt leaves, the
                        // footer and the idle state arrive.
                        self.draw_now(screen)?;
                    } else {
                        self.draw_if_due(screen, Instant::now())?;
                    }
                    continue;
                }
                // Do not change composers beneath dictation or a quit prompt.
                Some(result) = next_fork(&mut self.pending_fork),
                    if !self.quit_requested && !self.quit_prompt && self.dictation.is_none() => {
                    self.pending_fork = None;
                    if let Err(error) = result.and_then(|open| {
                        if self.switch_ui.is_some() || !open()? {
                            self.message = Some("Fork saved in the session catalog".into());
                        }
                        Ok(())
                    }) {
                        self.message = Some(format!("Fork: {error:#}"));
                        self.diagnostic(Severity::Error, "fork", format!("{error:#}"));
                    }
                    self.dirty = true;
                    continue;
                }
                news = next_dictation(&mut self.dictation) => {
                    match self.dictation_news(news) {
                        // Enter pressed while listening: send, now that the text is in.
                        Some(ev) => ev,
                        None => {
                            self.draw_now(screen)?;
                            continue;
                        }
                    }
                }
                _ = tokio::time::sleep(dictation_tick.unwrap_or_default()),
                    if dictation_tick.is_some() && !settling => {
                    self.draw_now(screen)?;
                    continue;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)),
                    if self.is_closing_switch() && !settling => {
                    self.draw_now(screen)?;
                    continue;
                }
                k = keys.read_event() => match k {
                    Some(Ok(ev)) => ev,
                    // Terminal loss detaches from a remote root. A local root
                    // belongs to this terminal's teardown, but the human did
                    // not ask to stop it: its turn is left for the next
                    // executor (RFC 0035).
                    _ => {
                        self.quit_requested = true;
                        if location.owned() {
                            self.suspend();
                        }
                        return Ok(());
                    }
                },
                Some(request) = next_exit(&mut exit_watch) => {
                    exit_watch = None;
                    self.quit_requested = true;
                    match request {
                        ExitRequest::Suspend => {
                            self.suspend();
                            return Ok(());
                        }
                        ExitRequest::Stop => self.stop_turn(),
                    }
                    continue;
                }
                Some(saved) = self.name_saves.rx.recv() => {
                    self.name_saved(saved, screen)?;
                    continue;
                }
                Some(result) = self.selection_saves.rx.recv() => {
                    self.selection_saved(result, screen)?;
                    continue;
                }
                Some(loaded) = self.metadata.rx.recv() => {
                    self.fold_metadata(loaded);
                    self.draw_now(screen)?;
                    continue;
                }
                Some(message) = self.opts.next_notice() => {
                    self.notice(message, screen)?;
                    continue;
                }
                palette = self.palette.changed(), if !self.palette_closed => {
                    self.palette_news(palette, screen)?;
                    continue;
                }
                Some(ev) = self.task_rx.recv(), if self.task_news_ready() => {
                    self.task_news(ev, screen)?;
                    // Project every task transition already waiting before the
                    // redraw. Core independently preserves their input ordering
                    // and batches only adjacent completion markers.
                    self.drain_task_news(screen)?;
                    // Rare and unprompted, so it paints at once.
                    self.draw_now(screen)?;
                    continue;
                }
                Some(loaded) = next_earlier(&mut self.earlier) => {
                    self.earlier_loaded(loaded);
                    self.draw_now(screen)?;
                    continue;
                }
                Some(state) = connection::news(&mut connection_watch) => {
                    self.connection_changed(state)?;
                    self.draw_now(screen)?;
                    continue;
                }
                _ = tokio::time::sleep(connection::COUNTDOWN), if self.counting_down() && !settling => {
                    self.draw_now(screen)?;
                    continue;
                }
                Some(()) = agent_news(&mut agents_watch) => {
                    self.refresh_view(screen.width().max(1));
                    self.draw_now(screen)?;
                    continue;
                }
                // A result collected or delivered changes the status bar's
                // count without a transition to show.
                Ok(()) = tasks_watch.changed() => {
                    let now = self.tasks.tally();
                    if now != tally {
                        tally = now;
                        self.dirty = true;
                        self.draw_if_due(screen, Instant::now())?;
                    }
                    continue;
                }
                // A plugin's status changed (a goal paused, say) with no
                // event of its own to repaint: the status bar shows the new
                // one rather than whatever was drawn last.
                Ok(()) = plugins_watch.changed() => {
                    self.dirty = true;
                    self.draw_if_due(screen, Instant::now())?;
                    continue;
                }
                Some(()) = secret_news(&mut secrets_watch) => {
                    if !self.quit_requested
                        && self
                            .opts
                            .secrets
                            .as_ref()
                            .is_some_and(|secrets| secrets::any_pending(&secrets.state()))
                    {
                        let alive = self.show_secret_requests(screen, keys).await?;
                        if !alive {
                            self.quit_requested = true;
                            if location.owned() {
                                self.stop_turn();
                            }
                            return Ok(());
                        }
                        if let Some(watch) = &mut secrets_watch {
                            watch.borrow_and_update();
                        }
                        self.draw_now(screen)?;
                    }
                    continue;
                }
                // Neither while a resize settles: the refit draws the frame,
                // and one drawn before it is laid out for the old size.
                _ = tokio::time::sleep(due.unwrap_or_default()), if due.is_some() && !settling => {
                    self.draw_now(screen)?;
                    continue;
                }
                _ = tokio::time::sleep(animation_due), if animating && !settling => {
                    self.draw_now(screen)?;
                    continue;
                }
            };

            let key = match ev {
                TermEvent::Key(k) => k,
                // Dictated text owns the editor until it is in.
                TermEvent::Paste(_) if self.dictation.is_some() => continue,
                TermEvent::Paste(text) => {
                    self.paste(&text);
                    self.draw_now(screen)?;
                    continue;
                }
                TermEvent::Resize(..) => {
                    self.refit_with_keys(screen, keys).await?;
                    continue;
                }
                // Focus and anything else: a redraw is the right response.
                _ => {
                    self.draw(screen)?;
                    continue;
                }
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            // Before Escape stops a turn: while dictating, it stops listening.
            if self.dictation.is_some() || dictation_toggle(&key) {
                self.dictation_key(key);
                self.draw_now(screen)?;
                continue;
            }
            // Escape stops the root's turn — only when the root is on screen;
            // in another agent's view it returns to the root instead.
            if cancels_inflight(&key) && self.viewing.is_none() {
                if self.is_closing_switch() {
                    self.force_switch_teardown();
                    self.draw_now(screen)?;
                    continue;
                }
                if self.offline() {
                    // A stop cannot reach the host now, and is not kept to
                    // be sent once it can: that turn may be long gone.
                    if let Some(turn) = self.running_turn {
                        self.message = Some(format!(
                            "not connected to the daemon: turn {turn} cannot be stopped from here until it is back"
                        ));
                        self.draw(screen)?;
                        continue;
                    }
                } else {
                    self.stop_turn();
                    if self.running_turn.is_some() {
                        continue;
                    }
                }
            }
            // Enter on an empty prompt while disconnected: try again now.
            if self.offline()
                && key.code == KeyCode::Enter
                && key.modifiers.is_empty()
                && self.viewing.is_none()
                && self.input.text().trim().is_empty()
            {
                self.retry_connection();
                self.message = Some("retrying the daemon now".into());
                self.draw(screen)?;
                continue;
            }

            let action = self.key(key);
            if self.queue_action(&action) {
                self.draw(screen)?;
                continue;
            }
            match action {
                Action::Quit
                    if location.owned()
                        && !self.offline()
                        && self.running_turn.is_some()
                        && self.background_possible().await =>
                {
                    self.quit_prompt = true;
                    self.message = Some(QUIT_PROMPT.into());
                }
                Action::Quit | Action::QuitStop => {
                    self.quit_requested = true;
                    // Offline, a stop could not be delivered, and is never
                    // kept for later: quitting only detaches.
                    if !self.offline() {
                        self.stop_turn();
                    }
                }
                Action::QuitBackground => {
                    self.quit_requested = true;
                    self.suspend();
                    return Ok(());
                }
                Action::Fork if self.switch_ui.is_some() => {
                    self.message = Some("cannot fork while switching sessions".into());
                }
                Action::Fork => self.fork(),
                Action::Submit(line) if self.switch_ui.is_some() => {
                    self.keep_draft(&line);
                    self.message = Some("switching sessions…".into());
                }
                Action::Submit(line) if self.offline() => self.submit_offline(&line),
                Action::Submit(line) => {
                    if let Some(agents) = &self.opts.agents {
                        agents.human_input();
                    }
                    // The host attaches the human's browser steps itself.
                    self.submit_with(line, "", screen.width().max(1))?;
                }
                Action::Effort(_)
                | Action::CycleEffort
                | Action::Compact
                | Action::GenerateName => {
                    unreachable!("queued above")
                }
                Action::Name(name) => self.name_session(name),
                Action::Message(message) => self.message = Some(message),
                Action::Pwd | Action::Cd(_) => self.directory_message(&action),
                Action::Pick
                | Action::Sessions
                | Action::Mcps
                | Action::Secrets
                | Action::Skills
                | Action::Delivery
                | Action::Diagnostics
                | Action::Outputs
                | Action::Scripts
                | Action::Tasks
                | Action::Help
                | Action::Browser
                | Action::Agents => {
                    self.open_panel(action, screen, keys).await?;
                }
                Action::Tell(line) => {
                    self.tell_viewed(&line, "");
                }
                Action::BrowserProfile(_) if self.running_turn.is_some() => {
                    self.message = Some("finish or cancel the current activity first".into());
                }
                Action::BrowserProfile(None) => {
                    self.pick_browser_profile(screen, keys).await?;
                }
                Action::BrowserProfile(Some(name)) => {
                    // Blocking and deliberately not spawned: a profile import
                    // must complete before another selection can replace it.
                    self.message = Some(match &self.opts.browser_profile {
                        Some(control) => match browser_profiles::apply(control.as_ref(), &name) {
                            Ok(said) => said,
                            Err(e) => format!("{e:#}"),
                        },
                        None => "this build has no browser to give a profile to".into(),
                    });
                }
                Action::Redraw => {}
                Action::Rebuild => {
                    self.rebuild_requested = true;
                    self.full_rebuild = true;
                }
                Action::View(name) => self.view_agent(&name),
                Action::Root => self.view_root(),
            }
            self.draw(screen)?;
        }
    }

    /// Typed input for the root, as `Agent::run` would take it: a plugin
    /// command if one claims it, otherwise the human's message. Queued either
    /// way; the root's loop takes it now or at its turn's next boundary.
    /// `block` (what the human did in the browser) is appended to a
    /// message. Whether a message was queued: a refused one stays in the
    /// editor without the block, and a command never takes it.
    fn submit_with(&mut self, line: String, block: &str, width: usize) -> Result<bool> {
        self.submit_line(line, block, width)
    }

    fn submit_line(&mut self, line: String, block: &str, width: usize) -> Result<bool> {
        match self.commands.prepare(&line) {
            Ok(Some(output)) => {
                if let Some(message) = output.message.filter(|message| !message.is_empty()) {
                    self.fold(
                        Change::Notice(Box::new(pb::Notice {
                            source: Some("command".into()),
                            text: message,
                            ..Default::default()
                        })),
                        width,
                    )?;
                }
            }
            Ok(None) => {
                if let Err(error) = self.inbox.push_user(format!("{line}{block}")) {
                    self.keep_draft(&line);
                    self.message = Some(format!("not sent, kept here: {error:#}"));
                    return Ok(false);
                }
                return Ok(true);
            }
            Err(error) => {
                self.keep_draft(&line);
                self.message = Some(format!("{error:#}"));
            }
        }
        Ok(false)
    }

    fn fork(&mut self) {
        self.message = Some(if self.viewing.is_some() {
            "Fork the root conversation, not a child agent".into()
        } else if self.pending_fork.is_some() {
            "A fork is already in progress".into()
        } else {
            let generation = self.inbox.generation();
            self.pending_fork = Some(tokio::spawn(self.inbox.clone().fork(generation)));
            "Forking…".into()
        });
        self.dirty = true;
    }

    /// Drop the terminal's waiter. A fork already started by the host is
    /// still saved, but must not take over a newer navigation choice.
    fn abandon_fork_open(&mut self) {
        if let Some(fork) = self.pending_fork.take() {
            fork.abort();
        }
    }

    async fn background_possible(&self) -> bool {
        match &self.opts.daemon {
            Some(probe) => probe().await,
            None => false,
        }
    }

    /// Leave the turn running in its journal for the next executor.
    fn suspend(&mut self) {
        self.suspend_requested = true;
        self.suspended |= self.running_turn.is_some();
        if let Some(root) = self.root.take() {
            root.suspend();
        }
    }

    /// Stop the selected root's turn, or cancel its idle maintenance.
    fn stop_turn(&mut self) {
        if let Some(root) = &self.root {
            if let Some(turn) = self.running_turn {
                root.stop(turn);
            } else {
                root.cancel_maintenance();
            }
        }
    }

    fn final_session(&self) -> FinalSession {
        let snap = self.inbox.snapshot();
        let effort = snap
            .settings
            .as_option()
            .and_then(|s| s.effort.clone())
            .or_else(|| (self.status.effort != "default").then(|| self.status.effort.clone()));
        FinalSession {
            path: link::path(&snap.session_path),
            provider: self.status.provider.clone(),
            model: self.status.model.clone(),
            effort,
            steps: self.cost.steps,
            suspended: self.suspended,
            suspend_requested: self.suspend_requested,
        }
    }

    /// A switch the host runs: its countdown while it closes the session,
    /// nothing once it switched or failed.
    fn apply_switch_progress(&mut self, progress: pb::SessionSwitch) {
        use pb::SessionSwitchState as State;
        let now = Instant::now();
        let phase = progress.state.as_known();
        match phase {
            None | Some(State::SESSION_SWITCH_STATE_UNSPECIFIED) => return,
            Some(State::SESSION_SWITCH_STATE_SWITCHED | State::SESSION_SWITCH_STATE_FAILED) => {
                self.switch_ui = None;
            }
            Some(_) => {
                let is_closing = phase == Some(State::SESSION_SWITCH_STATE_CLOSING);
                let prev_started = self.switch_ui.as_ref().and_then(|s| s.closing_started);
                let closing_started = if is_closing {
                    Some(prev_started.unwrap_or(now))
                } else {
                    None
                };
                self.switch_ui = Some(SwitchUiState {
                    progress,
                    anchored_at: now,
                    closing_started,
                });
            }
        }
        self.dirty = true;
    }

    fn switch_banner(&self, now: Instant) -> Option<String> {
        self.switch_ui.as_ref().and_then(|s| s.banner(now))
    }

    fn is_closing_switch(&self) -> bool {
        self.switch_ui.as_ref().is_some_and(|s| s.closing())
    }

    fn force_switch_teardown(&self) {
        self.inbox.force_switch();
    }

    /// Fold what the root says into the UI's state. Paints nothing; whoever
    /// waits — the main loop or a panel — draws afterwards.
    fn root_news(&mut self, news: link::News, width: usize) -> Result<()> {
        match news {
            link::News::Started(turn) => {
                self.running_turn = Some(turn);
                self.reset_turn_work();
                self.conversation.break_section();
                Ok(())
            }
            link::News::Root(Change::TurnEnded(ended)) => self.turn_ended(*ended, width),
            link::News::Root(change) => self.fold(change, width),
            link::News::Title {
                path,
                generation,
                title,
            } => {
                self.fold_task_backlog(width)?;
                self.session_name_changed(
                    path,
                    generation,
                    title.revision,
                    (!title.title.is_empty()).then_some(title.title),
                );
                self.dirty = true;
                Ok(())
            }
            link::News::Switch(progress) => {
                self.fold_task_backlog(width)?;
                self.apply_switch_progress(progress);
                Ok(())
            }
        }
    }

    /// Replace the projection; only a session switch changes editor or focus.
    fn recover(&mut self, mut recovery: link::Recovery, width: usize) -> Result<()> {
        if let Some(previous) = recovery.switch_from.take() {
            let next_input = self
                .inbox
                .session_path()
                .and_then(|path| self.session_inputs.remove(&path))
                .unwrap_or_default();
            let left = std::mem::replace(&mut self.input, next_input);
            if recovery.switched_to.is_some() && !left.text().is_empty() {
                // The host ran the switch: the draft goes along, and one the
                // target had kept waits for the next time it is shown.
                let kept = std::mem::replace(&mut self.input, left);
                if !kept.text().is_empty()
                    && let Some(path) = self.inbox.session_path()
                {
                    self.session_inputs.insert(path, kept);
                }
            } else if !left.text().is_empty() || !self.session_inputs.contains_key(&previous) {
                // An empty editor does not replace a draft kept for later.
                self.session_inputs.insert(previous, left);
            }
            self.view_root();
            self.previous_dir = None;
            self.message = recovery
                .switched_to
                .take()
                .map(|label| format!("switched to {label}"));
            self.command_completion = None;
        }
        // The adapter pauses later news until `applied`: everything queued here
        // belongs to the superseded projection and is covered by the snapshot.
        if let Some(root) = &mut self.root {
            while root.news.try_recv().is_ok() {}
        }
        while self.task_rx.try_recv().is_ok() {}
        highlight::prewarm(&recovery.items);
        self.pending = frame::Pending::default();
        self.transcript = transcript::Transcript::default();
        self.md = None;
        self.streaming.clear();
        self.drawn = view::Drawn::default();
        self.attempt_output = false;
        self.conversation = view::Conversation::default();
        self.reset_turn_work();
        self.tools = (0, 0);
        self.progress = None;
        self.switch_ui = None;
        self.sign_in_due = false;
        let root = &recovery.status;
        self.cost = root.cost.as_option().cloned().unwrap_or_default();
        self.turn_base = self.cost.clone();
        self.context_known = self.cost.steps == 0 || recovery.context_measured;
        let turn_ended = self.running_turn.is_some() && recovery.running_turn.is_none();
        self.running_turn = recovery.running_turn;
        self.session_name = recovery.title;
        self.session_name_revision = recovery.title_revision;
        let cwd = std::path::PathBuf::from(&root.cwd);
        if self.places.cwd.as_ref() != Some(&cwd) {
            self.previous_dir = None;
        }
        self.places.cwd = Some(cwd.clone());
        self.pwd = view::pwd(&cwd, self.places.home.as_deref());
        self.tool_transcript = view::ToolTranscript::new(self.places.clone());
        let effort = (!root.effort.is_empty()).then(|| root.effort.clone());
        let settings = bruh_core::action::Settings {
            provider: root
                .provider
                .as_option()
                .map_or_else(|| self.status.provider.clone(), link::provider_id),
            model: root.model.clone(),
            effort: effort.clone(),
        };
        let phase = view::phase(root.phase.as_known());
        self.seen = Seen {
            settings: root.provider.as_option().map(|_| {
                (
                    settings.provider.clone(),
                    settings.model.clone(),
                    effort.clone(),
                )
            }),
            phase,
            activity: root
                .activity
                .as_option()
                .and_then(|call| call.id.clone())
                .filter(|id| !id.is_empty()),
        };
        let same_model =
            self.status.provider == settings.provider && self.status.model == settings.model;
        let window = same_model.then_some(self.status.window).flatten();
        self.status = Status {
            phase,
            effort: effort.unwrap_or_else(|| "default".into()),
            window,
            ..Status::new(settings.provider.clone(), &settings.model).with_cost(&self.cost)
        };
        // A prior connection's metadata must not overwrite recovered settings.
        self.metadata = self
            .opts
            .providers
            .clone()
            .filter(|providers| listed(&providers.list(), &settings.provider).is_some())
            .map_or_else(metadata::Load::default, |providers| {
                metadata::Load::start(providers, self.inbox.generation(), settings.clone())
            });
        self.emit(view::startup(
            &settings.model,
            &cwd,
            self.daemon.as_deref(),
            self.inbox.session_path().as_deref(),
            &recovery.context_files,
            self.places.home.as_deref(),
        ));
        // Unlike resumed local history, outstanding remote calls are still
        // running. Leave them in the live projector for their later results.
        self.earlier = None;
        self.await_earlier(
            recovery.earlier.take(),
            &recovery.items,
            recovery.human_turns,
        );
        if recovery.reloaded
            && let Some(path) = self.inbox.session_path()
        {
            self.emit(vec![view::note(&format!(
                "session  {}",
                display_path(&path)
            ))]);
            self.message = Some(format!("resumed {}", path.display()));
        }
        self.project_bounded(width, &recovery.items, recovery.human_turns, true);
        // Below what was settled, above what is still being written.
        if let Some(reconnected) = recovery.reconnected.take() {
            self.reconnected(&reconnected, turn_ended);
        }
        if self.opts.show_reasoning && !recovery.streaming_reasoning.is_empty() {
            self.fold_reasoning(width, &recovery.streaming_reasoning)?;
        }
        if !recovery.streaming_text.is_empty() {
            self.fold_text(width, &recovery.streaming_text)?;
        }
        self.refresh_view(width);
        self.rebuild_requested = true;
        self.dirty = true;
        if let Some(applied) = recovery.applied.take() {
            let _ = applied.send(());
        }
        Ok(())
    }

    fn turn_ended(&mut self, ended: pb::TurnEnded, width: usize) -> Result<()> {
        self.running_turn = None;
        // The loop's account is definitive: a provider error can finish in
        // the same tick as its last Phase event.
        let phase = view::phase(ended.phase.and_then(|phase| phase.as_known()));
        self.seen.phase = phase;
        self.status.phase = phase;
        self.progress = None;
        let failed = !ended.error.is_empty();
        if failed {
            self.fold_task_backlog(width)?;
            self.root_error(ended.error.clone())?;
            self.dirty = true;
        }
        // A stopped turn answers the calls it left without results.
        let stopped = ended.reason.as_known() == Some(pb::turn_ended::Reason::REASON_STOPPED);
        let interrupted = stopped;
        if stopped {
            let repairs = ended.interrupted;
            self.emit(vec![view::error("interrupted")]);
            for item in &repairs {
                let lines = self
                    .tool_transcript
                    .push(item, &self.palette.borrow().markdown.syntax);
                self.emit(lines);
            }
        }
        self.flush_streaming()?;
        self.attempt_output = false;
        self.fold_task_backlog(width)?;
        self.flush_batch()?;
        let label = if interrupted {
            "interrupted"
        } else if let Some(reason) = self.turn_failed.clone() {
            self.emit_bruh(vec![view::error(&reason)]);
            "failed"
        } else {
            "done"
        };
        self.finish_turn_work(label)?;
        self.cost = ended.cost.as_option().cloned().unwrap_or_default();
        self.status.set_cost(&self.cost);
        if failed && !interrupted {
            self.sign_in_due = true;
        }
        Ok(())
    }

    /// Before the terminal is given back: saves still in flight, and the
    /// root's conversation, not an agent's, left in scrollback.
    async fn finish(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        self.metadata.cancel();
        let names = std::mem::replace(&mut self.name_saves, names::Saves::new(None));
        for error in names.finish().await {
            self.emit(vec![view::error(&format!(
                "session name not saved: {error}"
            ))]);
        }
        let saves = std::mem::replace(&mut self.selection_saves, selection::Saves::new(None));
        for error in saves.finish().await {
            self.emit(vec![view::error(&format!("selection not saved: {error}"))]);
        }
        // While raw mode is still on, because this writes escape sequences,
        // and before the cursor is anybody else's business.
        self.view_root();
        self.draw(screen)?;
        while screen.needs_rebase() || self.rebuild_requested || !self.pending.is_empty() {
            self.refit_with_keys(screen, keys).await?;
            if screen.needs_rebase() {
                tokio::time::sleep(FRAME).await;
            }
        }
        Ok(())
    }
}

async fn next_fork(
    pending: &mut Option<tokio::task::JoinHandle<Result<link::ForkOpening>>>,
) -> Option<Result<link::ForkOpening>> {
    match pending {
        Some(task) => Some(
            task.await
                .map_err(anyhow::Error::from)
                .and_then(|result| result),
        ),
        None => std::future::pending().await,
    }
}

/// The root's next news, or never without a root loop.
async fn next_news(root: &mut Option<link::Root>) -> Option<link::News> {
    match root {
        Some(root) => root.news.recv().await,
        None => std::future::pending().await,
    }
}

/// What the running dictation reports, or never without one.
async fn next_dictation(dictation: &mut Option<dictation::Dictating>) -> Option<dictation::News> {
    match dictation {
        Some(dictation) => dictation.next().await,
        None => std::future::pending().await,
    }
}

/// Ctrl-Space, which starts and stops dictation. Terminals send it as NUL,
/// which arrives as a control space.
fn dictation_toggle(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL)
}

/// History still loading for the restored projection, or never.
async fn next_earlier(
    earlier: &mut Option<tokio::sync::oneshot::Receiver<Vec<pb::Entry>>>,
) -> Option<Result<Vec<pb::Entry>, tokio::sync::oneshot::error::RecvError>> {
    match earlier {
        Some(earlier) => Some(earlier.await),
        None => std::future::pending().await,
    }
}

/// A replacement remote snapshot, or never for local roots.
async fn next_recovery(
    recoveries: &mut Option<tokio::sync::mpsc::UnboundedReceiver<link::Recovery>>,
) -> Option<link::Recovery> {
    match recoveries {
        Some(recoveries) => recoveries.recv().await,
        None => std::future::pending().await,
    }
}

/// What woke a panel: a terminal event for it, or news from the turn running
/// behind it, already folded into the UI's state.
enum PanelWake {
    Terminal(Option<std::io::Result<TermEvent>>),
    Turn,
}

impl Ui {
    /// A panel's wait for its next terminal event.
    ///
    /// What is on screen must not decide what the UI knows. A panel owns the
    /// screen, not the conversation: the turn running behind it keeps being
    /// folded here — status, cost, rows for scrollback — and the panel redraws
    /// from that state. Nothing is painted to the primary screen until the
    /// panel closes, and then it is all there.
    async fn panel_wake(&mut self, keys: &mut Keys, width: usize) -> Result<PanelWake> {
        let news = tokio::select! {
            biased;
            ev = keys.read_event() => return Ok(PanelWake::Terminal(ev)),
            Some(recovery) = next_recovery(&mut self.recoveries) => {
                self.recover(recovery, width)?;
                return Ok(PanelWake::Turn);
            }
            Some(news) = next_news(&mut self.root) => news,
            Some(loaded) = self.metadata.rx.recv() => {
                self.fold_metadata(loaded);
                return Ok(PanelWake::Turn);
            }
            Some(message) = self.opts.next_notice() => {
                self.diagnostic(Severity::Warning, "runtime", message);
                return Ok(PanelWake::Turn);
            }
            Some(saved) = self.name_saves.rx.recv() => {
                self.fold_name_saved(saved);
                return Ok(PanelWake::Turn);
            }
            Some(result) = self.selection_saves.rx.recv() => {
                self.fold_selection_saved(result);
                return Ok(PanelWake::Turn);
            }
            Some(ev) = self.task_rx.recv(), if self.task_news_ready() => {
                self.fold_task_news(ev, width)?;
                return Ok(PanelWake::Turn);
            }
        };
        self.root_news(news, width)?;
        while let Some(Ok(news)) = self.root.as_mut().map(|root| root.news.try_recv()) {
            self.root_news(news, width)?;
        }
        Ok(PanelWake::Turn)
    }
}

fn cancels_inflight(key: &KeyEvent) -> bool {
    key.kind == KeyEventKind::Press && key.code == KeyCode::Esc
}

enum CatalogLoad {
    Ready(Vec<picker::ModelChoice>, Vec<pb::UnavailableModel>),
    Login,
    Unavailable(String),
}

/// The provider `id` names in `list`, if the host has it.
fn listed<'a>(list: &'a pb::ListProvidersResponse, id: &ProviderId) -> Option<&'a pb::Provider> {
    list.providers
        .iter()
        .find(|provider| provider.id.as_option().map(link::provider_id).as_ref() == Some(id))
}

/// The host's providers, in the order the picker lists them.
fn provider_names(list: &pb::ListProvidersResponse) -> Vec<ProviderId> {
    let mut names: Vec<ProviderId> = list
        .providers
        .iter()
        .filter_map(|provider| provider.id.as_option().map(link::provider_id))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Whether `provider` says only a login can make it usable again.
fn needs_login(list: &pb::ListProvidersResponse, provider: &ProviderId) -> bool {
    listed(list, provider).is_some_and(|provider| !provider.available)
}

/// Whether the host can sign in to `provider` interactively.
fn supports_login(list: &pb::ListProvidersResponse, provider: &ProviderId) -> bool {
    listed(list, provider).is_some_and(|provider| provider.interactive_login)
}

/// One interactive sign-in over the host: the authorization URL goes to
/// `url` when the host has one, a pasted redirect or code comes back on
/// `manual`, and readiness is listed again once it completes.
fn login(
    providers: Arc<dyn link::Providers>,
    provider: ProviderId,
    url: tokio::sync::oneshot::Sender<String>,
    manual: tokio::sync::oneshot::Receiver<String>,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
    use anyhow::Context as _;
    use futures_util::StreamExt as _;
    use pb::__buffa::oneof::start_provider_login_response::Update;

    let supported = supports_login(&providers.list(), &provider);
    Box::pin(async move {
        anyhow::ensure!(
            supported,
            "This provider does not support interactive sign-in"
        );
        // Cancelling the panel drops this future, and with it the host's
        // response stream. There is no background sign-in to rejoin.
        tokio::time::timeout(Duration::from_secs(310), async {
            let mut stream = providers.start_login(&provider);
            let first = stream
                .next()
                .await
                .transpose()?
                .and_then(|frame| frame.update);
            let last = if let Some(Update::Authorization(auth)) = first {
                url.send(auth.url)
                    .map_err(|_| anyhow::anyhow!("Provider sign-in panel closed"))?;
                let input_handle = auth.input_handle;
                let submit = async {
                    let Ok(value) = manual.await else {
                        return std::future::pending().await;
                    };
                    providers.submit_login(input_handle, value).await
                };
                // A callback through the browser may complete even while the
                // terminal's optional submission is in flight.
                let frame = tokio::select! {
                    biased;
                    frame = stream.next() => frame,
                    sent = submit => {
                        sent?;
                        stream.next().await
                    }
                };
                frame.transpose()?.and_then(|frame| frame.update)
            } else {
                first
            };
            anyhow::ensure!(
                matches!(last, Some(Update::Completed(_))),
                "The daemon ended provider sign-in without a result"
            );
            providers.refresh().await.map(|_| ())
        })
        .await
        .context("Provider sign-in timed out")?
    })
}

/// Run one provider's browser login on a full-screen panel. The second factor
/// — a security key, a passkey — is the browser's business; this only hands
/// over the URL and waits for the redirect or a pasted code. Hold the modal
/// until dismissal even if the provider finishes while a paste is in flight.
/// `None` when the human cancelled.
async fn sign_in(
    panel: &mut impl ProviderPanel,
    keys: &mut Keys,
    providers: &Arc<dyn link::Providers>,
    provider: &ProviderId,
) -> Result<Option<Result<()>>> {
    let (url_tx, mut url_rx) = tokio::sync::oneshot::channel();
    let mut url_pending = true;
    let (manual_tx, manual_rx) = tokio::sync::oneshot::channel();
    let mut manual_tx = Some(manual_tx);
    let mut authorization_url: Option<String> = None;
    let mut authorization = Input::new();
    let mut authenticating = login(providers.clone(), provider.clone(), url_tx, manual_rx);
    let title = format!("Sign in to {}", provider.label());
    let notice = listed(&providers.list(), provider)
        .filter(|entry| entry.interactive_login)
        .and_then(|entry| entry.login_notice.clone());
    let mut clipboard = None;
    let completed = loop {
        panel.draw(|f| {
            let area = panel::shell(
                f,
                &title,
                "Model / browser authorization",
                panel::hints(&[
                    ("Enter", "submit"),
                    ("Ctrl-Y", "copy URL"),
                    ("Esc", "cancel"),
                ]),
            );
            let mut text = match &authorization_url {
                None => vec![Line::styled("Starting sign-in…", panel::muted())],
                Some(url) => vec![
                    Line::styled(
                        "Finish signing in in the browser; a security key or passkey \
                         prompt appears there.",
                        panel::muted(),
                    ),
                    Line::styled(
                        clipboard.unwrap_or("Open this authorization URL (Ctrl-Y copies it):"),
                        panel::muted(),
                    ),
                    Line::raw(url.as_str()),
                    Line::raw(""),
                    Line::styled(
                        "If the browser is elsewhere, paste the final redirect URL or \
                         authorization code:",
                        panel::title(),
                    ),
                    Line::raw(if manual_tx.is_some() {
                        format!("> {}", "•".repeat(authorization.text().chars().count()))
                    } else {
                        "Code submitted; waiting for the provider…".into()
                    }),
                ],
            };
            if let Some(notice) = &notice {
                text.splice(0..0, notice.lines().map(Line::raw).chain([Line::raw("")]));
            }
            f.render_widget(
                Paragraph::new(text).wrap(ratatui::widgets::Wrap { trim: false }),
                area,
            );
        })?;
        tokio::select! {
            result = &mut authenticating => break Some(result),
            url = &mut url_rx, if url_pending => {
                // A oneshot is consumed on either success or sender closure.
                // Login may finish without ever publishing a URL; never poll
                // that completed receiver again while authentication continues.
                url_pending = false;
                authorization_url = url.ok();
            }
            event = keys.read_event() => match event {
                Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => {
                    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                    match key.code {
                        KeyCode::Esc => break None,
                        KeyCode::Char('c') if ctrl => break None,
                        KeyCode::Char('y') if ctrl => {
                            if let Some(url) = &authorization_url {
                                clipboard = Some(if panel.copy_url(url).is_ok() {
                                    "Clipboard copy requested:"
                                } else {
                                    "Clipboard unavailable; open this URL manually:"
                                });
                            }
                        }
                        KeyCode::Enter if authorization_url.is_some() && !authorization.is_empty() => {
                            if let Some(tx) = manual_tx.take() {
                                let _ = tx.send(authorization.text().to_string());
                                authorization.clear();
                            }
                        }
                        KeyCode::Char(c) if !ctrl && authorization_url.is_some() && manual_tx.is_some() => {
                            authorization.insert(c);
                        }
                        KeyCode::Backspace => authorization.backspace(),
                        KeyCode::Delete => authorization.delete(),
                        KeyCode::Left => authorization.left(),
                        KeyCode::Right => authorization.right(),
                        KeyCode::Home => authorization.home(),
                        KeyCode::End => authorization.end(),
                        _ => {}
                    }
                }
                Some(Ok(TermEvent::Paste(text))) if authorization_url.is_some() && manual_tx.is_some() => {
                    authorization.insert_str(&text);
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Ok(None),
            }
        }
    };
    drop(authenticating);
    drop(authorization);
    drop(authorization_url);
    drop(url_rx);
    drop(manual_tx);

    // After an automatic callback, a pasted redirect and Enter may already
    // be queued or still arrive while the human is looking at this panel.
    // Enter is never dismissal: only a fresh Esc (or Ctrl-C) releases input.
    if let Some(result) = &completed
        && keys.drain()
    {
        let status = if result.is_ok() {
            "Sign-in complete"
        } else {
            "Sign-in failed"
        };
        let dismiss = |key: KeyEvent| {
            key.kind == KeyEventKind::Press
                && (key.code == KeyCode::Esc
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)))
        };
        loop {
            panel.draw(|f| {
                let area = panel::shell(
                    f,
                    &title,
                    "Model / browser authorization",
                    panel::hints(&[("Esc", "close")]),
                );
                f.render_widget(
                    Paragraph::new(vec![Line::raw(status), Line::raw("Press Esc to continue.")]),
                    area,
                );
            })?;
            match keys.read_event().await {
                Some(Ok(TermEvent::Key(key))) if dismiss(key) => break,
                Some(Ok(_)) => {}
                Some(Err(_)) | None => break,
            }
        }
    }
    let _ = keys.drain();
    Ok(completed)
}

/// What the picker offers for provider `name`, as `entry` (its listing, when
/// the host has it) and the host's catalog say.
async fn load_catalog(
    providers: Arc<dyn link::Providers>,
    entry: Option<pb::Provider>,
    name: ProviderId,
) -> (ProviderId, CatalogLoad) {
    let Some(entry) = entry else {
        return (
            name,
            CatalogLoad::Unavailable("provider disappeared".into()),
        );
    };
    if !entry.available {
        let load = if entry.interactive_login {
            CatalogLoad::Login
        } else {
            CatalogLoad::Unavailable(format!("provider `{name}` is not ready on the daemon"))
        };
        return (name, load);
    }
    // A catalog the host could not give still offers the configured default.
    let (models, unavailable) = match providers.model_info(&name, "").await {
        Ok(info) => (info.models, info.unavailable_models),
        Err(_) => (vec![entry.default_model.clone()], Vec::new()),
    };
    if models.is_empty() {
        let load = if entry.interactive_login {
            CatalogLoad::Login
        } else {
            CatalogLoad::Unavailable("provider returned no models".into())
        };
        return (name, load);
    }
    let catalog = futures_util::future::join_all(models.into_iter().map(|model| {
        let info = providers.model_info(&name, &model);
        async move {
            picker::ModelChoice {
                id: model,
                info: info.await.unwrap_or_default(),
            }
        }
    }))
    .await;
    (name, CatalogLoad::Ready(catalog, unavailable))
}

/// Canonical names offered by command-line completion. Aliases remain accepted
/// by the parser, but cycling through aliases would hide the commands that do
/// distinct work.
pub(crate) const COLON_COMMANDS: &[&str] = &[
    "agents",
    "agent",
    "root",
    "browser",
    "browser-profile",
    "cd",
    "compact",
    "effort",
    "help",
    "fork",
    "mcp",
    "name",
    "pwd",
    "delivery",
    "quit",
    "redraw",
    "secrets",
    "sessions",
    "skills",
    "diagnostics",
    "outputs",
    "scripts",
    "tasks",
];

struct CommandCompletion {
    /// What followed `:` when completion started. Reused while Tab cycles.
    prefix: String,
    /// Index in `COLON_COMMANDS` of the candidate currently in the editor.
    selected: usize,
}

enum Action {
    Redraw,
    Rebuild,
    Submit(String),
    /// Show (`None`) or select (`Some`) a model's reasoning effort.
    Effort(Option<String>),
    Compact,
    CycleEffort,
    /// Feedback from a colon command, shown below the status bar.
    Message(String),
    /// Open the provider/model/effort picker; only a choice enters the core queue.
    Pick,
    /// Open the session resume picker.
    Sessions,
    Fork,
    Name(Option<String>),
    /// Let the current model name the session; queued like compaction.
    GenerateName,
    /// Move the session's working directory, as typed: `None` is home, `-`
    /// the previous one. Queued like compaction.
    Cd(Option<String>),
    /// Show the session's working directory.
    Pwd,
    /// Inspect queued, accepted and submitted inputs for the viewed agent.
    Delivery,
    Diagnostics,
    Outputs,
    /// The latest script's whole trace (Ctrl-O).
    Scripts,
    /// Open the root's background tasks.
    Tasks,
    Help,
    /// Open the agents panel.
    Agents,
    /// Watch and drive the shown agent's browser.
    Browser,
    /// The human's message to the agent being viewed.
    Tell(String),
    /// Show another agent's conversation in the main view.
    View(String),
    /// Back to the root's conversation.
    Root,
    /// Show configured MCP generations and their live status.
    Mcps,
    /// Manage password manager vaults and active secret leases.
    Secrets,
    Skills,
    /// Replace bruh's browser profile with a copy of a real one. The argument
    /// names a profile; without it, the one a browser is holding now.
    BrowserProfile(Option<String>),
    /// The human asked to quit. A running turn may be asked about first.
    Quit,
    /// Quit, stopping the running turn.
    QuitStop,
    /// Quit, leaving the running turn for the daemon to continue.
    QuitBackground,
}

/// What a root status said last: a new one shows only what changed.
#[derive(Debug, Clone)]
struct Seen {
    /// Provider, model and effort.
    settings: Option<(ProviderId, String, Option<String>)>,
    phase: pb::Phase,
    /// The call it was running.
    activity: Option<String>,
}

impl Default for Seen {
    fn default() -> Self {
        Seen {
            settings: None,
            phase: pb::Phase::Idle,
            activity: None,
        }
    }
}

struct SwitchUiState {
    progress: pb::SessionSwitch,
    anchored_at: Instant,
    closing_started: Option<Instant>,
}

/// How long a switch's teardown runs before its countdown is shown: a
/// sub-second flicker guard (the host's `switching::COUNTDOWN_DELAY`).
const COUNTDOWN_DELAY: Duration = Duration::from_millis(300);

impl SwitchUiState {
    fn closing(&self) -> bool {
        self.progress.state.as_known() == Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_CLOSING)
    }

    fn banner(&self, now: Instant) -> Option<String> {
        if !self.closing() {
            return None;
        }
        let started = self.closing_started?;
        if now.saturating_duration_since(started) < COUNTDOWN_DELAY {
            return None;
        }
        let elapsed = now.saturating_duration_since(self.anchored_at);
        let rem = Duration::from_millis(self.progress.remaining_ms).saturating_sub(elapsed);
        let label = &self.progress.target_label;
        if rem.is_zero() {
            return Some(format!("switching to {label} — finishing…"));
        }
        let secs = rem.as_millis().div_ceil(1000);
        let what = match (self.progress.processes, self.progress.active_agents) {
            (0, 0) => "background work".to_string(),
            (1, 0) => "1 background job".to_string(),
            (p, 0) => format!("{p} background jobs"),
            (0, 1) => "1 active agent".to_string(),
            (0, a) => format!("{a} active agents"),
            (1, 1) => "1 background job, 1 agent".to_string(),
            (p, 1) => format!("{p} background jobs, 1 agent"),
            (1, a) => format!("1 background job, {a} agents"),
            (p, a) => format!("{p} background jobs, {a} agents"),
        };
        Some(format!(
            "switching to {label} — waiting for {what} ({secs}s) · Esc to kill now"
        ))
    }
}

struct Ui {
    input: Input,
    /// Draft, caret and input history belong to this terminal and session,
    /// never to another watcher or to the next selected conversation.
    session_inputs: std::collections::HashMap<std::path::PathBuf, Input>,
    /// Finished output remains ours until a frame's history is accepted.
    pending: frame::Pending,
    /// The session's cost, as the host last sent it and this terminal's
    /// steps since.
    cost: pb::Cost,
    /// Historical usage is not a fresh fork's current prompt measurement.
    context_known: bool,
    /// The root's status as last folded, which the next is told apart from.
    seen: Seen,
    /// Prose, as it streams. Markdown is only Markdown once a block closes, so
    /// this holds the open block and hands over rows that can never change.
    md: Option<usize>,
    transcript: transcript::Transcript,
    diagnostics: diagnostics::Diagnostics,
    rebuild_requested: bool,
    /// Ctrl-L or `:redraw`: the next rebuild writes the entire ledger.
    full_rebuild: bool,
    /// The unfinished tail of a reasoning block, which is plain dim text.
    /// Completed lines go straight to scrollback.
    streaming: String,
    /// What the deltas already put on screen, per kind.
    drawn: view::Drawn,
    /// Visible output from this provider attempt, not durable history.
    attempt_output: bool,
    /// This turn only, for the line printed when it ends. `cost` is the whole
    /// session and outlives it.
    turn_cost: pb::Cost,
    /// The session's cost when this turn began.
    turn_base: pb::Cost,
    turn_started: Option<Instant>,
    turn_tools: usize,
    /// First line of the turn's first error, for the transcript; the full
    /// text goes to the diagnostics panel.
    turn_failed: Option<String>,
    conversation: view::Conversation,
    /// Open while choosing a provider or model. Pure UI state: the agent knows
    /// nothing about it until something is picked.
    picker: Option<picker::Picker>,
    /// Vim-like command feedback below the status bar. Cleared by the next key.
    message: Option<String>,
    /// The prefix and current candidate while repeated Tab presses cycle command
    /// names. Any other key ends the cycle.
    command_completion: Option<CommandCompletion>,
    /// Read at draw time rather than pushed as events: the table is the truth
    /// and a count that lags it would be worse than none.
    tasks: Arc<dyn link::TaskView>,
    /// Display transitions have a session-long receiver, not an idle-only one.
    task_rx: tokio::sync::mpsc::UnboundedReceiver<pb::TaskUpdate>,
    /// How much of this round trip's tool batch has come back. Reset when the
    /// round trip's usage lands, which is the event that arrives just before
    /// its tools run.
    tools: (usize, usize),
    /// The one durable-item projector shared by live and resumed tool history.
    tool_transcript: view::ToolTranscript,
    /// The session's directory and home, for showing paths relative to them.
    places: view::Places,
    /// Where the last `:cd` moved from, for `:cd -`.
    previous_dir: Option<std::path::PathBuf>,
    /// Core-owned pending input. This clone submits while `Agent::run` owns the
    /// mutable agent and projects the same authoritative queue for display.
    inbox: Arc<dyn link::Queue>,
    commands: Arc<dyn link::CommandSource>,
    /// Something changed and the live region has not caught up.
    dirty: bool,
    /// When the live region was last painted, for the frame budget.
    painted: Instant,
    /// The working directory shown on the right side of the status bar.
    pwd: String,
    /// Cached session metadata; absent names add nothing to the status bar.
    session_name: Option<String>,
    /// Highest confirmed metadata revision for the selected session generation.
    session_name_revision: u64,
    /// The status bar's changing input, projected from events. Never read off
    /// the agent: during a turn it is borrowed by the run.
    status: Status,
    metadata: metadata::Load,
    /// Live auxiliary work is distinct from a command result or model prose.
    progress: Option<String>,
    switch_ui: Option<SwitchUiState>,
    palette: tokio::sync::watch::Receiver<Palette>,
    palette_closed: bool,
    selection_saves: selection::Saves,
    name_saves: names::Saves,
    quit_requested: bool,
    /// Quitting mid-turn asked what to do with the turn and waits for the key.
    quit_prompt: bool,
    /// A running turn was suspended on the way out.
    suspended: bool,
    /// The terminal ended its roots by suspending rather than stopping them,
    /// running or not: what a host it owns still runs is suspended too.
    suspend_requested: bool,
    /// The root's loop: where input goes in and news comes out. `None` only
    /// in tests that drive the UI by hand.
    root: Option<link::Root>,
    /// The root's turn running now, by number, for stopping it.
    running_turn: Option<u64>,
    /// A turn failed in a way a sign-in may fix; offered once the screen is free.
    sign_in_due: bool,
    /// Another agent's conversation, when that is what the main view shows.
    viewing: Option<viewing::Viewing>,
    /// What the terminal can draw, once the browser view has asked it.
    graphics: BrowserGraphics,
    recoveries: Option<tokio::sync::mpsc::UnboundedReceiver<link::Recovery>>,
    /// The conversation's connection; `None` only in tests.
    connection: Option<Arc<dyn link::Connection>>,
    /// The daemon's socket, for the startup banner; `None` on the embedded host.
    daemon: Option<std::path::PathBuf>,
    /// The connection's state as last shown, for saying what changed.
    connection_seen: link::ConnectionState,
    /// History before the restored projection, still being loaded.
    earlier: Option<tokio::sync::oneshot::Receiver<Vec<pb::Entry>>>,
    /// Fork construction, tied to the selection that requested it.
    pending_fork: Option<tokio::task::JoinHandle<Result<link::ForkOpening>>>,
    /// Speech going into the prompt; the editor takes no other edits meanwhile.
    dictation: Option<dictation::Dictating>,
    opts: Options,
    /// The host's projection of what tests script as core events.
    #[cfg(test)]
    projection: Option<bruh_web::Projection>,
}

impl Ui {
    fn name_session(&mut self, name: Option<String>) {
        let result = (|| -> Result<String> {
            let path = self
                .inbox
                .session_path()
                .ok_or_else(|| anyhow::anyhow!("no session to name"))?;
            anyhow::ensure!(self.opts.sessions.is_some(), "session storage is disabled");
            let Some(name) = name else {
                return Ok(self.session_name.as_ref().map_or_else(
                    || "session is unnamed".into(),
                    |name| format!("session name: {name}"),
                ));
            };
            let name = if name == "-" {
                None
            } else {
                Some(bruh_core::session_store::validate_name(&name)?.to_owned())
            };
            if let Some(root) = &self.root {
                root.cancel_maintenance();
            }
            self.name_saves
                .push(path, name.clone(), self.session_name.clone())?;
            self.session_name = name;
            Ok(self.session_name.as_ref().map_or_else(
                || "session name cleared".into(),
                |name| format!("session named: {name}"),
            ))
        })();
        self.message = Some(result.unwrap_or_else(|error| format!("{error:#}")));
        self.dirty = true;
    }

    fn name_saved(&mut self, saved: names::Saved, screen: &mut dyn Screen) -> Result<()> {
        self.fold_name_saved(saved);
        self.draw_now(screen)
    }

    fn fold_name_saved(&mut self, saved: names::Saved) {
        if self.inbox.session_path().as_deref() == Some(saved.path())
            && let Some(revision) = saved.revision
        {
            self.session_name_revision = self.session_name_revision.max(revision);
        }
        if let Some((path, name)) = self.name_saves.apply(&saved)
            && self.inbox.session_path().as_ref() == Some(&path)
        {
            self.session_name = name;
            if saved.result.is_err() {
                self.message = None;
            }
        }
        if let Err(error) = saved.result {
            self.diagnostic(
                Severity::Error,
                "session",
                format!("session name not saved: {error}"),
            );
        }
    }

    fn selection_saved(
        &mut self,
        result: Result<(), String>,
        screen: &mut dyn Screen,
    ) -> Result<()> {
        self.fold_selection_saved(result);
        self.draw_now(screen)
    }

    fn fold_selection_saved(&mut self, result: Result<(), String>) {
        if let Err(error) = result {
            self.diagnostic(
                Severity::Error,
                "settings",
                format!("selection not saved: {error}"),
            );
        }
    }

    fn notice(&mut self, message: String, screen: &mut dyn Screen) -> Result<()> {
        self.diagnostic(Severity::Warning, "runtime", message);
        self.draw_now(screen)
    }

    /// Apply an accepted config snapshot and repaint the live status bar now.
    fn palette_news(
        &mut self,
        changed: Result<(), tokio::sync::watch::error::RecvError>,
        screen: &mut dyn Screen,
    ) -> Result<()> {
        match changed {
            Ok(()) => {
                let (agents, markdown) = {
                    let palette = self.palette.borrow();
                    (palette.agents.clone(), palette.markdown.clone())
                };
                self.places.agents = agents;
                self.places.markdown = markdown;
                self.tool_transcript.set_places(self.places.clone());
                self.draw_now(screen)
            }
            Err(_) => {
                self.palette_closed = true;
                Ok(())
            }
        }
    }

    /// A background task changed state.
    ///
    /// Only an ending is worth a line in scrollback. `queued` and `running`
    /// move the status bar and nothing else — fifty of them would bury the
    /// conversation in bookkeeping about work the user already knows they
    /// started.
    fn task_news(&mut self, news: pb::TaskUpdate, screen: &mut dyn Screen) -> Result<()> {
        self.fold_task_news(news, screen.width().max(1))
    }

    fn fold_task_news(&mut self, update: pb::TaskUpdate, _width: usize) -> Result<()> {
        let state = tasks::state_kind(update.state.as_known());
        if matches!(
            state,
            pb::TaskStateKind::Queued | pb::TaskStateKind::Running
        ) {
            return Ok(());
        }
        self.flush_streaming()?;
        self.conversation.break_section();
        let result = tasks::result(&update);
        let (id, tool) = (update.id, update.tool);
        let failed = result.as_ref().is_some_and(|result| result.is_error);
        let elapsed = result
            .as_ref()
            .and_then(crate::result::elapsed)
            .or_else(|| self.tasks.elapsed(id));
        self.emit(vec![view::task_end(id, &tool, state, failed, elapsed)]);
        if let Some(result) = result {
            let script = crate::scripts::run(String::new(), &result);
            let is_script = script.is_some();
            self.tool_transcript.outputs.push(Arc::new(outputs::Output {
                name: format!("task {id} · {tool}"),
                args: String::new(),
                text: result.output.clone(),
                is_error: result.is_error,
                script,
            }));
            if is_script {
                self.emit(vec![view::task_report_ready()]);
                return Ok(());
            }
            self.emit(
                view::result_lines(
                    &result,
                    &view::Places::default(),
                    &self.markdown_palette().syntax,
                )
                .into_iter()
                .map(OutputRow::from)
                .collect(),
            );
        }
        Ok(())
    }

    /// Leave an unfinished streamed block intact. Task asides can land before
    /// the next message, but must not terminate a Markdown fence or split a word.
    fn task_news_ready(&self) -> bool {
        self.md.is_none() && self.streaming.is_empty()
    }

    fn drain_task_news(&mut self, screen: &mut dyn Screen) -> Result<()> {
        self.fold_task_backlog(screen.width().max(1))
    }

    fn fold_task_backlog(&mut self, width: usize) -> Result<()> {
        while self.task_news_ready() {
            let Ok(ev) = self.task_rx.try_recv() else {
                break;
            };
            self.fold_task_news(ev, width)?;
        }
        Ok(())
    }

    /// Agent actions use the same queue at rest and busy; metadata does not.
    fn queue_action(&mut self, action: &Action) -> bool {
        let command = match action {
            Action::Effort(level) => ActionKind::Effort(level.clone().unwrap_or_default()),
            Action::CycleEffort => ActionKind::CycleEffort(true),
            Action::Compact => ActionKind::Compact(true),
            Action::GenerateName => ActionKind::GenerateName(true),
            Action::Cd(dir) => match self.directory(dir.as_deref()) {
                Some(dir) => ActionKind::ChangeDirectory(dir.display().to_string()),
                None => return false,
            },
            _ => return false,
        };
        self.inbox.push_action(link::action(command));
        self.dirty = true;
        true
    }

    /// Whether any other agent is mid-turn, so its live row needs animating.
    fn agents_running(&self) -> bool {
        self.opts
            .agents
            .as_ref()
            .is_some_and(|agents| agents.entries().iter().any(agents::running))
    }

    /// `:pwd`, or a `:cd` that `directory` could not turn into a path.
    fn directory_message(&mut self, action: &Action) {
        self.message = Some(match action {
            Action::Cd(Some(_)) => "E186: No previous directory".into(),
            Action::Cd(None) => "cd: no home directory".into(),
            _ => self.pwd.clone(),
        });
    }

    /// Where `:cd` was asked to go, with the frontend's shorthands expanded:
    /// nothing is home, `-` is where the last move came from, `~` is home.
    /// A relative path stays relative; core resolves it when the move applies.
    fn directory(&self, typed: Option<&str>) -> Option<std::path::PathBuf> {
        let home = self.places.home.clone();
        match typed {
            None => home,
            Some("-") => self.previous_dir.clone(),
            Some("~") => home,
            Some(path) => match (path.strip_prefix("~/"), home) {
                (Some(rest), Some(home)) => Some(home.join(rest)),
                _ => Some(path.into()),
            },
        }
    }

    /// The root as a row of the agents panel, from what the status bar knows.
    fn root_entry(&self) -> pb::AgentStatus {
        use pb::Phase;
        use pb::agent_live_step::Kind;
        let running = self.status.phase != Phase::Idle;
        let since_turn =
            |started: Instant| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let step = |kind: Kind| pb::AgentLiveStep {
            kind: kind.into(),
            ..Default::default()
        };
        let live_step = match self.status.phase {
            Phase::Idle | Phase::Unspecified => None,
            Phase::AwaitingProvider if self.md.is_some() || !self.streaming.is_empty() => {
                Some(pb::AgentLiveStep {
                    stream_bytes: self.streaming.len() as u64,
                    ..step(Kind::KIND_RESPONDING)
                })
            }
            Phase::AwaitingProvider => Some(step(Kind::KIND_AWAITING_PROVIDER)),
            Phase::RunningTools => Some(pb::AgentLiveStep {
                running_tools: u32::from(self.tool_transcript.has_pending()),
                ..step(Kind::KIND_RUNNING_TOOLS)
            }),
            Phase::CheckingStop => Some(step(Kind::KIND_CHECKING_STOP)),
        };
        pb::AgentStatus {
            name: agents::ROOT.into(),
            state: if running {
                pb::AgentState::AGENT_STATE_RUNNING
            } else {
                pb::AgentState::AGENT_STATE_IDLE
            }
            .into(),
            provider: pb::ProviderIdentity {
                r#type: self.status.provider.kind.clone(),
                name: self.status.provider.name.clone(),
                ..Default::default()
            }
            .into(),
            model: self.status.model.clone(),
            effort: self
                .inbox
                .snapshot()
                .settings
                .as_option()
                .and_then(|settings| settings.effort.clone())
                .unwrap_or_default(),
            cwd: self
                .places
                .cwd
                .as_deref()
                .map(|cwd| cwd.display().to_string())
                .unwrap_or_default(),
            activity: self
                .tool_transcript
                .running()
                .map(|(tool, args)| pb::Call {
                    tool,
                    args,
                    ..Default::default()
                })
                .into(),
            step_elapsed_ms: live_step
                .as_ref()
                .map(|_| self.turn_started.map_or(0, since_turn)),
            live_step: live_step.into(),
            turn_elapsed_ms: self.turn_started.map(since_turn),
            turn_calls: self.turn_started.map(|_| self.turn_tools as u32),
            bg_tasks: Some(u32::try_from(self.tasks.tally().running).unwrap_or(u32::MAX)),
            last_error: self.turn_failed.clone().unwrap_or_default(),
            turns: Some(self.conversation.turn as u32),
            cost: self.cost.clone().into(),
            journal: self
                .inbox
                .session_path()
                .map(|path| path.display().to_string()),
            ..Default::default()
        }
    }

    async fn show_agents(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        let Some(control) = self.opts.agents.clone() else {
            self.message = Some("agents are unavailable in this session".into());
            return Ok(());
        };
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let listed = |ui: &Self| {
                std::iter::once(ui.root_entry())
                    .chain(control.entries())
                    .collect::<Vec<_>>()
            };
            let viewed = self
                .viewing
                .as_ref()
                .map_or(agents::ROOT, |v| v.name.as_str());
            let mut panel = agents::Panel::at(&listed(self), viewed);
            let mut changed = control.subscribe();
            let places = self.places.clone();
            loop {
                let entries = listed(self);
                let deleted = control.deleted();
                paint_panel(&mut term, |frame| {
                    panel.draw(frame, &entries, &deleted, &places)
                })?;
                let running = entries.iter().any(agents::running);
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    _ = changed.changed() => continue,
                    _ = tokio::time::sleep(SPINNER_FRAME), if running => continue,
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                match panel.key(key, &entries) {
                    agents::Outcome::Close => break,
                    agents::Outcome::View(name) => {
                        self.view_agent(&name);
                        break;
                    }
                    agents::Outcome::Stay => {}
                    agents::Outcome::Stop(name) => {
                        panel.notice = Some(match control.stop(&name) {
                            Ok(()) => format!("stopped {name}'s turn"),
                            Err(error) => format!("{error:#}"),
                        });
                    }
                    agents::Outcome::Delete(name) => {
                        panel.notice = Some(match control.delete(&name) {
                            Ok(names) => format!("deleted {}", names.join(", ")),
                            Err(error) => format!("{error:#}"),
                        });
                    }
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }

    async fn pick_browser_profile(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        let Some(control) = self.opts.browser_profile.clone() else {
            self.message = Some("this build has no browser to give a profile to".into());
            return Ok(());
        };
        let entries = match control.list() {
            Ok(entries) => entries,
            Err(error) => {
                self.message = Some(format!("{error:#}"));
                return Ok(());
            }
        };
        let mut selected = None;
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut panel = browser_profiles::Panel::default();
            loop {
                paint_panel(&mut term, |frame| panel.draw(frame, &entries))?;
                let event = match self.panel_wake(keys, width).await? {
                    PanelWake::Terminal(event) => event,
                    PanelWake::Turn => continue,
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                match panel.key(key, &entries) {
                    browser_profiles::Outcome::Stay => {}
                    browser_profiles::Outcome::Close => break,
                    browser_profiles::Outcome::Select(path) => {
                        selected = Some(path);
                        break;
                    }
                }
            }
        }
        if let Some(path) = selected {
            self.message = Some(match control.select(&path) {
                Ok(said) => said,
                Err(error) => format!("{error:#}"),
            });
        }
        self.refit_with_keys(screen, keys).await
    }

    /// Show the complete current MCP runtime projection until dismissed.
    async fn show_mcps(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        let Some(runtime) = self.opts.mcp_runtime.clone() else {
            self.message = Some("MCP runtime is unavailable in this build".into());
            return Ok(());
        };
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut panel = mcp::Panel::default();
            let mut pending: Option<tokio::task::JoinHandle<Result<()>>> = None;
            loop {
                if pending.as_ref().is_some_and(|task| task.is_finished())
                    && let Some(task) = pending.take()
                {
                    panel.notice = match task.await {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error.to_string()),
                        Err(_) => Some("MCP action stopped".into()),
                    };
                }
                let entries = (runtime)();
                panel.sync(&entries);
                paint_panel(&mut term, |frame| panel.draw(frame, &entries))?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break,
                };
                match panel.key(key, &entries) {
                    mcp::Outcome::Close => break,
                    mcp::Outcome::Action(entry, choice) => {
                        if pending.is_none() {
                            if let Some(control) = self.opts.mcp_control.clone() {
                                pending = Some(tokio::spawn(match choice {
                                    mcp::Choice::Run(action) => {
                                        control.action(entry.id, entry.generation, action)
                                    }
                                    mcp::Choice::OpenLink(url) => {
                                        control.open_authorization(entry.id, entry.generation, url)
                                    }
                                }));
                            } else {
                                panel.notice =
                                    Some("MCP management is unavailable in this build".into());
                            }
                        }
                    }
                    mcp::Outcome::Stay => {}
                }
            }
        }
        // The primary screen can reflow while the alternate one is visible.
        // Find the restored inline frame from its real cursor, not from the
        // position the backend remembered before entering.
        self.refit_with_keys(screen, keys).await
    }

    async fn show_secrets(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        self.show_secrets_with(screen, keys, TerminalProviderPanel::open)
            .await
    }

    async fn show_secrets_with<P: ProviderPanel>(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
        open: impl FnOnce(&mut dyn Screen) -> Result<P>,
    ) -> Result<()> {
        let Some(control) = self
            .opts
            .secrets
            .clone()
            .filter(|control| control.enabled())
        else {
            self.message = Some("no password manager is configured".into());
            return Ok(());
        };
        {
            let width = screen.width().max(1);
            let mut term = open(screen)?;
            let mut panel = secrets::Panel::default();
            let mut changes = control.subscribe();
            let mut pending: Option<tokio::task::JoinHandle<Result<()>>> = None;
            loop {
                let state = control.state();
                panel.sync(&state);
                term.draw(|frame| panel.draw(frame, &state))?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    _ = changes.changed() => continue,
                    result = async { pending.as_mut().unwrap().await }, if pending.is_some() => {
                        pending = None;
                        let outcome = match result {
                            Ok(res) => res,
                            Err(_) => Err(anyhow::anyhow!("secret action stopped")),
                        };
                        panel.action_finished(&outcome);
                        continue;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(1)), if !state.active_leases.is_empty() => continue,
                };
                let ev = match event {
                    Some(Ok(ev)) => ev,
                    Some(Err(_)) | None => break,
                };
                match ev {
                    TermEvent::Paste(text) => panel.paste(&text),
                    TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                        match panel.key(key, &state) {
                            secrets::PanelOutcome::Stay => {}
                            secrets::PanelOutcome::Close => break,
                            secrets::PanelOutcome::Unlock { vault, password } => {
                                if pending.is_none() {
                                    panel.busy = true;
                                    panel.notice = Some((format!("Unlocking {vault}…"), false));
                                    pending = Some(tokio::spawn(control.unlock(&vault, password)));
                                }
                            }
                            secrets::PanelOutcome::Lock(vault) => {
                                if pending.is_none() {
                                    panel.busy = true;
                                    panel.notice = Some((format!("Locking {vault}…"), false));
                                    pending = Some(tokio::spawn(control.lock(&vault)));
                                }
                            }
                            secrets::PanelOutcome::Sync(vault) => {
                                if pending.is_none() {
                                    panel.busy = true;
                                    panel.notice = Some((format!("Syncing {vault}…"), false));
                                    pending = Some(tokio::spawn(control.sync(&vault)));
                                }
                            }
                            secrets::PanelOutcome::Revoke(lease_id) => {
                                if pending.is_none() {
                                    panel.busy = true;
                                    panel.notice = Some((
                                        if lease_id.is_some() {
                                            "Revoking lease…".into()
                                        } else {
                                            "Revoking all leases…".into()
                                        },
                                        false,
                                    ));
                                    pending =
                                        Some(tokio::spawn(control.revoke(lease_id.as_deref())));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }

    async fn show_secret_requests(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<bool> {
        self.show_secret_requests_with(
            screen,
            keys,
            TerminalProviderPanel::open,
            Duration::from_millis(400),
        )
        .await
    }

    async fn show_secret_requests_with<P: ProviderPanel>(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
        open: impl FnOnce(&mut dyn Screen) -> Result<P>,
        arming_delay: Duration,
    ) -> Result<bool> {
        let Some(control) = self.opts.secrets.clone() else {
            return Ok(true);
        };
        if !secrets::any_pending(&control.state()) {
            return Ok(true);
        }
        let mut alive = true;
        {
            let width = screen.width().max(1);
            let mut panel = open(screen)?;
            if !keys.drain() {
                alive = false;
            } else {
                let mut prompt = secrets::RequestPrompt::default();
                let mut changes = control.subscribe();
                let mut pending: Option<tokio::task::JoinHandle<Result<()>>> = None;
                let mut pending_id: Option<String> = None;
                let mut self_resolved_id: Option<String> = None;
                let mut armed_at: Option<tokio::time::Instant> = None;
                loop {
                    let state = control.state();
                    let changed = prompt.sync_requests(
                        &state.pending_requests,
                        pending_id.as_deref(),
                        self_resolved_id.as_deref(),
                    );
                    if !prompt.is_withdrawn() && !secrets::any_pending(&state) && pending.is_none()
                    {
                        break;
                    }
                    if changed {
                        self_resolved_id = None;
                        armed_at = (!arming_delay.is_zero())
                            .then(|| tokio::time::Instant::now() + arming_delay);
                        prompt.armed = armed_at.is_none();
                    }
                    prompt.default_ttl_secs = state.default_ttl_secs;
                    panel.draw(|frame| prompt.draw(frame, &state.pending_requests))?;
                    if changed && !keys.drain() {
                        alive = false;
                        break;
                    }
                    let event = tokio::select! {
                        wake = self.panel_wake(keys, width) => match wake? {
                            PanelWake::Terminal(event) => event,
                            PanelWake::Turn => continue,
                        },
                        _ = async { tokio::time::sleep_until(armed_at.unwrap()).await }, if armed_at.is_some() => {
                            armed_at = None;
                            prompt.armed = true;
                            continue;
                        }
                        changed = changes.changed() => {
                            if changed.is_err()
                                && !prompt.is_withdrawn()
                                && !secrets::any_pending(&control.state())
                                && pending.is_none()
                            {
                                break;
                            }
                            continue;
                        }
                        result = async { pending.as_mut().unwrap().await }, if pending.is_some() => {
                            pending = None;
                            let completed_id = pending_id.take();
                            prompt.busy = false;
                            match result {
                                Ok(Ok(())) => {
                                    prompt.error = None;
                                    self_resolved_id = completed_id;
                                }
                                Ok(Err(error)) => prompt.error = Some(format!("{error:#}")),
                                Err(_) => prompt.error = Some("secret action interrupted".into()),
                            }
                            continue;
                        }
                    };
                    let ev = match event {
                        Some(Ok(ev)) => ev,
                        Some(Err(_)) | None => {
                            alive = false;
                            break;
                        }
                    };
                    match ev {
                        TermEvent::Paste(text) => prompt.paste(&text, &state.pending_requests),
                        TermEvent::Key(key) if key.kind == KeyEventKind::Press => {
                            match prompt.key(key, &state.pending_requests) {
                                secrets::PromptOutcome::Stay => {}
                                secrets::PromptOutcome::DismissWithdrawn => {
                                    prompt.clear_withdrawn();
                                    self_resolved_id = None;
                                    if !keys.drain() {
                                        alive = false;
                                        break;
                                    }
                                }
                                secrets::PromptOutcome::Resolve(decision) => {
                                    if pending.is_none() {
                                        prompt.busy = true;
                                        pending_id = Some(decision.request_id.clone());
                                        pending = Some(tokio::spawn(control.resolve(decision)));
                                    }
                                }
                                secrets::PromptOutcome::Unlock {
                                    request_id,
                                    vault,
                                    password,
                                } => {
                                    if pending.is_none() {
                                        prompt.busy = true;
                                        pending_id = Some(request_id);
                                        pending =
                                            Some(tokio::spawn(control.unlock(&vault, password)));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if alive && !keys.drain() {
                    alive = false;
                }
            }
        }
        self.refit_with_keys(screen, keys).await?;
        Ok(alive)
    }

    /// Skills are queried through the same native command registration as the
    /// plain frontend; no frontend reconstructs plugin records or reads files.
    async fn show_skills(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        let mut updates = self.commands.subscribe();
        {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut panel = skills::Panel::default();
            let mut refresh = true;
            loop {
                if refresh {
                    updates.borrow_and_update();
                    let table = match self.commands.prepare(":skills all") {
                        Ok(Some(output)) => match output.table.into_option() {
                            Some(table) => table,
                            None => bruh_proto::pb::CommandTableInfo {
                                title: "Skills".into(),
                                notice: output.message.unwrap_or_default(),
                                ..Default::default()
                            },
                        },
                        Ok(None) => bruh_proto::pb::CommandTableInfo {
                            title: "Skills".into(),
                            notice: "The skills plugin is disabled.".into(),
                            ..Default::default()
                        },
                        Err(error) => bruh_proto::pb::CommandTableInfo {
                            title: "Skills".into(),
                            notice: format!("Could not list skills: {error:#}"),
                            ..Default::default()
                        },
                    };
                    panel.sync(table);
                    refresh = false;
                }
                paint_panel(&mut term, |frame| panel.draw(frame))?;
                let event = tokio::select! {
                    wake = self.panel_wake(keys, width) => match wake? {
                        PanelWake::Terminal(event) => event,
                        PanelWake::Turn => continue,
                    },
                    changed = updates.changed() => {
                        if changed.is_err() { break; }
                        refresh = true;
                        continue;
                    }
                };
                match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => {
                        if panel.key(key) {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) | None => break,
                }
            }
        }
        self.refit_with_keys(screen, keys).await
    }

    /// Browsing is frontend-only. Select the conversation after leaving the
    /// alternate screen, joining it if open or requesting the host to switch.
    async fn pick_session(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        let Some(store) = self
            .opts
            .sessions
            .clone()
            .filter(|_| self.inbox.session_path().is_some())
        else {
            self.message = Some("session storage is disabled".into());
            return Ok(());
        };
        let snapshot = self.inbox.snapshot();
        let current = link::path(&snapshot.session_path);
        let selected = {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            type Load = Pin<Box<dyn Future<Output = Result<sessions::Pager>> + Send>>;
            let path = current.clone();
            // A name just given may be what creates the current session's
            // journal; list the catalog after it, not beside it.
            let written = self.name_saves.written();
            let mut loading: Option<Load> = Some(Box::pin(async move {
                written.await;
                sessions::Pager::new(store, path.as_deref()).await
            }));
            let mut pager: Option<sessions::Pager> = None;
            let mut pending_keys = VecDeque::new();
            // True from `/` until Escape, including while the catalog loads.
            let mut searching = false;
            loop {
                paint_panel(&mut term, |frame| {
                    if let Some(pager) = &pager {
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            .min(i64::MAX as u128) as i64;
                        pager.draw(frame, current.as_deref(), now_ms);
                    } else {
                        let area = panel::shell(
                            frame,
                            "Resume session",
                            "Loading sessions…",
                            panel::hints(&[("Esc/Ctrl-S", "close")]),
                        );
                        frame.render_widget(Paragraph::new("Loading sessions…"), area);
                    }
                })?;
                let event = if pager.is_some() && !pending_keys.is_empty() {
                    Some(Ok(TermEvent::Key(pending_keys.pop_front().unwrap())))
                } else {
                    tokio::select! {
                        wake = self.panel_wake(keys, width) => match wake? {
                            PanelWake::Terminal(event) => event,
                            PanelWake::Turn => continue,
                        },
                        result = async { loading.as_mut().unwrap().await }, if loading.is_some() => {
                            loading = None;
                            match result {
                                Ok(loaded) => pager = Some(loaded),
                                Err(error) => {
                                    self.message = Some(format!("session catalog: {error:#}"));
                                    break None;
                                }
                            }
                            continue;
                        }
                    }
                };
                let key = match event {
                    Some(Ok(TermEvent::Key(key))) if key.kind == KeyEventKind::Press => key,
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => break None,
                };
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if (ctrl && matches!(key.code, KeyCode::Char('c' | 's')))
                    || (!searching
                        && matches!(
                            key.code,
                            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h' | 'q')
                        ))
                {
                    break None;
                }
                let Some(mut page) = pager.take() else {
                    pending_keys.push_back(key);
                    continue;
                };
                if let Some(search) = page.search.as_mut() {
                    // A text-entry field: letters are literal, not navigation.
                    match key.code {
                        KeyCode::Enter => break search.selected().cloned(),
                        KeyCode::Esc => {
                            page.search = None;
                            searching = false;
                        }
                        KeyCode::Backspace => search.pop(),
                        KeyCode::Up => search.step(-1),
                        KeyCode::Down => search.step(1),
                        KeyCode::PageUp => search.step(-10),
                        KeyCode::PageDown => search.step(10),
                        KeyCode::Char(c) if !ctrl => search.push(c),
                        _ => {}
                    }
                    pager = Some(page);
                    continue;
                }
                if matches!(
                    key.code,
                    KeyCode::Enter | KeyCode::Right | KeyCode::Char('l')
                ) {
                    break page.selected().cloned();
                }
                if key.code == KeyCode::Char('/') {
                    searching = true;
                    loading = Some(Box::pin(async move {
                        page.start_search().await?;
                        Ok(page)
                    }));
                    continue;
                }
                if matches!(
                    key.code,
                    KeyCode::Up
                        | KeyCode::Down
                        | KeyCode::PageUp
                        | KeyCode::PageDown
                        | KeyCode::Char('j' | 'k' | 'r')
                ) {
                    let path = current.clone();
                    loading = Some(Box::pin(async move {
                        match key.code {
                            KeyCode::Up | KeyCode::Char('k') => page.up().await?,
                            KeyCode::Down | KeyCode::Char('j') => page.down().await?,
                            KeyCode::PageDown => page.next_page().await?,
                            KeyCode::PageUp => page.previous_page().await?,
                            _ => page.refresh(path.as_deref()).await?,
                        }
                        Ok(page)
                    }));
                } else {
                    pager = Some(page);
                }
            }
        };
        if let Some(session) = selected {
            self.select_session(
                snapshot.generation,
                std::path::PathBuf::from(session.path.unwrap_or_default()),
            );
        }
        self.refit_with_keys(screen, keys).await
    }

    fn select_session(&mut self, generation: u64, path: std::path::PathBuf) {
        self.abandon_fork_open();
        match self.inbox.select_session(generation, path) {
            link::Selected::Changed => {
                self.message =
                    Some("session changed while the panel was open; reopen it to select".into());
            }
            link::Selected::Done => {}
            link::Selected::Said(message) => self.message = Some(message),
        }
        self.dirty = true;
    }

    /// Open the picker and run it to a choice or a dismissal.
    ///
    /// Runs in the alternate screen with a **fullscreen** viewport, which is
    /// built from `backend.size()` — an ioctl. Leaving restores the inline
    /// primary screen underneath; `pick` then rebases it because that primary
    /// screen may have reflowed while it was hidden.
    async fn pick(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        self.pick_with(screen, keys, TerminalProviderPanel::open)
            .await
    }

    async fn pick_with<P: ProviderPanel>(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
        open: impl FnOnce(&mut dyn Screen) -> Result<P>,
    ) -> Result<()> {
        // The provider list is local, so the picker opens on the keystroke. The
        // catalogs are fetched underneath it and fill in as they land.
        let names = self
            .opts
            .providers
            .as_ref()
            .map(|providers| provider_names(&providers.list()))
            .unwrap_or_default();

        let snapshot = self.inbox.snapshot();
        let provider = snapshot
            .settings
            .as_option()
            .and_then(|settings| settings.provider.as_option())
            .map_or_else(|| self.status.provider.clone(), link::provider_id);
        let mut picker = picker::Picker::new(names.clone(), &provider);
        if picker.is_empty() {
            return Ok(());
        }

        let width = screen.width().max(1);
        let chosen = {
            let mut panel = open(screen)?;
            self.run_picker(&mut picker, &names, width, &mut panel, keys)
                .await?
        };
        if let Some((provider, model, effort)) = chosen {
            self.queue_panel_selection(
                snapshot.generation,
                link::action(ActionKind::Select(Box::new(pb::ActionSelect {
                    provider: pb::ProviderIdentity {
                        r#type: provider.kind.clone(),
                        name: provider.name.clone(),
                        ..Default::default()
                    }
                    .into(),
                    model,
                    effort,
                    ..Default::default()
                }))),
            );
        }
        self.refit_with_keys(screen, keys).await
    }

    /// The alternate-screen loop. Separated so the guard that restores the
    /// screen cannot be skipped by an early return.
    async fn run_picker(
        &mut self,
        picker: &mut picker::Picker,
        names: &[ProviderId],
        width: usize,
        panel: &mut impl ProviderPanel,
        keys: &mut Keys,
    ) -> Result<Option<(ProviderId, String, Option<String>)>> {
        let Some(providers) = self.opts.providers.clone() else {
            return Ok(None);
        };
        // Readiness is as last listed. List it again before choosing which
        // providers need catalogs or sign-in, without holding up picker input.
        let refresh = providers.refresh();
        tokio::pin!(refresh);
        let mut refreshing = true;
        let mut names = names.to_vec();
        let mut fetch = futures_util::stream::FuturesUnordered::new();

        let mut quota = quota::Pane::default();
        loop {
            panel.draw(|frame| {
                if quota.is_open() {
                    quota.draw(frame);
                } else {
                    view::picker_panel(frame, picker);
                }
            })?;

            let key = tokio::select! {
                // Bias to the keyboard: a catalog landing must never delay a
                // keystroke that is already waiting.
                biased;

                // Match the terminal event, not the key inside it. A `select!`
                // arm whose pattern fails is *disabled* for the rest of that
                // select, so filtering for `Key` here means one Resize or Paste
                // takes the keyboard away and `else` closes the picker under
                // the user.
                wake = self.panel_wake(keys, width) => match wake? {
                    PanelWake::Turn => continue,
                    PanelWake::Terminal(Some(Ok(TermEvent::Key(key)))) => key,
                    PanelWake::Terminal(Some(Ok(_))) => continue,
                    PanelWake::Terminal(Some(Err(_)) | None) => return Ok(None),
                },

                result = quota.next(), if quota.is_loading() => {
                    quota.accept(result);
                    continue;
                }

                // Local age/freshness advances while visible; never polls the source.
                _ = tokio::time::sleep(Duration::from_secs(1)), if quota.is_open() => continue,

                result = &mut refresh, if refreshing => {
                    refreshing = false;
                    match result {
                        // Load independent catalogs concurrently, so a held
                        // lookup never keeps the others on "loading…".
                        Ok(list) => {
                            // Instances the host's configuration added or
                            // removed since the picker opened.
                            let current = provider_names(&list);
                            if current != names {
                                picker.sync(current.clone());
                                names = current;
                            }
                            fetch.extend(names.iter().cloned().map(|name| {
                                let entry = listed(&list, &name).cloned();
                                load_catalog(providers.clone(), entry, name)
                            }))
                        }
                        Err(error) => {
                            for name in &names {
                                picker.set_unavailable(name, error.to_string());
                            }
                        }
                    }
                    continue;
                }

                result = fetch.next(), if !fetch.is_empty() => {
                    if let Some((name, catalog)) = result {
                        match catalog {
                            CatalogLoad::Ready(catalog, unavailable) => {
                                for choice in &catalog {
                                    self.inbox.observe_effort_options(pb::ObservedEffortOptions {
                                        provider: pb::ProviderIdentity {
                                            r#type: name.kind.clone(),
                                            name: name.name.clone(),
                                            ..Default::default()
                                        }
                                        .into(),
                                        model: choice.id.clone(),
                                        levels: choice.info.efforts.clone(),
                                        default_effort: choice.info.default_effort.clone(),
                                        ..Default::default()
                                    });
                                }
                                picker.set_catalog(&name, catalog, unavailable);
                            },
                            CatalogLoad::Login => picker.set_login(&name, None),
                            CatalogLoad::Unavailable(error) => {
                                picker.set_unavailable(&name, error)
                            }
                        }
                    }
                    continue;
                }

                else => return Ok(None),
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            if matches!(key.code, KeyCode::Char('c' | 'p'))
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                return Ok(None);
            }
            if quota.is_open() {
                if matches!(quota.key(key.code, &providers), quota::Outcome::ClosePicker) {
                    return Ok(None);
                }
                continue;
            }
            if key.code == KeyCode::Char('u') {
                if let Some((provider, _)) = picker.quota_focus() {
                    quota.open(&providers, provider);
                }
                continue;
            }
            match picker.key(key.code) {
                picker::Outcome::Stay => {}
                picker::Outcome::Close => return Ok(None),
                picker::Outcome::Pick {
                    provider,
                    model,
                    effort,
                } => return Ok(Some((provider, model, effort))),
                picker::Outcome::Login { provider } => {
                    picker.set_authenticating(&provider);
                    panel.draw(|frame| view::picker_panel(frame, picker))?;
                    match sign_in(panel, keys, &providers, &provider).await? {
                        Some(Ok(())) => {
                            picker.set_loading(&provider);
                            let entry = listed(&providers.list(), &provider).cloned();
                            fetch.push(load_catalog(providers.clone(), entry, provider));
                        }
                        Some(Err(error)) => picker.set_login(&provider, Some(error.to_string())),
                        None => picker.set_login(&provider, None),
                    }
                }
            }
        }
    }

    /// A request just failed. If that left the provider wanting a login this
    /// frontend can run — credentials revoked, say, by enrolling a security
    /// key — start it now rather than leaving the human to find Ctrl-P.
    async fn offer_sign_in(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        self.offer_sign_in_with(screen, keys, TerminalProviderPanel::open)
            .await
    }

    async fn offer_sign_in_with<P: ProviderPanel>(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
        open: impl FnOnce(&mut dyn Screen) -> Result<P>,
    ) -> Result<()> {
        let provider = self.status.provider.clone();
        let Some(providers) = self
            .opts
            .providers
            .clone()
            .filter(|providers| supports_login(&providers.list(), &provider))
        else {
            return Ok(());
        };
        let list = match providers.refresh().await {
            Ok(list) => list,
            Err(error) => {
                self.diagnostic(
                    Severity::Warning,
                    "login",
                    format!("could not check provider readiness: {error:#}"),
                );
                return self.draw_now(screen);
            }
        };
        if !needs_login(&list, &provider) {
            return Ok(());
        }
        let completed = {
            let mut panel = open(screen)?;
            sign_in(&mut panel, keys, &providers, &provider).await?
        };
        self.refit_with_keys(screen, keys).await?;
        let provider = provider.label();
        // A failed request leaves its prompt in history, so nothing is lost;
        // the next message resends it along with everything else.
        let line = match completed {
            Some(Ok(())) => view::note(&format!(
                "signed in to {provider}; the conversation is intact, send a message to continue"
            )),
            Some(Err(error)) => {
                self.diagnostic(
                    Severity::Error,
                    "login",
                    format!("sign-in to {provider} failed: {error:#}"),
                );
                return self.draw_now(screen);
            }
            None => view::note(&format!(
                "{provider} sign-in cancelled; Ctrl-P offers it again"
            )),
        };
        self.emit(vec![line]);
        self.draw_now(screen)
    }

    fn queue_panel_selection(&mut self, generation: u64, action: pb::ActionSpec) {
        if self.inbox.push_action_for(generation, action).is_none() {
            self.message =
                Some("session changed while the panel was open; reopen it to select".into());
        }
        self.dirty = true;
    }

    async fn open_panel(
        &mut self,
        action: Action,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        match action {
            Action::Pick => self.pick(screen, keys).await,
            Action::Sessions => self.pick_session(screen, keys).await,
            Action::Mcps => self.show_mcps(screen, keys).await,
            Action::Secrets => self.show_secrets(screen, keys).await,
            Action::Agents => self.show_agents(screen, keys).await,
            Action::Delivery => self.show_delivery(screen, keys).await,
            Action::Diagnostics => self.show_diagnostics(screen, keys).await,
            Action::Outputs => self.show_outputs(screen, keys).await,
            Action::Scripts => self.show_scripts(screen, keys).await,
            Action::Tasks => self.show_tasks(screen, keys).await,
            Action::Help => self.show_help(screen, keys).await,
            Action::Skills => self.show_skills(screen, keys).await,
            Action::Browser => self.show_browser(screen, keys).await,
            _ => unreachable!("only panel actions are dispatched here"),
        }
    }

    fn command(line: &str) -> Action {
        let command = line.strip_prefix(':').unwrap_or(line).trim();
        let (name, args) = command
            .split_once(char::is_whitespace)
            .map_or((command, None), |(name, args)| (name, Some(args.trim())));
        match (name, args) {
            ("", _) => Action::Redraw,
            ("help", None | Some("")) => Action::Help,
            ("compact", None | Some("")) => Action::Compact,
            ("redraw", None | Some("")) => Action::Rebuild,
            ("mcp" | "mcps", None | Some("")) => Action::Mcps,
            ("secrets", None | Some("")) => Action::Secrets,
            ("sessions", None | Some("")) => Action::Sessions,
            ("fork", None | Some("")) => Action::Fork,
            ("skills", None | Some("")) => Action::Skills,
            ("effort", None | Some("")) => Action::Effort(None),
            ("effort", Some(level)) => Action::Effort(Some(level.to_string())),
            ("name", None | Some("")) => Action::GenerateName,
            ("name", Some(name)) => Action::Name(Some(name.to_string())),
            ("cd", None | Some("")) => Action::Cd(None),
            ("cd", Some(dir)) => Action::Cd(Some(dir.to_string())),
            ("pwd", None | Some("")) => Action::Pwd,
            ("delivery", None | Some("")) => Action::Delivery,
            ("diagnostics", None | Some("")) => Action::Diagnostics,
            ("outputs", None | Some("")) => Action::Outputs,
            ("scripts", None | Some("")) => Action::Scripts,
            ("tasks", None | Some("")) => Action::Tasks,
            ("agents", None | Some("")) => Action::Agents,
            ("agent", Some(name)) if !name.is_empty() => Action::View(name.to_string()),
            ("root", None | Some("")) => Action::Root,
            ("browser", None | Some("")) => Action::Browser,
            ("browser-profile", None | Some("")) => Action::BrowserProfile(None),
            ("browser-profile", Some(name)) => Action::BrowserProfile(Some(name.to_string())),
            ("q" | "quit" | "exit", _) => Action::Quit,
            _ => Action::Message(format!("E492: Not an editor command: {command}")),
        }
    }

    fn command_names(&self) -> Vec<String> {
        COLON_COMMANDS
            .iter()
            .copied()
            .map(str::to_owned)
            .chain(
                self.commands
                    .names()
                    .into_iter()
                    .filter(|name| !COLON_COMMANDS.contains(&name.as_str())),
            )
            .collect()
    }

    fn complete_command(&mut self) {
        // Completion only owns the command name. Once arguments start, Tab must
        // not rewrite them, and completing from the middle of a name would move
        // text on the far side of the caret unexpectedly.
        if self.input.cursor() != self.input.text().len() {
            self.command_completion = None;
            return;
        }
        let Some(fragment) = self.input.text().strip_prefix(':') else {
            self.command_completion = None;
            return;
        };
        if fragment.chars().any(char::is_whitespace) {
            self.command_completion = None;
            return;
        }

        // A completion we put in the editor is the only text that continues a
        // cycle. If anything else changed the line, begin again from that text.
        let names = self.command_names();
        let continued = self.command_completion.as_ref().filter(|completion| {
            names
                .get(completion.selected)
                .is_some_and(|name| self.input.text() == format!(":{name}"))
        });
        let (prefix, after) = continued
            .map(|completion| (completion.prefix.clone(), Some(completion.selected)))
            .unwrap_or_else(|| (fragment.to_string(), None));
        let matches: Vec<usize> = names
            .iter()
            .enumerate()
            .filter_map(|(i, name)| name.starts_with(&prefix).then_some(i))
            .collect();
        let Some(selected) = after
            .and_then(|selected| {
                matches
                    .iter()
                    .position(|candidate| *candidate == selected)
                    .map(|at| matches[(at + 1) % matches.len()])
            })
            .or_else(|| matches.first().copied())
        else {
            self.command_completion = None;
            return;
        };

        self.input.clear();
        self.input.insert(':');
        self.input.insert_str(&names[selected]);
        self.command_completion = Some(CommandCompletion { prefix, selected });
    }

    /// The answer to the quit question: background, stop, or never mind.
    fn quit_choice(&mut self, key: KeyEvent) -> Action {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let choice = match key.code {
            KeyCode::Char(c) if !ctrl => c.to_ascii_lowercase(),
            KeyCode::Char('c') => 'c',
            KeyCode::Esc => 'c',
            _ => return Action::Message(QUIT_PROMPT.into()),
        };
        match choice {
            'b' => {
                self.quit_prompt = false;
                Action::QuitBackground
            }
            's' => {
                self.quit_prompt = false;
                Action::QuitStop
            }
            'c' => {
                self.quit_prompt = false;
                Action::Message("not quitting".into())
            }
            _ => Action::Message(QUIT_PROMPT.into()),
        }
    }

    fn key(&mut self, key: KeyEvent) -> Action {
        if self.quit_prompt {
            return self.quit_choice(key);
        }
        // As in Vim, command feedback survives until the next key and then gets
        // out of the way of whatever the user is doing.
        self.message = None;
        if key.code != KeyCode::Tab {
            self.command_completion = None;
        }
        let command = input::is_command(self.input.text());
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Shift-Enter is the one everyone reaches for, and the one a terminal
        // is least likely to send: without the keyboard-enhancement protocol
        // it is indistinguishable from Enter on the wire. Alt-Enter and Ctrl-J
        // are the fallbacks that survive a plain terminal, and Ctrl-J is
        // literally what the key sends, so it costs nothing to accept.
        let newline = key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c') if ctrl => {
                // Clear a draft, or request exit when empty. The activity driver
                // repairs an interrupted tool exchange before exiting.
                if self.input.is_empty() {
                    return Action::Quit;
                }
                self.input.clear();
            }
            KeyCode::Char('d') if ctrl && self.input.is_empty() => return Action::Quit,
            KeyCode::Char('l') if ctrl => return Action::Rebuild,
            KeyCode::Char('p') if ctrl => return Action::Pick,
            KeyCode::Char('k') if ctrl => return Action::Skills,
            KeyCode::Char('s') if ctrl => return Action::Sessions,
            KeyCode::Char('f') if ctrl => return Action::Fork,
            KeyCode::Char('o') if ctrl => return Action::Scripts,
            KeyCode::Char('m') if ctrl => return Action::Mcps,
            KeyCode::Char('t') if ctrl => return Action::Agents,
            KeyCode::Char('w') if ctrl => return Action::Diagnostics,
            KeyCode::Char('r') if ctrl => return Action::Outputs,
            KeyCode::Char('b') if ctrl => return Action::Tasks,
            KeyCode::Char('n') if ctrl => return Action::Browser,
            KeyCode::BackTab => return Action::CycleEffort,
            KeyCode::Tab if command => self.complete_command(),
            KeyCode::Char('u') if ctrl => self.input.kill_to_start(),
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('j') if ctrl && !command => self.input.newline(),
            // What Ctrl-H always meant to a terminal; it opened the computers
            // panel until that went (RFC 0037).
            KeyCode::Char('h') if ctrl => self.input.backspace(),
            KeyCode::Char(c) => self.input.insert(c),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            // History only at the edges of the buffer, which is where there is
            // no line to move to. Anywhere else Up means "the line above", and
            // losing a half-written paragraph to a history recall is not a
            // mistake anyone makes twice quietly.
            KeyCode::Up => {
                if !self.input.up() {
                    self.input.history_prev();
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    self.input.history_next();
                }
            }
            KeyCode::Enter if newline && !command => self.input.newline(),
            // Typed in another agent's view: that agent's input, as the
            // prompt is the root's.
            KeyCode::Enter if !command && self.viewing.is_some() => {
                if let Some(line) = self.input.submit() {
                    return Action::Tell(line);
                }
            }
            KeyCode::Enter => {
                if let Some(line) = self.input.submit() {
                    return if command {
                        if line.trim() == ":skills" {
                            return Action::Skills;
                        }
                        match self.commands.prepare(&line) {
                            Ok(Some(output)) => Action::Message(output.message.unwrap_or_default()),
                            Ok(None) => Self::command(&line),
                            Err(error) => {
                                self.keep_draft(&line);
                                Action::Message(format!("{error:#}"))
                            }
                        }
                    } else {
                        Action::Submit(line)
                    };
                }
            }
            KeyCode::Esc if command => self.input.clear(),
            KeyCode::Esc if self.viewing.is_some() => return Action::Root,
            _ => {}
        }
        Action::Redraw
    }

    /// A key while dictating, or Ctrl-Space to start (`docs/specs/speech.md`).
    fn dictation_key(&mut self, key: KeyEvent) {
        self.message = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(dictating) = &mut self.dictation else {
            if input::is_command(self.input.text()) {
                self.message = Some("dictation fills the prompt, not the command line".into());
                return;
            }
            let Some(engine) = &self.opts.speech else {
                self.message = Some("dictation is not available in this terminal".into());
                return;
            };
            match dictation::Dictating::start(engine.as_ref(), &self.input) {
                Ok(dictating) => self.dictation = Some(dictating),
                Err(error) => self.message = Some(format!("dictation: {error}")),
            }
            return;
        };
        match key.code {
            KeyCode::Char('c') if ctrl => {
                if let Some(mut dictating) = self.dictation.take() {
                    dictating.splice.remove(&mut self.input);
                }
            }
            KeyCode::Char(' ') if ctrl => dictating.stop(),
            KeyCode::Esc => dictating.stop(),
            KeyCode::Enter => {
                dictating.send = true;
                dictating.stop();
            }
            _ => {}
        }
    }

    /// Apply what the dictation reports. A key to process, when Enter was
    /// pressed while listening and the final text is now in.
    fn dictation_news(&mut self, news: Option<dictation::News>) -> Option<TermEvent> {
        let dictating = self.dictation.as_mut()?;
        match news {
            Some(dictation::News::Speech(bruh_speech::Event::Text(text))) => {
                dictating
                    .splice
                    .show(&mut self.input, &text.committed, &text.tentative);
                None
            }
            Some(dictation::News::Speech(bruh_speech::Event::Done(text))) => {
                dictating.splice.show(&mut self.input, &text, "");
                let send = dictating.send;
                self.dictation = None;
                send.then(|| TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)))
            }
            Some(
                dictation::News::Speech(bruh_speech::Event::Failed(error))
                | dictation::News::Recorder(error),
            ) => {
                self.dictation = None;
                self.message = Some(format!("dictation: {error}"));
                None
            }
            None => {
                self.dictation = None;
                None
            }
        }
    }

    /// Text arriving as a paste rather than as keystrokes.
    ///
    /// Bracketed paste exists so this can be told apart from typing. Replayed
    /// as keys, a pasted paragraph submits at its first newline and the rest is
    /// gone — the classic way to lose most of what someone pasted.
    fn paste(&mut self, text: &str) {
        self.message = None;
        self.command_completion = None;
        self.input.insert_str(&input::normalize_newlines(text));
        self.dirty = true;
    }

    fn start_turn_work(&mut self) {
        self.reset_turn_work();
        self.turn_started = Some(Instant::now());
    }

    fn reset_turn_work(&mut self) {
        self.turn_started = None;
        self.turn_cost = pb::Cost::default();
        self.turn_base = self.cost.clone();
        self.turn_tools = 0;
        self.turn_failed = None;
    }

    fn finish_turn_work(&mut self, label: &str) -> Result<()> {
        if let Some(started) = self.turn_started.take() {
            let footer =
                view::turn_footer(label, &self.turn_cost, self.turn_tools, started.elapsed());
            self.emit_bruh(vec![footer]);
        }
        self.conversation.break_section();
        Ok(())
    }

    /// The session moved: everything that shows where it is follows, and the
    /// transcript says where it went and what it loaded there.
    fn moved(&mut self, moved: &pb::DirectoryOutcome) {
        let home = self.places.home.clone();
        let cwd = std::path::PathBuf::from(&moved.cwd);
        self.pwd = view::pwd(&cwd, home.as_deref());
        self.places.cwd = Some(cwd);
        self.tool_transcript.set_places(self.places.clone());
        let mut lines = vec![view::note(&format!("directory  {}", self.pwd))];
        let context_files: Vec<std::path::PathBuf> =
            moved.context_files.iter().map(Into::into).collect();
        lines.extend(view::context_files(&context_files, home.as_deref()));
        self.emit(lines);
        self.message = Some(format!("cd {}", self.pwd));
        self.previous_dir = Some(moved.previous.clone().into());
    }

    fn selected(&mut self, selection: &pb::SelectionOutcome) {
        let settings = selection.settings.as_option();
        if let Some(id) = settings.and_then(|settings| settings.provider.as_option()) {
            self.status.provider = link::provider_id(id);
        }
        self.status.model = settings.map(|s| s.model.clone()).unwrap_or_default();
        self.status.effort = settings
            .and_then(|settings| settings.effort.clone())
            .or_else(|| selection.default_effort.clone())
            .unwrap_or_else(|| "default".into());
        self.status.window = selection.context_window;
    }

    /// Fold core's `ev` as the host publishes it for the root: tests script
    /// the conversation in core's events and the terminal reads the
    /// protocol's changes the host's own projection makes of them.
    #[cfg(test)]
    fn event(&mut self, ev: Event, screen: &mut dyn Screen) -> Result<()> {
        self.fold_event(ev, screen.width().max(1))
    }

    #[cfg(test)]
    fn fold_event(&mut self, ev: Event, width: usize) -> Result<()> {
        let projection = self
            .projection
            .get_or_insert_with(|| bruh_web::Projection::new(agents::ROOT));
        for news in tests::news(projection, ev) {
            self.root_news(news, width)?;
        }
        Ok(())
    }

    /// Fold one change to the root into the UI's state: status, cost, and
    /// rows queued for scrollback. Paints nothing, so it runs the same
    /// whatever owns the screen; the next frame shows the result.
    fn fold(&mut self, change: Change, width: usize) -> Result<()> {
        // The agent can finish in the same poll that queues its final events.
        // Drain task news here too, before those events start another message.
        self.fold_task_backlog(width)?;
        match change {
            // Drawn from the queue's current snapshot.
            Change::Delivery(_) => {}
            Change::Status(status) => self.root_status(&status, width)?,
            Change::Delta(delta) => match delta.kind.as_known() {
                Some(pb::delta::Kind::KIND_REASONING) => {
                    if self.opts.show_reasoning {
                        self.fold_reasoning(width, &delta.text)?;
                    }
                }
                _ => self.fold_text(width, &delta.text)?,
            },
            Change::Entry(entry) => self.root_settled(*entry, width)?,
            Change::Notice(notice) => self.root_notice(*notice)?,
            Change::Progress(progress) => {
                let (completed, total) = (progress.completed as usize, progress.total as usize);
                self.progress = (completed < total).then(|| {
                    format!(
                        "{} · Esc to cancel",
                        fmt::progress(&progress.purpose, completed, total)
                    )
                });
            }
            Change::NestedCall(call) => {
                let finished = call
                    .finished
                    .then(|| (call.is_error, call.elapsed_ns.map(Duration::from_nanos)));
                self.tool_transcript.nested(
                    &call.id,
                    call.index as usize,
                    call.name,
                    call.args,
                    finished,
                );
            }
            Change::TurnEnded(ended) => return self.turn_ended(*ended, width),
        }
        // Marked, not painted. The caller decides when a frame is due, because
        // only it knows whether more events are already waiting.
        self.dirty = true;
        Ok(())
    }

    /// A settled entry of the root's transcript.
    fn root_settled(&mut self, item: pb::Entry, width: usize) -> Result<()> {
        // Sealed by the retry notice already: replay keeps it, live output
        // does not draw it again.
        if item.failed_attempt.unwrap_or(false) {
            return Ok(());
        }
        if let Some(entry::Kind::ToolResult(result)) = &item.kind {
            // A repair for a call that never returned is the turn's end's
            // to show, not a completion.
            if result.synthetic.is_some() {
                return Ok(());
            }
            self.tools.0 += 1;
            self.conversation.break_section();
            let lines = self
                .tool_transcript
                .push(&item, &self.palette.borrow().markdown.syntax);
            self.emit_bruh(lines);
            return Ok(());
        }
        // Whatever streamed is already in scrollback, line by line. Only
        // the unfinished tail is still live, so finish it — reprinting
        // the item would duplicate everything above it.
        self.flush_streaming()?;
        // Asked per kind, because this item is one of a batch and the
        // others have their own answer. A call is drawn when the root's
        // status says it started; its entry is not a repaint.
        let shown_live = matches!(item.kind, Some(entry::Kind::ToolCall(_)));
        if !shown_live && self.drawn.needs_print(&item) {
            if entry::is_human_input(&item) {
                if self.turn_cost.steps > 0 || self.turn_tools > 0 {
                    self.finish_turn_work("continued")?;
                }
                self.start_turn_work();
            }
            self.emit_item(width, &item);
        }
        Ok(())
    }

    /// The root's status, whole: what changed since the last one is what
    /// the terminal shows (a step's usage, new settings, an action's end,
    /// the phase, a call starting).
    fn root_status(&mut self, status: &pb::AgentStatus, width: usize) -> Result<()> {
        // The session's cost is the host's, which sums every step: this
        // turn's is what it added since the turn began.
        if let Some(cost) = status.cost.as_option()
            && *cost != self.cost
        {
            self.cost = cost.clone();
            self.turn_cost = tokens::since(&self.cost, &self.turn_base);
            self.status.set_cost(&self.cost);
        }
        if let Some(usage) = status.last_step_usage.as_option() {
            let (elapsed, ttft) = tokens::timing(usage);
            if usage.auxiliary {
                if self.turn_started.is_none() {
                    self.emit(vec![view::note(&format!(
                        "auxiliary: {}",
                        tokens::step(usage, elapsed, ttft)
                    ))]);
                }
            } else {
                // Whatever is still live belongs above this line, not below it.
                self.flush_streaming()?;
                // This ends the round trip and the item batch is already
                // past, so the streamed-flags belong to it and stop here.
                self.drawn.finish_response();
                self.attempt_output = false;
                // It also arrives just before this round trip's tools run, so
                // the batch counter starts here rather than accumulating across
                // a turn.
                self.tools = (0, 0);
                self.flush_batch()?;
                self.context_known = true;
                // Timing belongs to this request, not the aggregate footer:
                // neither TTFT nor generation speed can be recovered from Cost.
                self.emit_bruh(vec![view::step_usage(usage, elapsed, ttft)]);
                // Task news that waited for the streamed text lands before
                // the calls this step starts, as it did between events.
                self.fold_task_backlog(width)?;
            }
        }
        if let Some(id) = status.provider.as_option() {
            let effort = (!status.effort.is_empty()).then(|| status.effort.clone());
            let next = (link::provider_id(id), status.model.clone(), effort);
            if self.seen.settings.as_ref() != Some(&next) {
                self.seen.settings = Some(next.clone());
                let (provider, model, effort) = next;
                self.status.provider = provider.clone();
                self.status.model = model.clone();
                self.status.effort = effort.clone().unwrap_or_else(|| "default".into());
                self.selection_saves.push(bruh_core::action::Settings {
                    provider,
                    model,
                    effort,
                });
            }
        }
        if let Some(finished) = status.action_finished.as_option() {
            self.action_finished(finished, width)?;
        }
        let phase = view::phase(status.phase.as_known());
        if phase != self.seen.phase {
            self.seen.phase = phase;
            if phase == pb::Phase::AwaitingProvider && self.turn_started.is_none() {
                // Runtime input can wake a provider without a new human
                // message. Local commands alone must not open a work footer.
                self.start_turn_work();
            }
            self.status.phase = phase;
            if phase == pb::Phase::Idle {
                self.progress = None;
            }
        }
        match status
            .activity
            .as_option()
            .and_then(|call| Some((call.id.as_deref().filter(|id| !id.is_empty())?, call)))
        {
            Some((id, call)) if self.seen.activity.as_deref() != Some(id) => {
                self.seen.activity = Some(id.to_owned());
                // Set, not incremented: every call in a batch carries the same
                // total, so the status bar knows the denominator from the first
                // one rather than counting up to it.
                self.tools.1 = call.of.unwrap_or(1).max(1) as usize;
                self.turn_tools += 1;
                self.flush_streaming()?;
                self.conversation.break_section();
                // A pending tool already has a shaded live block, even before
                // the durable projector has any result rows to append.
                self.conversation.start_bruh(&self.palette.borrow());
                let item = pb::Entry {
                    kind: Some(entry::Kind::ToolCall(Box::new(pb::ToolCall {
                        id: id.to_owned(),
                        name: call.tool.clone(),
                        args: call.args.clone(),
                        ..Default::default()
                    }))),
                    ..Default::default()
                };
                let lines = self
                    .tool_transcript
                    .push(&item, &self.palette.borrow().markdown.syntax);
                self.emit_bruh(lines);
            }
            None => self.seen.activity = None,
            _ => {}
        }
        Ok(())
    }

    /// A queued action finished: what it did, said where the human looks.
    fn action_finished(&mut self, finished: &pb::ActionFinishedUpdate, width: usize) -> Result<()> {
        use pb::__buffa::oneof::action_finished_update::Result as Finished;
        let (Some(action), Some(result)) = (
            finished
                .action
                .as_option()
                .and_then(|pending| pending.action.as_option()),
            finished.result.as_ref(),
        ) else {
            return Ok(());
        };
        self.progress = None;
        match result {
            Finished::Effort(effort) => {
                self.status.effort = effort
                    .settings
                    .as_option()
                    .and_then(|settings| settings.effort.clone())
                    .or_else(|| effort.default_effort.clone())
                    .unwrap_or_else(|| "default".into());
                self.message = Some(if effort.changed {
                    format!("effort: {} — cache is cold", self.status.effort)
                } else if effort.levels.is_empty() {
                    format!("{} has no selectable effort", self.status.model)
                } else {
                    format!(
                        "effort: {} — available: {}",
                        self.status.effort,
                        effort.levels.join(", ")
                    )
                });
            }
            Finished::Selection(selection) => {
                self.selected(selection);
                self.message = Some(format!(
                    "switched to {}/{} · effort {} — cache is cold",
                    self.status.provider.label(),
                    self.status.model,
                    self.status.effort
                ));
            }
            Finished::Directory(moved) => self.moved(moved),
            Finished::Name(name) => {
                let name = (!name.is_empty()).then(|| name.clone());
                let inspect = matches!(action.kind, Some(ActionKind::InspectName(_)));
                self.message = Some(match (&name, inspect) {
                    (Some(name), true) => format!("session name: {name}"),
                    (Some(name), false) => format!("session named: {name}"),
                    (None, true) => "session is unnamed".into(),
                    (None, false) => "session name cleared".into(),
                });
                self.session_name = name;
            }
            Finished::Compact(compact) => {
                let message = if compact.compacted {
                    for item in &compact.introduced {
                        self.emit_item(width, item);
                    }
                    format!(
                        "compacted history: {} items → {}",
                        compact.before, compact.after
                    )
                } else {
                    "nothing old enough to compact".into()
                };
                self.emit(vec![view::note(&format!(
                    "{message} in {}",
                    fmt::duration(Duration::from_millis(finished.elapsed_ms))
                ))]);
                self.message = None;
            }
            Finished::Error(error) => {
                // The user asked for this; a refusal only in the
                // diagnostics badge looks like nothing happened.
                let summary = error.lines().next().unwrap_or_default();
                self.message = Some(match &action.kind {
                    Some(ActionKind::Resume(path)) => {
                        format!("can't resume {}: {summary}", display_path(Path::new(path)))
                    }
                    _ => summary.to_string(),
                });
                self.diagnostic(Severity::Error, "command", error.clone());
            }
        }
        Ok(())
    }

    /// Something the root's host tells the human that is not part of the
    /// transcript.
    fn root_notice(&mut self, notice: pb::Notice) -> Result<()> {
        if let Some(retry) = notice.retry.as_option() {
            if retry.reset_output {
                self.retry_boundary()?;
            }
            self.diagnostic(
                Severity::Warning,
                "provider",
                fmt::retry(
                    retry.attempt,
                    retry.max_retries,
                    Duration::from_millis(retry.delay_ms),
                    &retry.error,
                ),
            );
            return Ok(());
        }
        if let Some(stop) = notice.stop_evaluated.as_option() {
            self.flush_streaming()?;
            self.flush_batch()?;
            self.emit(view::stop_evaluated(
                &stop.source,
                stop.outcome.as_known(),
                &stop.message,
            ));
            return Ok(());
        }
        if notice.repaired.unwrap_or(false) {
            self.diagnostic(
                Severity::Warning,
                "history",
                format!("repaired history: {}", notice.text),
            );
            return Ok(());
        }
        if notice.core_error {
            return self.root_error(notice.text);
        }
        let (source, message) = match notice.source.filter(|source| !source.is_empty()) {
            Some(source) => {
                let message = notice
                    .text
                    .strip_prefix(&format!("{source}: "))
                    .unwrap_or(&notice.text)
                    .to_string();
                (source, message)
            }
            None => ("daemon".to_string(), notice.text),
        };
        if source == "provider_retry" {
            self.retry_boundary()?;
        }
        if source == "startup" {
            let snapshot = self.inbox.snapshot();
            if let Some(settings) = snapshot.settings.as_option() {
                self.status.effort = settings
                    .effort
                    .clone()
                    .or_else(|| self.metadata.default_effort(&snapshot).map(str::to_owned))
                    .unwrap_or_else(|| "default".into());
            }
        }
        // A session switch that failed, chosen here or run by the
        // host: said where the human looks.
        if source == "session" || source == "switch" {
            self.message = Some(message.lines().next().unwrap_or_default().to_string());
            self.diagnostic(Severity::Error, source, message);
        } else if source == link::CONNECTION {
            self.message = Some(message.lines().next().unwrap_or_default().to_string());
            self.diagnostic(Severity::Warning, source, message);
        } else if source == "command" {
            self.flush_streaming()?;
            self.flush_batch()?;
            self.emit(vec![view::note(&format!("{source}: {message}"))]);
        } else if source == "startup" {
            self.diagnostic(Severity::Warning, source, message);
        } else {
            self.diagnostic(Severity::Info, source, message);
        }
        Ok(())
    }

    /// The root failed: the turn's first error goes on its footer, all of
    /// it to the diagnostics.
    fn root_error(&mut self, error: String) -> Result<()> {
        if self.turn_failed.is_none() {
            let line = error.lines().next().unwrap_or_default();
            self.turn_failed = Some(view::clip_columns(line, 400));
        }
        self.progress = None;
        self.flush_streaming()?;
        self.flush_batch()?;
        self.diagnostic(Severity::Error, "root", error);
        Ok(())
    }

    /// Paint if the frame budget has elapsed and there is anything to show.
    fn draw_if_due(&mut self, screen: &mut dyn Screen, now: Instant) -> Result<()> {
        if self.dirty && now.saturating_duration_since(self.painted) >= FRAME {
            self.draw(screen)?;
        }
        Ok(())
    }

    /// Paint now, whatever the budget says. For the end of a turn and for
    /// anything a keystroke caused.
    fn draw_now(&mut self, screen: &mut dyn Screen) -> Result<()> {
        self.draw(screen)
    }

    /// Close calls that will never produce a result.
    ///
    /// Anything left here can no longer answer, so close it visibly rather than
    /// losing it.
    fn flush_batch(&mut self) -> Result<()> {
        let calls = self.tool_transcript.finish();
        for call in calls {
            self.emit_bruh(vec![call, view::note("  ⎿ (no result)")]);
        }
        Ok(())
    }

    /// Queue finished output. The next frame offers it together with the
    /// replacement live tail; processing an event never paints an old snapshot.
    fn emit(&mut self, lines: Vec<impl Into<OutputRow>>) {
        let lines = lines.into_iter().map(Into::into).collect::<Vec<_>>();
        self.transcript.lines(&lines);
        self.emit_rows(lines);
    }

    fn emit_bruh(&mut self, lines: Vec<impl Into<OutputRow>>) {
        let lines = self.conversation.bruh_lines(lines, &self.palette.borrow());
        self.emit(lines);
    }

    fn emit_item(&mut self, width: usize, item: &pb::Entry) {
        let palette = self.palette.borrow().clone();
        let before = self.conversation.clone();
        let lines = self
            .conversation
            .item_lines(item, self.opts.show_reasoning, width, &palette);
        if !lines.is_empty() {
            self.transcript
                .item(item, self.opts.show_reasoning, palette, before);
        }
        self.emit_rows(lines);
    }

    fn emit_history(
        &mut self,
        width: usize,
        items: &[pb::Entry],
        human_turns: usize,
        earlier: Option<link::Earlier>,
    ) {
        let (pending, entries) = (self.pending.len(), self.transcript.len());
        self.await_earlier(earlier, items, human_turns);
        self.project_bounded(width, items, human_turns, false);
        // The ledger keeps all of it; the terminal gets the newest entries.
        let limit = self.opts.scrollback.borrow().items;
        let start = transcript::tail_start(self.transcript.len(), entries, limit);
        if start > entries {
            self.pending.truncate(pending);
            let mut rows = transcript::omitted(self.transcript.hidden(entries..start));
            rows.extend(self.transcript.render_from(width, start));
            self.emit_rows(rows);
        }
    }

    /// Keep a place in the ledger for history before `items` that is still
    /// on its way, and wait for it.
    fn await_earlier(
        &mut self,
        earlier: Option<link::Earlier>,
        items: &[pb::Entry],
        human_turns: usize,
    ) {
        let Some(earlier) = earlier.filter(|earlier| earlier.count > 0) else {
            return;
        };
        let later = items
            .iter()
            .filter(|item| entry::is_human_input(item))
            .count();
        self.transcript
            .loading(earlier.count, human_turns.saturating_sub(later));
        self.emit_rows(transcript::loading_note(earlier.count, false));
        self.earlier = Some(earlier.items);
    }

    /// The history that was loading arrived, or will not.
    fn earlier_loaded(
        &mut self,
        loaded: Result<Vec<pb::Entry>, tokio::sync::oneshot::error::RecvError>,
    ) {
        self.earlier = None;
        let Ok(items) = loaded else {
            self.transcript.not_loaded();
            return;
        };
        let placed = self.transcript.loaded(
            items,
            self.opts.show_reasoning,
            self.palette.borrow().clone(),
            self.places.clone(),
        );
        // Every entry was asked for: it can only be shown by writing it all again.
        if placed && self.opts.scrollback.borrow().items == 0 {
            self.rebuild_requested = true;
            self.full_rebuild = true;
        }
    }

    /// Project restored history into the ledger, laying out only what a
    /// bounded write can show. A long conversation is mostly history nobody
    /// scrolls back to, and laying it out — Markdown, highlighted commands,
    /// diffs — is most of what restoring it costs. The rest is kept as one
    /// deferred entry, laid out only if a write reaches back that far.
    ///
    /// `live` projects into the terminal's own tool projector, as a remote
    /// recovery does: calls still running stay there for their results.
    fn project_bounded(
        &mut self,
        width: usize,
        items: &[pb::Entry],
        human_turns: usize,
        live: bool,
    ) {
        let limit = self.opts.scrollback.borrow().items;
        let (pending, entries) = (self.pending.len(), self.transcript.len());
        let outputs = self.tool_transcript.outputs.len();
        let cuts = if limit == 0 {
            Vec::new()
        } else {
            transcript::cuts(items)
        };
        // Items, not entries: a call alone adds none. Started generously and
        // widened until the newest `limit` entries are all laid out.
        let mut take = limit.saturating_mul(4).max(64);
        loop {
            let want = items.len().saturating_sub(take);
            let cut = match cuts.partition_point(|&cut| cut <= want) {
                0 => 0,
                at => cuts[at - 1],
            };
            let (earlier, later) = items.split_at(cut);
            if !earlier.is_empty() {
                let turns = later
                    .iter()
                    .filter(|item| entry::is_human_input(item))
                    .count();
                self.transcript.deferred(
                    earlier.to_vec(),
                    human_turns.saturating_sub(turns),
                    self.opts.show_reasoning,
                    self.palette.borrow().clone(),
                    self.places.clone(),
                );
            }
            self.project_history(width, later, human_turns, live);
            // The deferred entry and at least `limit` after it.
            if cut == 0 || self.transcript.len() - entries > limit {
                return;
            }
            self.transcript.truncate(entries);
            self.pending.truncate(pending);
            self.tool_transcript.outputs.truncate(outputs);
            take = take.saturating_mul(4);
        }
    }

    fn project_history(
        &mut self,
        width: usize,
        items: &[pb::Entry],
        human_turns: usize,
        live: bool,
    ) {
        self.conversation.seed(items, human_turns);
        if live {
            // A retried projection starts its calls afresh; outputs are kept.
            let outputs = std::mem::take(&mut self.tool_transcript.outputs);
            self.tool_transcript = view::ToolTranscript::new(self.places.clone());
            self.tool_transcript.outputs = outputs;
            for item in items {
                if entry::is_tool(item) {
                    self.conversation.break_section();
                    let lines = self
                        .tool_transcript
                        .push(item, &self.palette.borrow().markdown.syntax);
                    self.emit_bruh(lines);
                } else {
                    self.emit_item(width, item);
                }
            }
            self.conversation.break_section();
            return;
        }
        let mut tools = view::ToolTranscript::new(self.places.clone());
        for item in items {
            if entry::is_tool(item) {
                self.conversation.break_section();
                let lines = tools.push(item, &self.palette.borrow().markdown.syntax);
                self.emit_bruh(lines);
            } else {
                self.emit_item(width, item);
            }
        }
        self.emit_bruh(tools.finish());
        self.tool_transcript.outputs.extend(tools.outputs);
        self.conversation.break_section();
    }

    /// Physical layout already represented by source in the display ledger.
    fn emit_rows(&mut self, lines: Vec<impl Into<OutputRow>>) {
        if !lines.is_empty() {
            self.pending.extend(lines);
            self.dirty = true;
        }
    }

    /// Take a delta of prose, and push whatever it made permanent into
    /// scrollback.
    ///
    /// Scrollback grows and never rewrites what is already there; the live
    /// region holds the block still being written. A *line* is not the unit
    /// here, a Markdown block is: `Title` becomes a heading when `===` arrives
    /// under it, a list becomes loose when a blank line appears inside it. So
    /// the rows that leave here are the ones `bruh_md` will vouch for, and the
    /// rest stay live where they can still be redrawn.
    #[cfg(test)]
    fn stream(&mut self, screen: &mut dyn Screen, delta: &str) -> Result<()> {
        self.fold_text(screen.width().max(1), delta)
    }

    fn fold_text(&mut self, width: usize, delta: &str) -> Result<()> {
        self.attempt_output |= !delta.trim().is_empty();
        // Reasoning renders differently, so a switch ends that block first.
        if !self.streaming.is_empty() {
            self.flush_reasoning()?;
        }
        self.drawn.mark(false);
        let palette = self.markdown_palette();
        if !delta.trim().is_empty() {
            let heading = self.conversation.assistant_heading(&self.palette.borrow());
            self.emit(heading);
        }
        let id = *self
            .md
            .get_or_insert_with(|| self.transcript.start_md(width));
        let doc = self.transcript.doc_mut(id);
        doc.set_width(width);
        let from = doc.checkpoint();
        let background = self.conversation.bruh_background(&self.palette.borrow());
        let rows = doc
            .push(delta)
            .into_iter()
            .map(|row| view::background(view::md_line_with_palette(row, &palette), background))
            .collect();
        self.transcript.markdown(id, from, palette, background);
        self.emit_rows(rows);
        Ok(())
    }

    /// Take a delta of reasoning, which is dim text and not Markdown.
    #[cfg(test)]
    fn stream_reasoning(&mut self, screen: &mut dyn Screen, delta: &str) -> Result<()> {
        self.fold_reasoning(screen.width().max(1), delta)
    }

    fn fold_reasoning(&mut self, width: usize, delta: &str) -> Result<()> {
        self.attempt_output |= !delta.trim().is_empty();
        let mut heading = if delta.trim().is_empty() {
            Vec::new()
        } else {
            self.conversation.assistant_heading(&self.palette.borrow())
        };
        let started = self.drawn.started(true);
        if !started {
            // Prose and reasoning do not share a block.
            self.flush_md()?;
            heading.push(Line::default().into());
        }
        if !heading.is_empty() {
            self.emit_bruh(heading);
        }
        self.drawn.mark(true);
        self.streaming.push_str(delta);

        while let Some(nl) = self.streaming.find('\n') {
            let line: String = self.streaming.drain(..=nl).collect();
            self.emit_streamed(&line)?;
        }

        // Models write paragraphs without newlines. Wrap them into scrollback as
        // they pass the terminal width instead of hoarding a line nobody can see.
        while self.streaming.width() > width {
            let at = view::wrap_point(&self.streaming, width);
            let line: String = self.streaming.drain(..at).collect();
            self.emit_streamed(&line)?;
        }
        Ok(())
    }

    fn emit_streamed(&mut self, text: &str) -> Result<()> {
        let background = self.bruh_background();
        self.transcript.reasoning(text, background);
        self.emit_rows(vec![view::background(
            view::assistant_line(text.trim_end(), true),
            background,
        )]);
        Ok(())
    }

    /// Seal a failed attempt's display without admitting it to item history.
    fn retry_boundary(&mut self) -> Result<()> {
        self.flush_streaming()?;
        self.drawn.finish_response();
        if std::mem::take(&mut self.attempt_output) {
            self.emit_bruh(vec![view::note(
                "  provider attempt failed · partial output above",
            )]);
            self.conversation.break_section();
        }
        Ok(())
    }

    /// Move anything still live into scrollback.
    ///
    /// Normally the finished `Item` does this. A turn that errored or was
    /// interrupted has no item, and the text would otherwise vanish on the next
    /// redraw.
    fn flush_streaming(&mut self) -> Result<()> {
        self.flush_md()?;
        self.flush_reasoning()
    }

    /// Close the open Markdown block. What is left is rendered exactly — the
    /// live region's optimistic guesses never reach the transcript.
    fn flush_md(&mut self) -> Result<()> {
        let Some(id) = self.md.take() else {
            return Ok(());
        };
        let palette = self.markdown_palette();
        let doc = self.transcript.doc_mut(id);
        let from = doc.checkpoint();
        let background = self.conversation.bruh_background(&self.palette.borrow());
        let rows: Vec<OutputRow> = doc
            .finish()
            .into_iter()
            .map(|row| view::background(view::md_line_with_palette(row, &palette), background))
            .collect();
        self.transcript.markdown(id, from, palette, background);
        self.emit_rows(rows);
        Ok(())
    }

    fn flush_reasoning(&mut self) -> Result<()> {
        let tail = std::mem::take(&mut self.streaming);
        if tail.trim().is_empty() {
            return Ok(());
        }
        self.emit_streamed(tail.trim_end())
    }

    /// The live region's top: the block still being written.
    ///
    /// Bounded by `budget`, and when it does not fit, the *end* is what shows —
    /// that is where the writing is happening. Nothing is lost by cropping it:
    /// every row goes to scrollback in full when the block closes.
    ///
    /// An uncommitted table header is the exception: keep it above its live
    /// rows and mark any gap. Once the first body row completes, the header
    /// and completed rows stream into scrollback instead.
    fn head_rows(&self, budget: usize) -> Vec<OutputRow> {
        if budget == 0 {
            return Vec::new();
        }
        let background = self.bruh_background();
        let Some(doc) = self
            .md
            .map(|id| self.transcript.doc(id))
            .filter(|doc| !doc.is_empty())
        else {
            return if self.streaming.is_empty() {
                Vec::new()
            } else {
                vec![view::background(
                    view::assistant_line(&self.streaming, true),
                    background,
                )]
            };
        };
        let rows = doc.tail_rows();
        if rows.is_empty() {
            return Vec::new();
        }
        let palette = self.markdown_palette();
        let line = |row: &bruh_md::Row| {
            view::background(
                view::md_line_with_palette(row.clone(), &palette),
                background,
            )
        };
        if rows.len() <= budget {
            return rows.iter().map(line).collect();
        }
        // The marker costs a row of its own, so it only earns its place if
        // there are rows left to show under it.
        let sticky = doc
            .tail_sticky()
            .min(rows.len())
            .min(budget.saturating_sub(2));
        if sticky == 0 {
            return rows[rows.len() - budget..].iter().map(line).collect();
        }
        let mut out: Vec<_> = rows[..sticky].iter().map(line).collect();
        let hidden = rows.len() - budget + 1;
        out.push(view::background(
            view::note(&format!("… {hidden} more rows")),
            background,
        ));
        out.extend(rows[rows.len() - (budget - sticky - 1)..].iter().map(line));
        out
    }

    /// The whole live region, and where the caret goes in it.
    ///
    /// Top to bottom: what is being written or run, anything queued behind the
    /// current turn, the prompt, the Powerline status bar, then Vim's
    /// command/message line. A leading `:` moves input to that last row until the
    /// command is submitted or dismissed.
    ///
    /// `budget` is the whole region's allowance and is honoured absolutely:
    /// there is no input, and no number of queued messages, that makes this
    /// return more rows than it was given. Overrun it and the viewport is a
    /// different size from the thing being drawn into it, which is a corrupt
    /// screen rather than an untidy one.
    ///
    /// `floor` is rows the region already has and is not giving back yet. A
    /// spinner that stops, or a paragraph that closes, would otherwise shrink
    /// the region on its own — and a shrink cannot be undone by the terminal:
    /// it leaves a blank band under the command line until something is written
    /// above the region to push it back down. So the rows a turn has claimed
    /// are held as blanks above the prompt, and given back in `emit`, where the
    /// lines being appended take them in the same breath. See `shrink`.
    fn live_rows(&self, width: usize, budget: usize, floor: usize) -> (Vec<OutputRow>, (u16, u16)) {
        let budget = budget.max(BASE_LIVE);
        let extra = budget - BASE_LIVE;
        // The open block gets the spare rows first, up to its own ceiling, and
        // never enough to leave the prompt and status bar without theirs.
        // Another agent on screen: its banner instead of the root's open
        // block, and its running calls instead of the root's.
        let mut rows = match self.view_banner(width) {
            Some(banner) if extra > 0 => vec![banner.into()],
            Some(_) => Vec::new(),
            None => self.head_rows(HEAD_MAX.min(extra)),
        };

        // Calls that have started but not ended belong in the replaceable live
        // region. Once a result arrives the spinner disappears and the settled
        // request/result pair is appended to native scrollback with its final
        // icon. This is the same lifecycle distinction oh-my-pi makes without
        // giving up bruh's append-only transcript.
        let frame = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as usize
            / SPINNER_FRAME.as_millis() as usize;
        let background = self.bruh_background();
        let calling = match &self.viewing {
            Some(viewing) => viewing.tools.calling(),
            None => self.tool_transcript.calling(),
        };
        let room = if calling {
            RUNNING_SCRIPT_MAX
        } else {
            RUNNING_TOOL_MAX
        }
        .min(extra.saturating_sub(rows.len()));
        let running = match &self.viewing {
            Some(viewing) => viewing.tools.pending_lines_within(frame, width, room),
            None => self
                .tool_transcript
                .pending_lines_within(frame, width, room),
        };
        let running_total = running.len();
        let running_block = running_total
            .min(if calling {
                RUNNING_SCRIPT_MAX
            } else {
                RUNNING_TOOL_MAX
            })
            .min(extra.saturating_sub(rows.len()));
        if calling && running_block >= 3 && running_total > running_block {
            // Cropped from the middle: the heading, then the latest calls.
            let tail = running_block - 2;
            let skipped = running_total - 1 - tail;
            let mut running = running.into_iter();
            if let Some(heading) = running.next() {
                rows.push(view::background(heading, background));
            }
            rows.push(view::background(
                view::note(&format!("  … {skipped} more rows")),
                background,
            ));
            rows.extend(
                running
                    .skip(skipped)
                    .map(|line| view::background(line, background)),
            );
        } else if running_block > 0 {
            let shown = if running_total > running_block {
                running_block - 1
            } else {
                running_block
            };
            rows.extend(
                running
                    .into_iter()
                    .take(shown)
                    .map(|line| view::background(line, background)),
            );
            if shown < running_total {
                rows.push(view::background(
                    view::note(&format!(
                        "  … {} more tool activity rows",
                        running_total - shown
                    )),
                    background,
                ));
            }
        }

        // Agents working alongside: one row each for what they are doing now,
        // never entering scrollback.
        if let Some(agents) = &self.opts.agents {
            let strip = agents::strip(&agents.entries(), frame, &self.places, width);
            let total = strip.len();
            let room = extra.saturating_sub(rows.len()).min(AGENT_STRIP_MAX);
            if total > 0 && room > 0 {
                let shown = if total > room { room - 1 } else { total };
                rows.extend(
                    strip
                        .into_iter()
                        .take(shown)
                        .map(|line| view::background(line, background)),
                );
                if shown < total {
                    rows.push(view::background(
                        view::note(&format!(
                            "  … {} more agents running · Ctrl-T",
                            total - shown
                        )),
                        background,
                    ));
                }
            }
        }

        // Rows beyond the three that are always there — one edit row, the
        // status bar, and its command/message row — are shared between live
        // tools, the queue, and a prompt that wraps. Bounded transient rows are
        // served before the unbounded prompt.
        let delivery = self.delivery_snapshot();
        if let Some(input) = delivery.inputs.iter().find(|input| {
            delivery::queued(input)
                || input.state.as_known()
                    == Some(bruh_proto::pb::delivery_input::State::STATE_ACCEPTED)
        }) && rows.len() < extra
        {
            rows.push(
                view::note(&view::clip(
                    &format!("  input #{} · {} · :delivery", input.id, input.status),
                    width,
                ))
                .into(),
            );
        }
        let spare = extra.saturating_sub(rows.len());
        let queued: Vec<String> = self
            .inbox
            .snapshot()
            .pending
            .into_iter()
            .filter_map(|item| match item.kind? {
                link::PendingKind::Message(text) => Some(text),
                link::PendingKind::Action(pending) => {
                    let label = match pending.action.as_option()?.kind.as_ref()? {
                        ActionKind::Compact(_) if pending.running => {
                            return Some("compacting… (Esc to cancel)".into());
                        }
                        ActionKind::Compact(_) => "compact".into(),
                        ActionKind::Effort(level) if !level.is_empty() => format!("effort {level}"),
                        ActionKind::Effort(_) => "show effort".into(),
                        ActionKind::CycleEffort(_) => "cycle effort".into(),
                        ActionKind::Name(name) if !name.is_empty() => format!("name {name}"),
                        ActionKind::Name(_) => "clear name".into(),
                        ActionKind::GenerateName(_) if pending.running => {
                            return Some("naming session… (Esc to cancel)".into());
                        }
                        ActionKind::GenerateName(_) => "name session".into(),
                        ActionKind::InspectName(_) => "show name".into(),
                        ActionKind::Select(select) => {
                            let id = select.provider.as_option()?;
                            format!(
                                "model {}/{} · effort {}",
                                link::provider_id(id).label(),
                                select.model,
                                select.effort.as_deref().unwrap_or("default")
                            )
                        }
                        ActionKind::Resume(path) => {
                            format!("resume {}", display_path(Path::new(path)))
                        }
                        ActionKind::ChangeDirectory(path) => {
                            format!("cd {}", display_path(Path::new(path)))
                        }
                    };
                    Some(format!(
                        "{label} ({})",
                        if pending.running { "running" } else { "queued" }
                    ))
                }
            })
            .collect();
        let want = queued.len().min(QUEUE_MAX);
        // A row saying how many did not fit costs one of the rows they would
        // have taken, so it never asks for more than it saves.
        let block = if queued.len() > want { want + 1 } else { want };
        let block = block.min(spare);
        if block > 0 {
            let shown = if block < queued.len() {
                block - 1
            } else {
                block
            };
            let palette = self.palette.borrow().agents.clone();
            for msg in queued.iter().take(shown) {
                rows.push(
                    match agents::header(msg) {
                        // Another agent's message waiting for the next step: who
                        // sent it, in their colour, and what it says.
                        Some(header) => view::queued_from(
                            header.from,
                            header.request,
                            header.reply,
                            header.body,
                            width,
                            &palette,
                        ),
                        None => view::queued(msg, width),
                    }
                    .into(),
                );
            }
            if shown < queued.len() {
                rows.push(view::queued_more(queued.len() - shown).into());
            }
        }

        // Rows the region is holding rather than giving back. Blank, and above
        // the prompt, so that what is left of the activity block stays where it
        // was drawn and the prompt, the status bar and the command line do not
        // move.
        let floor = floor.min(budget);
        let command = input::is_command(self.input.text());
        if command {
            // The chat prompt is the editor's buffer while `:` owns the command
            // line. Keep its row so entering command mode does not move the bar.
            // This editor is always one row, followed by the bar and command
            // line, so account for those three before padding to the floor.
            while rows.len() + 3 < floor {
                rows.push(Line::default().into());
            }
            rows.push(Line::default().into());
            rows.push(self.status_line(width).into());
            let command_row = rows.len() as u16;
            rows.push(view::command_line(Some(self.input.text()), None).into());
            let col = view::display_input(&self.input.text()[..self.input.cursor()])
                .width()
                .min(width.saturating_sub(1)) as u16;
            return (rows, (col, command_row));
        }

        // Whatever is left, less the status and command/message lines, and never
        // less than the one row the caret has to sit on.
        let room = budget.saturating_sub(rows.len() + 2).clamp(1, PROMPT_MAX);
        let (prompt, (col, row)) = view::prompt_rows_dim(
            self.input.text(),
            self.input.cursor(),
            width,
            room,
            self.dictation.as_ref().and_then(|d| d.splice.dim()),
        );
        // Unlike the command editor, this prompt may already occupy several
        // rows. Pad only what the complete prompt leaves below the floor. Using
        // the one-row minimum here made every draw after Shift-Enter claim one
        // more row, rebuild and clear the viewport, and visibly flicker on each
        // following keystroke until the region hit its maximum height.
        let held = floor.saturating_sub(rows.len() + prompt.len() + 2);
        rows.extend(std::iter::repeat_n(OutputRow::default(), held));
        let caret = (col, rows.len() as u16 + row);
        rows.extend(prompt.into_iter().map(OutputRow::from));
        rows.push(self.status_line(width).into());
        let switching = self.switch_banner(Instant::now());
        let dictating = self.dictation.as_ref().map(|d| d.status());
        let said = switching
            .as_deref()
            .or(dictating.as_deref())
            .or(self.progress.as_deref())
            .or(self.message.as_deref());
        rows.push(match self.connection_line().filter(|_| said.is_none()) {
            Some(line) => line.into(),
            None => view::command_line(None, said).into(),
        });
        (rows, caret)
    }

    fn bruh_background(&self) -> Option<[u8; 3]> {
        self.conversation.bruh_background(&self.palette.borrow())
    }

    fn markdown_palette(&self) -> MarkdownPalette {
        self.palette.borrow().markdown.clone()
    }

    /// The remote computer `agent` is attached to, as the connection
    /// reports it.
    pub(crate) fn attached_computer(&self, agent: &str) -> Option<bruh_proto::pb::ExecutionTarget> {
        self.opts
            .agents
            .as_ref()?
            .entry(agent)?
            .execution
            .into_option()
    }

    fn status_line(&self, width: usize) -> Line<'static> {
        let palette = self.palette.borrow();
        // The root's calls run where it is attached, not in the session's
        // directory, once that is another computer.
        let here = self.attached_computer(agents::ROOT).map_or_else(
            || self.pwd.clone(),
            |computer| computers::location(&computer),
        );
        let location = self
            .session_name
            .as_ref()
            .map(|name| format!("{name} · {here}"));
        let mut status = self.status.clone();
        let snapshot = self.inbox.snapshot();
        if let Some(desired) = snapshot.desired.as_option()
            && let Some(settings) = desired.settings.as_option()
            && let Some(id) = settings.provider.as_option()
        {
            let provider = link::provider_id(id);
            if status.provider != provider || status.model != settings.model {
                // The old model's capacity does not describe the desired model.
                status.window = None;
            }
            status.provider = provider;
            status.model = settings.model.clone();
            status.effort = desired
                .effort_label
                .clone()
                .unwrap_or_else(|| "effort selection".into());
            if desired.model_pending {
                status.model.push_str(" (pending)");
            }
            if desired.effort_pending {
                status.effort.push_str(" (pending)");
            }
        }
        let badge = self.diagnostics.badge(width, &palette);
        let bar_width = width.saturating_sub(badge.as_ref().map_or(0, Span::width));
        let mut line = view::status_with_context(
            &status,
            view::Activity {
                tasks: self.tasks.tally(),
                tools: self.tools,
                plugins: self.commands.statuses(),
                agents: self.opts.agents.as_ref().map_or_else(Vec::new, |agents| {
                    agents::status_spans(
                        &agents.entries(),
                        agents::spinner_frame(),
                        width / 3,
                        &palette.agents,
                    )
                }),
            },
            location.as_deref().unwrap_or(&here),
            bar_width,
            &palette,
            self.context_known,
            self.offline(),
        );
        if let Some(badge) = badge {
            line = view::clip_line(line, bar_width);
            line.spans.push(badge);
        }
        line
    }

    /// After the terminal itself changed shape.
    ///
    /// Both dimensions matter: the width decides where the prompt wraps and so
    /// how many rows it needs, and the height decides how many it may have. So
    /// the size is worked out again from scratch rather than kept.
    fn refit(&mut self, screen: &mut dyn Screen) -> Result<()> {
        // A replacement projection (a session switch) is drawn here, not in
        // `draw`: its name goes in the title as it goes in the status bar.
        screen.set_title(self.session_name.as_deref())?;
        // The live tail and replay must share the same source frontier, not a
        // physical row count from the old geometry.
        let width = screen.width().max(1);
        if let Some(id) = self.md {
            self.transcript.doc_mut(id).set_width(width);
        }
        // Nothing to hold: the region is about to be placed from scratch.
        let max_height = screen.max_height();
        let (rows, cursor) = self.live_rows(width, max_height, 0);
        let policy = *self.opts.scrollback.borrow();
        // Only the width decides wrapping. A height change, such as a phone's
        // keyboard opening, keeps every row valid: refit the frame in place
        // rather than resending the ledger.
        if self.rebuild_requested
            || (policy.rebuild && screen.needs_replay() && screen.rewrap_needed())
        {
            let limit = if self.full_rebuild { 0 } else { policy.items };
            let history = match &mut self.viewing {
                Some(viewing) => viewing.transcript.render_tail(width, limit),
                None => self.transcript.render_tail(width, limit),
            };
            // A large ledger takes time to lay out. Even a same-size bounce
            // during that work must restart the quiet gate before any reset.
            if !screen.rebase_ready() {
                return Ok(());
            }
            if screen.rebuild(width, max_height, history, rows, cursor)? {
                *self.shown_pending() = frame::Pending::default();
                self.rebuild_requested = false;
                self.full_rebuild = false;
                self.dirty = false;
                self.painted = Instant::now();
            }
            return Ok(());
        }
        let _atomic = screen.begin_update();
        screen.rebase(rows.len())?;
        if let Some(warning) = screen.take_warning() {
            self.diagnostic(Severity::Warning, "terminal", warning);
        }
        self.draw(screen)
    }

    /// Refit while the owned reader is paused. Refitting in place needs a cursor
    /// report; a rebuild establishes a fresh origin without querying.
    async fn refit_with_keys(&mut self, screen: &mut dyn Screen, keys: &mut Keys) -> Result<()> {
        if (!screen.needs_rebase() && !self.rebuild_requested) || !screen.rebase_ready() {
            return Ok(());
        }
        self.inbox.frame_boundary();
        keys.pause().await;
        // The reader's acknowledgement is an async boundary: a new resize may
        // have restarted the quiet period while we waited for it.
        let result = if screen.rebase_ready() {
            self.refit(screen)
        } else {
            Ok(())
        };
        keys.resume();
        result
    }

    fn draw(&mut self, screen: &mut dyn Screen) -> Result<()> {
        screen.set_title(self.session_name.as_deref())?;
        self.painted = Instant::now();
        loop {
            let width = screen.width().max(1);
            if let Some(id) = self.md {
                self.transcript.doc_mut(id).set_width(width);
            }
            let mut offer = self.shown_pending().offer(width);
            // The live origin stays put. Shrinking is paid for only by the
            // history in this offer; all other surplus rows remain held above
            // the prompt. Transient editor growth cannot retire extra content.
            let floor = screen.height().saturating_sub(offer.rows.len());
            let (live, cursor) = if let Some(picker) = &self.picker {
                (
                    view::picker(picker).into_iter().map(Into::into).collect(),
                    None,
                )
            } else {
                let (rows, caret) = self.live_rows(width, screen.max_height(), floor);
                (rows, Some(caret))
            };
            let accepted = screen.present(Frame {
                width,
                history: std::mem::take(&mut offer.rows),
                live,
                cursor,
            })?;
            if accepted.history {
                self.shown_pending().accept(offer);
            }
            self.dirty = !accepted.live || !self.shown_pending().is_empty();
            if !accepted.history || !accepted.live || self.shown_pending().is_empty() {
                if accepted.live {
                    self.inbox.frame_boundary();
                    kit::first_frame();
                }
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::Item;
    use bruh_core::item::Usage;
    use bruh_core::state::Phase;
    use ratatui::style::Modifier;

    /// Items as the protocol carries them, through the host's own conversion.
    pub(crate) fn entries(items: &[Item]) -> Vec<pb::Entry> {
        items
            .iter()
            .map(bruh_web::proto_conv::item_to_entry)
            .collect()
    }

    pub(crate) fn entry(item: &Item) -> pb::Entry {
        bruh_web::proto_conv::item_to_entry(item)
    }

    /// The cost of these main requests, as the host sends it.
    pub(crate) fn cost_of(usages: &[Usage]) -> pb::Cost {
        let mut cost = bruh_core::Cost::default();
        for usage in usages {
            cost.record(*usage);
        }
        bruh_web::cost_to_proto(&cost)
    }

    /// What the root's news says of core's `ev`: the changes the host's own
    /// projection publishes for it, or the title or switch progress the
    /// host sends beside them.
    pub(crate) fn news(projection: &mut bruh_web::Projection, ev: Event) -> Vec<link::News> {
        match ev {
            Event::SessionNameChanged {
                path,
                generation,
                revision,
                name,
            } => vec![link::News::Title {
                path,
                generation,
                title: pb::Title {
                    title: name.unwrap_or_default(),
                    revision,
                    ..Default::default()
                },
            }],
            Event::SessionSwitch(progress) => vec![link::News::Switch(switch(progress))],
            ev => projection
                .fold(&ev)
                .into_iter()
                .map(link::News::Root)
                .collect(),
        }
    }

    /// The root's news as a test writes it: core's events through the
    /// host's own projection, in order, and the rest as the host sends it.
    /// `remote` is the connection's side of the root: the terminal's stops.
    pub(crate) struct Script {
        pub remote: link::Elsewhere,
        projection: bruh_web::Projection,
    }

    impl Script {
        pub fn event(&mut self, ev: Event) {
            for news in news(&mut self.projection, ev) {
                self.send(news);
            }
        }

        pub fn send(&self, news: link::News) {
            self.remote.news.send(news).unwrap();
        }
    }

    /// A root handle whose news the test scripts.
    pub(crate) fn scripted() -> (link::Root, Script) {
        let (root, remote) = link::Root::elsewhere();
        (
            root,
            Script {
                remote,
                projection: bruh_web::Projection::new(agents::ROOT),
            },
        )
    }

    /// What a connection gives the terminal to show a conversation: `items`
    /// settled, its root idle on `provider` and `model`, its queue `inbox`.
    pub(crate) fn link_start(
        items: &[Item],
        provider: ProviderId,
        model: &str,
        inbox: Arc<dyn link::Queue>,
    ) -> link::Start {
        let items = entries(items);
        link::Start {
            human_turns: items
                .iter()
                .filter(|item| entry::is_human_input(item))
                .count(),
            items,
            provider,
            model: model.into(),
            effort: None,
            cwd: std::env::temp_dir(),
            home: None,
            session_path: inbox.session_path(),
            context_files: Vec::new(),
            cost: pb::Cost::default(),
            status: pb::AgentStatus {
                phase: pb::Phase::Idle.into(),
                ..Default::default()
            },
            context_measured: false,
            inbox,
            commands: Arc::new(link::FixedCommands::default()),
            tasks: Arc::new(link::NoTasks::default()),
            task_news: tokio::sync::mpsc::unbounded_channel().1,
            recoveries: None,
            connection: None,
            daemon: None,
            earlier: None,
        }
    }

    /// A turn's end, as the host sends it.
    pub(crate) fn ended(
        error: Option<String>,
        interrupted: Option<Vec<Item>>,
        phase: Phase,
        cost: pb::Cost,
    ) -> pb::TurnEnded {
        use pb::turn_ended::Reason;
        pb::TurnEnded {
            reason: if interrupted.is_some() {
                Reason::REASON_STOPPED
            } else if error.is_some() {
                Reason::REASON_FAILED
            } else {
                Reason::REASON_COMPLETE
            }
            .into(),
            error: error.unwrap_or_default(),
            phase: Some(
                match phase {
                    Phase::Idle => pb::Phase::Idle,
                    Phase::AwaitingProvider => pb::Phase::AwaitingProvider,
                    Phase::RunningTools => pb::Phase::RunningTools,
                    Phase::CheckingStop => pb::Phase::CheckingStop,
                }
                .into(),
            ),
            cost: cost.into(),
            interrupted: interrupted.as_deref().map(entries).unwrap_or_default(),
            ..Default::default()
        }
    }

    /// The root's news of a turn's end.
    pub(crate) fn ended_news(
        error: Option<String>,
        interrupted: Option<Vec<Item>>,
        phase: Phase,
        cost: pb::Cost,
    ) -> link::News {
        link::News::Root(Change::TurnEnded(Box::new(ended(
            error,
            interrupted,
            phase,
            cost,
        ))))
    }

    /// A host-run switch's progress, as `Watch` carries it.
    pub(crate) fn switch(
        progress: Option<bruh_core::switching::SwitchProgress>,
    ) -> pb::SessionSwitch {
        use bruh_core::switching::SwitchPhase;
        use pb::SessionSwitchState as State;
        let Some(progress) = progress else {
            return pb::SessionSwitch {
                state: State::SESSION_SWITCH_STATE_SWITCHED.into(),
                ..Default::default()
            };
        };
        pb::SessionSwitch {
            state: match progress.phase {
                SwitchPhase::Preparing => State::SESSION_SWITCH_STATE_PREPARING,
                SwitchPhase::Closing => State::SESSION_SWITCH_STATE_CLOSING,
                SwitchPhase::Switched => State::SESSION_SWITCH_STATE_SWITCHED,
                SwitchPhase::Failed => State::SESSION_SWITCH_STATE_FAILED,
            }
            .into(),
            target_conversation_id: progress.target_id,
            target_label: progress.target_label,
            remaining_ms: progress.remaining_ms,
            total_ms: progress.total_ms,
            processes: progress.processes as u32,
            active_agents: progress.active_agents as u32,
            error: progress.error.unwrap_or_default(),
            ..Default::default()
        }
    }

    mod attached_connection;
    mod automatic_names;
    pub(crate) mod fake;
    mod hyperlinks;
    mod local_providers;
    pub(crate) use local_providers::LocalProviders;
    mod local_sessions;
    pub(crate) use local_sessions::LocalSessions;
    mod provider_dispatch;
    mod restored_history;
    mod terminal_loss;
    mod terminal_rules;

    /// A `Screen` that remembers instead of drawing.
    ///
    /// The whole point of the trait: the event pipeline runs here exactly as it
    /// does against a terminal, and what it produced can be asserted on.
    #[derive(Default)]
    pub(super) struct Recorder {
        /// Every line ever appended, in order. Scrollback is append-only, so
        /// this is the complete transcript.
        scrollback: Vec<String>,
        /// The same rows with their styles spelled out. Markdown that lost all
        /// its colour reads identically in `scrollback`, so the styles need
        /// somewhere a test can see them.
        styled: Vec<String>,
        /// Overwritten on every redraw, like the real live region.
        live_rows: Vec<String>,
        live_styled: Vec<String>,
        width: usize,
        /// Rows the region has been given. Starts where the real one does.
        height: usize,
        /// Everything asked of the screen, in order.
        ///
        /// Rows the region gives back become a blank band under the command
        /// line — the terminal cannot scroll the conversation back down to
        /// close it — so *when* a resize happens relative to the lines being
        /// appended is the whole difference between a region that stays put and
        /// one that walks up and down the screen. That ordering is invisible in
        /// a final screenshot, so it is recorded here.
        ops: Vec<Op>,
        reject_rebuild: bool,
        reject_history: bool,
        reject_live: bool,
        /// Every live region presented, for a test that watches while the
        /// main loop runs.
        frames: Option<Arc<std::sync::Mutex<Vec<Vec<String>>>>>,
    }

    /// One thing the live region was asked to do.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Op {
        /// Resized to this many rows.
        Height(usize),
        /// Repainted, this many rows.
        Live(usize),
        /// This many lines appended above the region, which pushes it back down
        /// the screen by as many rows as it had given up.
        Scrollback(usize),
    }

    impl Recorder {
        pub(super) fn new(width: usize) -> Self {
            Recorder {
                width,
                height: BASE_LIVE,
                ..Default::default()
            }
        }

        pub(super) fn text(&self) -> String {
            self.scrollback.join("\n")
        }

        /// The live region above the prompt: the block still being written.
        fn head(&self) -> Vec<String> {
            let at = self
                .live_rows
                .iter()
                .position(|r| r.starts_with('>'))
                .unwrap_or(self.live_rows.len());
            self.live_rows[..at].to_vec()
        }

        /// The last thing the live region is showing, which is where the model
        /// is currently writing.
        fn tail(&self) -> String {
            self.head()
                .into_iter()
                .rev()
                .find(|r| !r.trim().is_empty())
                .unwrap_or_default()
        }

        /// The status line: directly above the command/message row.
        fn status(&self) -> String {
            self.live_rows
                .iter()
                .rev()
                .nth(1)
                .cloned()
                .unwrap_or_default()
        }

        fn count(&self, needle: &str) -> usize {
            self.text().matches(needle).count()
        }

        /// Shrinks the screen cannot pay for.
        ///
        /// A shrink is free only when the lines that take the freed rows are
        /// inserted next: `Scrollback` above the region pushes it back down to
        /// the bottom of the screen. A shrink with a repaint after it and no
        /// insertion — or one the insertion is too small to cover — leaves a
        /// band of black under the command line and the status bar sitting
        /// somewhere it was not a frame ago.
        fn unpaid_shrinks(&self) -> Vec<String> {
            let mut out = Vec::new();
            let mut height = BASE_LIVE;
            for (i, op) in self.ops.iter().enumerate() {
                let Op::Height(now) = *op else { continue };
                let given_back = height.saturating_sub(now);
                height = now;
                if given_back == 0 {
                    continue;
                }
                // Repaints in between are fine: they are the region drawing
                // itself at its new size. Another resize, or the end of the
                // recording, is not.
                let paid = self.ops[i + 1..]
                    .iter()
                    .find_map(|op| match op {
                        Op::Live(_) => None,
                        Op::Scrollback(n) => Some(*n >= given_back),
                        Op::Height(_) => Some(false),
                    })
                    .unwrap_or(false);
                if !paid {
                    out.push(format!(
                        "op {i}: gave back {given_back} row(s) with nothing to take them"
                    ));
                }
            }
            out
        }

        /// The op log, for a failure message that can be read.
        fn trace(&self) -> String {
            self.ops
                .iter()
                .enumerate()
                .map(|(i, op)| format!("{i:>3}  {op:?}"))
                .collect::<Vec<_>>()
                .join("\n")
        }

        /// The transcript with its styles, one row per line.
        fn styles(&self) -> String {
            self.styled.join("\n")
        }

        /// The live region above the prompt, with its styles.
        fn head_styles(&self) -> Vec<String> {
            let at = self
                .live_rows
                .iter()
                .position(|r| r.starts_with('>'))
                .unwrap_or(self.live_rows.len());
            self.live_styled[..at].to_vec()
        }
    }

    fn flatten(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    /// One line with its styles, in `bruh_md::sketch`'s notation, so a test can
    /// assert on weight and colour without reaching into ratatui's types.
    fn sketch(line: &Line<'_>) -> String {
        let mut out = String::new();
        for span in &line.spans {
            // A `Line` can carry a style of its own, which the terminal merges
            // into every span. A sketch that ignored it would report dim
            // reasoning as plain text.
            let style = line.style.patch(span.style);
            let mut open = 0;
            for (flag, tag) in [
                (Modifier::BOLD, "b"),
                (Modifier::ITALIC, "i"),
                (Modifier::DIM, "d"),
                (Modifier::CROSSED_OUT, "s"),
                (Modifier::UNDERLINED, "u"),
            ] {
                if style.add_modifier.contains(flag) {
                    out.push('[');
                    out.push_str(tag);
                    out.push(' ');
                    open += 1;
                }
            }
            if let Some(color) = style.fg {
                out.push_str(&format!("[c:{color:?} "));
                open += 1;
            }
            out.push_str(span.content.as_ref());
            for _ in 0..open {
                out.push(']');
            }
        }
        out
    }

    impl Screen for Recorder {
        fn rebuild(
            &mut self,
            width: usize,
            _max_height: usize,
            history: Vec<OutputRow>,
            live: Vec<OutputRow>,
            cursor: (u16, u16),
        ) -> Result<bool> {
            if self.reject_rebuild || self.reject_history || self.reject_live {
                return Ok(false);
            }
            self.scrollback.clear();
            self.styled.clear();
            self.height = live.len();
            let accepted = self.present(Frame {
                width,
                history,
                live,
                cursor: Some(cursor),
            })?;
            Ok(accepted.history && accepted.live)
        }

        fn present(&mut self, frame: Frame) -> Result<Accepted> {
            if self.reject_history {
                return Ok(Accepted::default());
            }
            if frame.live.len() != self.height {
                self.ops.push(Op::Height(frame.live.len()));
                self.height = frame.live.len();
            }
            if !frame.history.is_empty() {
                self.ops.push(Op::Scrollback(frame.history.len()));
                self.scrollback
                    .extend(frame.history.iter().map(|line| flatten(line)));
                self.styled
                    .extend(frame.history.iter().map(|line| sketch(line)));
            }
            if !self.reject_live {
                self.ops.push(Op::Live(frame.live.len()));
                self.live_rows = frame.live.iter().map(|line| flatten(line)).collect();
                if let Some(frames) = &self.frames {
                    frames.lock().unwrap().push(self.live_rows.clone());
                }
                self.live_styled = frame.live.iter().map(|line| sketch(line)).collect();
            }
            Ok(Accepted {
                history: true,
                live: !self.reject_live,
            })
        }

        fn width(&self) -> usize {
            self.width
        }

        fn height(&mut self) -> usize {
            self.height
        }

        fn max_height(&self) -> usize {
            LIVE_MAX
        }

        fn rebase(&mut self, rows: usize) -> Result<()> {
            // A rebase puts the region back against the bottom of the screen
            // itself, so it owes nothing: not an `Op::Height`.
            self.height = rows;
            Ok(())
        }
    }

    pub(super) fn ui(show_reasoning: bool) -> Ui {
        Ui {
            input: Input::new(),
            session_inputs: std::collections::HashMap::new(),
            pending: frame::Pending::default(),
            cost: pb::Cost::default(),
            context_known: true,
            seen: Seen::default(),
            md: None,
            transcript: transcript::Transcript::default(),
            diagnostics: diagnostics::Diagnostics::default(),
            rebuild_requested: false,
            full_rebuild: false,
            streaming: String::new(),
            drawn: view::Drawn::default(),
            attempt_output: false,
            turn_cost: pb::Cost::default(),
            turn_base: pb::Cost::default(),
            turn_started: None,
            turn_tools: 0,
            turn_failed: None,
            conversation: view::Conversation::default(),
            picker: None,
            tasks: Arc::new(link::NoTasks::default()),
            task_rx: tokio::sync::mpsc::unbounded_channel().1,
            tools: (0, 0),
            tool_transcript: view::ToolTranscript::default(),
            places: view::Places::default(),
            previous_dir: None,
            inbox: Arc::new(fake::Queue::new()),
            commands: Arc::new(link::FixedCommands::default()),
            dirty: false,
            painted: Instant::now(),
            pwd: "~/projects/bruh".into(),
            session_name: None,
            session_name_revision: 0,
            status: Status::new(ProviderId::default_instance("openai-compat"), "gpt-5.6-sol"),
            metadata: metadata::Load::default(),
            palette: tokio::sync::watch::channel(Palette::default()).1,
            palette_closed: false,
            selection_saves: selection::Saves::new(None),
            name_saves: names::Saves::new(None),
            quit_requested: false,
            quit_prompt: false,
            suspended: false,
            suspend_requested: false,
            viewing: None,
            graphics: BrowserGraphics::default(),
            root: None,
            running_turn: None,
            sign_in_due: false,
            recoveries: None,
            connection: None,
            connection_seen: link::ConnectionState::Connected,
            daemon: None,
            earlier: None,
            pending_fork: None,
            opts: Options {
                browser_profile: None,
                browser: None,
                providers: None,
                sessions: None,
                save_selection: None,
                show_reasoning,
                scrollback: tokio::sync::watch::channel(Scrollback {
                    rebuild: true,
                    items: 0,
                })
                .1,
                palette: tokio::sync::watch::channel(Palette::default()).1,
                notices: None,
                mcp_runtime: None,
                mcp_control: None,
                agents: None,
                secrets: None,
                speech: None,
                daemon: None,
                exit: None,
                execution_calls: None,
            },
            dictation: None,
            message: None,
            progress: None,
            switch_ui: None,
            command_completion: None,
            projection: None,
        }
    }

    /// Feed a turn's worth of events through the real pipeline.
    fn play(show_reasoning: bool, width: usize, events: Vec<Event>) -> Recorder {
        let mut ui = ui(show_reasoning);
        let mut rec = Recorder::new(width);
        for ev in events {
            ui.event(ev, &mut rec).unwrap();
        }
        ui.flush_streaming().unwrap();
        // What `turn` does when it ends, so a held batch is not left behind by
        // the harness in a way it never is in production.
        ui.flush_batch().unwrap();
        ui.draw_now(&mut rec).unwrap();
        rec
    }

    fn assistant(text: &str) -> Event {
        Event::Item(Item::assistant(text))
    }

    fn reasoning_item(text: &str) -> Event {
        Event::Item(Item::Reasoning {
            text: text.into(),
            opaque: None,
        })
    }

    #[test]
    fn live_human_turns_match_replay_across_prose_tools_and_runtime_input() {
        let call = Item::ToolCall {
            id: "c".into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: None,
        };
        let result = Item::ToolResult {
            id: "c".into(),
            output: "source".into(),
            is_error: false,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        };
        let runtime = Item::user_from(
            "task complete",
            Some(bruh_core::item::MessageOrigin::Runtime),
        );
        let items = vec![
            Item::user("inspect"),
            Item::assistant("Looking."),
            call,
            result,
            Item::assistant("Found it."),
            runtime.clone(),
            Item::assistant("Task checked."),
        ];
        let live = play(
            false,
            60,
            vec![
                Event::Item(items[0].clone()),
                Event::TextDelta("".into()),
                Event::ReasoningDelta("hidden".into()),
                Event::TextDelta("Look".into()),
                Event::TextDelta("ing.".into()),
                assistant("Looking."),
                Event::Usage {
                    usage: Default::default(),
                    elapsed: Duration::ZERO,
                    ttft: None,
                    thinking: Vec::new(),
                },
                start("c", "read", 1),
                end("c", "source"),
                Event::TextDelta("Found it.".into()),
                assistant("Found it."),
                Event::Usage {
                    usage: Default::default(),
                    elapsed: Duration::ZERO,
                    ttft: None,
                    thinking: Vec::new(),
                },
                Event::Item(runtime),
                Event::TextDelta("Task checked.".into()),
                assistant("Task checked."),
            ],
        );
        let replay = view::history_lines(&entries(&items), false, 60);
        // Timing is display-only: restoring durable items cannot invent it.
        let content: Vec<_> = live
            .styled
            .iter()
            .zip(&live.scrollback)
            .filter(|(_, text)| !text.starts_with("  step · "))
            .map(|(style, _)| style.clone())
            .collect();
        assert_eq!(
            content,
            replay.iter().map(|line| sketch(line)).collect::<Vec<_>>()
        );
        assert_eq!(live.count("  step · "), 2);
        assert_eq!(live.count("YOU · 1"), 1);
        assert_eq!(live.count("BRUH · 1"), 1);
        assert_eq!(live.count("RUNTIME"), 1);
        assert_eq!(live.count("hidden"), 0);
    }

    #[test]
    fn queued_human_input_closes_one_aggregate_footer_not_each_response() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(160);
        feed(&mut ui, Event::Item(Item::user("first")), &mut rec);
        for _ in 0..2 {
            feed(&mut ui, Event::TextDelta("Checking.".into()), &mut rec);
            feed(&mut ui, assistant("Checking."), &mut rec);
            feed(
                &mut ui,
                Event::Usage {
                    usage: bruh_core::Usage {
                        input: 100,
                        output: 10,
                        ..Default::default()
                    },
                    elapsed: Duration::from_secs(1),
                    ttft: None,
                    thinking: Vec::new(),
                },
                &mut rec,
            );
        }
        feed(&mut ui, start("a", "read", 1), &mut rec);
        feed(&mut ui, end("a", "source"), &mut rec);
        assert!(
            !rec.text().contains("new"),
            "turn total printed before the boundary"
        );
        assert_eq!(rec.count("  step · 100 in · 10 out · 1.0s"), 2);
        feed(&mut ui, Event::Item(Item::user("second")), &mut rec);
        assert_eq!(rec.count("continued · 1 tool"), 1);
        assert_eq!(rec.count("2 steps · 200 new · 20 out"), 1);
        assert!(rec.text().find("200 new").unwrap() < rec.text().find("YOU · 2").unwrap());
        feed(&mut ui, Event::TextDelta("Done.".into()), &mut rec);
        feed(&mut ui, assistant("Done."), &mut rec);
        feed(
            &mut ui,
            Event::Usage {
                usage: bruh_core::Usage {
                    input: 50,
                    output: 5,
                    ..Default::default()
                },
                elapsed: Duration::from_secs(1),
                ttft: None,
                thinking: Vec::new(),
            },
            &mut rec,
        );
        ui.finish_turn_work("done").unwrap();
        ui.finish_turn_work("done").unwrap();
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.count("done · 0 tools"), 1);
        assert_eq!(rec.count("1 step · 50 new · 5 out"), 1);
        assert_eq!(ui.cost.fresh_input, 250);
        assert_eq!(ui.conversation.turn, 2);
    }

    #[test]
    fn a_burst_coalesces_history_and_the_latest_tail_without_idle_repaints() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        ui.draw_now(&mut rec).unwrap();
        rec.ops.clear();
        let start = ui.painted;
        for i in 0..64 {
            ui.event(Event::TextDelta(format!("paragraph {i}\n\n")), &mut rec)
                .unwrap();
            ui.draw_if_due(&mut rec, start + FRAME - Duration::from_millis(1))
                .unwrap();
        }
        assert!(rec.ops.is_empty(), "events must not bypass the budget");
        ui.draw_if_due(&mut rec, start + FRAME).unwrap();
        assert_eq!(
            rec.ops
                .iter()
                .filter(|op| matches!(op, Op::Scrollback(_)))
                .count(),
            1
        );
        assert_eq!(
            rec.ops
                .iter()
                .filter(|op| matches!(op, Op::Live(_)))
                .count(),
            1
        );
        let combined: Vec<_> = rec.scrollback.iter().chain(rec.live_rows.iter()).collect();
        for i in 0..64 {
            let paragraph = format!("paragraph {i}");
            assert_eq!(
                combined
                    .iter()
                    .filter(|row| row.trim() == paragraph)
                    .count(),
                1
            );
        }
        assert!(!ui.dirty);
        let paints = rec.ops.len();
        ui.draw_if_due(&mut rec, start + Duration::from_secs(60))
            .unwrap();
        assert_eq!(rec.ops.len(), paints, "idle time must not cause a repaint");
    }

    #[test]
    fn a_rejected_frame_keeps_source_rows_and_uses_the_latest_layout_on_retry() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(8);
        rec.reject_history = true;
        ui.emit(vec![Line::from("alpha beta gamma delta")]);
        ui.draw_now(&mut rec).unwrap();
        assert!(rec.ops.is_empty());
        assert!(ui.dirty);
        assert!(!ui.pending.is_empty());

        rec.width = 80;
        rec.reject_history = false;
        ui.input.insert_str("latest draft");
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.scrollback, vec!["alpha beta gamma delta"]);
        assert!(rec.live_rows.iter().any(|row| row.contains("latest draft")));
        assert!(ui.pending.is_empty());
        assert!(!ui.dirty);
    }

    #[test]
    fn accepted_history_is_not_repeated_when_only_the_live_paint_was_rejected() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        rec.reject_live = true;
        ui.emit(vec![Line::from("accepted once")]);
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.count("accepted once"), 1);
        assert!(ui.pending.is_empty());
        assert!(ui.dirty);

        rec.width = 20;
        rec.reject_live = false;
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.count("accepted once"), 1);
        assert!(!ui.dirty);
    }

    #[test]
    fn a_large_history_retries_only_its_unaccepted_bounded_suffix() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        let lines: Vec<_> = (0..SCROLLBACK_CHUNK * 2 + 17)
            .map(|i| format!("row {i}"))
            .collect();
        ui.emit(lines.iter().cloned().map(Line::from).collect());
        rec.reject_live = true;
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.scrollback.len(), SCROLLBACK_CHUNK);
        assert!(!ui.pending.is_empty());

        rec.width = 40;
        rec.reject_live = false;
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.scrollback, lines);
        assert!(ui.pending.is_empty());
        assert!(!ui.dirty);
        assert!(
            rec.ops
                .iter()
                .all(|op| { !matches!(op, Op::Scrollback(n) if *n > SCROLLBACK_CHUNK) })
        );
    }

    #[test]
    fn an_input_flush_bypasses_the_budget_with_history_and_live_in_one_frame() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        ui.draw_now(&mut rec).unwrap();
        rec.ops.clear();
        ui.stream(&mut rec, "finished paragraph\n\nlatest tail")
            .unwrap();
        ui.input.insert_str("typing");
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.count("finished paragraph"), 1);
        assert!(rec.live_rows.iter().any(|row| row.contains("latest tail")));
        assert!(rec.live_rows.iter().any(|row| row.contains("typing")));
        assert_eq!(
            rec.ops
                .iter()
                .filter(|op| matches!(op, Op::Live(_)))
                .count(),
            1
        );
    }

    #[test]
    fn a_streamed_heading_and_its_stable_rows_are_inserted_together() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        feed(&mut ui, Event::Item(Item::user("go")), &mut rec);
        rec.ops.clear();
        ui.stream(&mut rec, "first paragraph\n\nnext paragraph")
            .unwrap();
        assert!(rec.ops.is_empty(), "streaming only queues output");
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(
            rec.ops
                .iter()
                .filter(|op| matches!(op, Op::Scrollback(_)))
                .count(),
            1,
            "conversation chrome must not insert against an obsolete tail: {}",
            rec.trace()
        );
        assert_eq!(rec.count("BRUH · 1"), 1);
        assert_eq!(rec.count("first paragraph"), 1);
        assert!(rec.head().join(" ").contains("next paragraph"));
    }

    #[test]
    fn local_auxiliary_work_has_no_human_turn_footer() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        ui.reset_turn_work();
        feed(
            &mut ui,
            Event::AuxiliaryUsage {
                usage: Usage {
                    input: 100,
                    output: 10,
                    ..Default::default()
                },
                elapsed: Duration::from_secs(1),
                ttft: None,
            },
            &mut rec,
        );
        ui.finish_turn_work("done").unwrap();
        assert_eq!(rec.count("auxiliary: 100 in"), 1);
        assert_eq!(rec.count("done ·"), 0);
        assert_eq!(ui.conversation.turn, 0);
        // Runtime work starts metrics at the provider phase without inventing
        // a human turn or including the earlier local command's spend.
        feed(
            &mut ui,
            Event::Phase(bruh_core::state::Phase::AwaitingProvider),
            &mut rec,
        );
        assert!(ui.turn_started.is_some());
        assert_eq!(ui.turn_cost.steps, 0);
        assert_eq!(ui.conversation.turn, 0);
    }

    #[test]
    fn empty_deltas_and_hidden_reasoning_do_not_leave_orphan_headings() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta(String::new()),
                Event::ReasoningDelta("hidden".into()),
            ],
        );
        assert_eq!(rec.count("BRUH"), 0);
    }

    #[test]
    fn queued_task_news_precedes_a_final_answer_even_when_the_turn_already_ended() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        ui.task_rx = rx;
        tx.send(bruh_proto::pb::TaskUpdate {
            id: 1,
            tool: "bash".into(),
            state: bruh_proto::pb::TaskStateKind::Finished.into(),
            elapsed_ms: Some(90_000),
            has_result: true,
            result: crate::result::sent(&{
                let mut done = bruh_core::tool::Done::ok("built");
                done.elapsed = Some(Duration::from_secs(90));
                done
            })
            .into(),
            ..Default::default()
        })
        .unwrap();

        // The turn future can be ready before the renderer sees any of its
        // final events. The event-drain path still owes task news priority.
        ui.event(Event::TextDelta("Verified.".into()), &mut rec)
            .unwrap();
        ui.event(assistant("Verified."), &mut rec).unwrap();
        ui.draw_now(&mut rec).unwrap();
        let text = rec.text();
        assert!(
            text.find("⇣ task 1 bash finished · 1m30s").unwrap() < text.find("Verified.").unwrap(),
            "{text}"
        );
        assert_eq!(rec.count("⇣ task 1 "), 1, "{text}");
    }

    /// Task news held back by streamed text lands once the step's usage has
    /// ended that text, before the calls the same status starts: not only at
    /// the root's next change.
    #[test]
    fn task_news_behind_streamed_text_lands_with_the_step_that_ends_it() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        ui.task_rx = rx;
        ui.event(Event::TextDelta("Checking the build".into()), &mut rec)
            .unwrap();
        tx.send(bruh_proto::pb::TaskUpdate {
            id: 1,
            tool: "bash".into(),
            state: bruh_proto::pb::TaskStateKind::Finished.into(),
            elapsed_ms: Some(2_000),
            has_result: true,
            result: crate::result::sent(&bruh_core::tool::Done::ok("built")).into(),
            ..Default::default()
        })
        .unwrap();
        assert!(!ui.task_news_ready());
        // One status: the step's usage, and the call it starts.
        ui.fold(
            Change::Status(Box::new(pb::AgentStatus {
                phase: pb::Phase::RunningTools.into(),
                last_step_usage: pb::StepUsage {
                    input: 1_000,
                    output: 10,
                    elapsed_ms: 500,
                    ..Default::default()
                }
                .into(),
                activity: pb::Call {
                    tool: "bash".into(),
                    args: r#"{"command":"cargo test"}"#.into(),
                    id: Some("c1".into()),
                    of: Some(1),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            })),
            80,
        )
        .unwrap();
        ui.draw_now(&mut rec).unwrap();
        let text = rec.text();
        let step = text.find("step · ").expect("the step's line");
        let task = text
            .find("⇣ task 1 bash finished")
            .expect("the task's line");
        assert!(step < task, "{text}");
        assert_eq!(rec.count("⇣ task 1 "), 1, "{text}");
    }

    #[test]
    fn a_task_completion_does_not_split_streamed_markdown_or_reasoning() {
        for reasoning in [false, true] {
            let mut ui = ui(reasoning);
            let mut rec = Recorder::new(80);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            ui.task_rx = rx;
            let (first, last) = if reasoning {
                ("checking the res", "ult")
            } else {
                ("```rust\nlet result = ", "42;\n```\n")
            };
            let delta = |text: &str| {
                if reasoning {
                    Event::ReasoningDelta(text.into())
                } else {
                    Event::TextDelta(text.into())
                }
            };
            ui.event(delta(first), &mut rec).unwrap();
            tx.send(bruh_proto::pb::TaskUpdate {
                id: 1,
                tool: "bash".into(),
                state: bruh_proto::pb::TaskStateKind::Failed.into(),
                has_result: true,
                is_error: true,
                result: crate::result::sent(&bruh_core::tool::Done::err("exit 7")).into(),
                ..Default::default()
            })
            .unwrap();

            assert!(!ui.task_news_ready());
            ui.event(delta(last), &mut rec).unwrap();
            assert_eq!(rec.count("⇣ task 1 "), 0, "{}", rec.text());
            let whole = format!("{first}{last}");
            let item = if reasoning {
                reasoning_item(&whole)
            } else {
                assistant(&whole)
            };
            ui.event(item, &mut rec).unwrap();
            assert!(ui.task_news_ready());
            ui.drain_task_news(&mut rec).unwrap();
            ui.drain_task_news(&mut rec).unwrap();
            ui.draw_now(&mut rec).unwrap();

            let text = rec.text();
            let expected = if reasoning {
                "checking the result"
            } else {
                "let result = 42;"
            };
            assert_eq!(rec.count(expected), 1, "{text}");
            assert!(
                text.find(expected).unwrap() < text.find("⇣ task 1 bash failed").unwrap(),
                "{text}"
            );
            assert_eq!(rec.count("⇣ task 1 "), 1, "{text}");
            assert_eq!(rec.count("exit 7"), 1, "{text}");
        }
    }

    // ---- the two bugs that shipped ---------------------------------------

    #[test]
    fn streamed_prose_is_not_printed_again_when_its_item_lands() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("Haha, what's going on?".into()),
                assistant("Haha, what's going on?"),
            ],
        );

        assert_eq!(rec.count("Haha, what's going on?"), 1, "{}", rec.text());
    }

    #[test]
    fn a_reasoning_item_does_not_make_the_message_reprint() {
        // The shipped bug, exactly: providers emit every delta first and their
        // items afterwards as a batch. With one shared flag the reasoning item
        // consumed it and the message drew a second copy.
        let rec = play(
            false,
            80,
            vec![
                Event::ReasoningDelta("pondering".into()),
                Event::TextDelta("lol okay okay".into()),
                reasoning_item("pondering"),
                assistant("lol okay okay"),
            ],
        );

        assert_eq!(rec.count("lol okay okay"), 1, "{}", rec.text());
        // --think was off, so the reasoning must not appear at all.
        assert_eq!(rec.count("pondering"), 0, "{}", rec.text());
    }

    #[test]
    fn reasoning_and_prose_each_appear_once_when_both_are_shown() {
        let rec = play(
            true,
            80,
            vec![
                Event::ReasoningDelta("pondering".into()),
                Event::TextDelta("answer".into()),
                reasoning_item("pondering"),
                assistant("answer"),
            ],
        );

        assert_eq!(rec.count("pondering"), 1, "{}", rec.text());
        assert_eq!(rec.count("answer"), 1, "{}", rec.text());
    }

    #[test]
    fn rebuild_rewraps_the_display_ledger_not_only_agent_messages() {
        let mut ui = ui(true);
        let mut rec = Recorder::new(14);
        let prompt = "A user prompt with words and 界🙂 and a second line\nkept as a hard break";
        let answer = "# Styled heading\n\n- This **bold** bullet should grow back into a wide line.\n\n| Heading | Value |\n| --- | --- |\n| full-cell-content-restored | 123 |\n";
        ui.emit(vec![view::note("startup context /a/long/path/AGENTS.md")]);
        ui.emit_item(rec.width, &entry(&Item::user(prompt)));
        for ch in answer.chars() {
            ui.stream(&mut rec, &ch.to_string()).unwrap();
        }
        ui.flush_streaming().unwrap();
        ui.emit(vec![view::note(
            "usage: 100 input tokens and 200 output tokens",
        )]);
        ui.emit(view::tool_end(
            "tool-result with plenty of words to rewrap",
            false,
            8,
        ));
        ui.emit(vec![view::error(
            "a display-only error with enough words to wrap",
        )]);
        ui.draw(&mut rec).unwrap();
        let old = rec.scrollback.clone();
        rec.width = 100;
        ui.refit(&mut rec).unwrap();
        assert!(rec.scrollback.len() < old.len());
        for text in [
            "startup context /a/long/path/AGENTS.md",
            "usage: 100 input tokens and 200 output tokens",
            "error: a display-only error with enough words to wrap",
        ] {
            assert_eq!(rec.count(text), 1, "{}", rec.text());
        }
        assert!(rec.text().contains("full-cell-content-restored"));
        assert!(
            rec.text()
                .contains("• This bold bullet should grow back into a wide line.")
        );
        assert!(rec.styles().contains("[b bold]"));
        let wide = rec.styled.clone();
        for width in [5, 60, 12, 100] {
            rec.width = width;
            ui.refit(&mut rec).unwrap();
            assert!(rec.scrollback.iter().all(|row| row.width() <= width));
        }
        assert_eq!(rec.styled, wide, "repeated rebuilds lost style or content");
        assert_eq!(ui.cost.steps, 0, "replay ran accounting again");
    }

    #[test]
    fn rebuild_keeps_an_interleaved_notice_between_markdown_emissions() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(18);
        let head = "1. Introduction with enough words to wrap.\n\n   ```rs\n   let first = 1;\n   ```\n\n   After";
        let tail = " code: let second = 2;\n\n2. Finished item.\n";
        ui.stream(&mut rec, head).unwrap();
        ui.emit(vec![view::note("notice-between-emissions")]);
        ui.input.insert_str("draft 界🙂");
        for width in [90, 9, 50] {
            rec.width = width;
            ui.refit(&mut rec).unwrap();
            let joined: String = rec.text().chars().filter(|c| !c.is_whitespace()).collect();
            assert_eq!(joined.matches("letfirst=1;").count(), 1);
            assert_eq!(joined.matches("notice-between-emissions").count(), 1);
            assert!(
                !joined.contains("After"),
                "live suffix was committed by replay"
            );
        }
        ui.stream(&mut rec, tail).unwrap();
        ui.flush_streaming().unwrap();
        rec.width = 100;
        ui.refit(&mut rec).unwrap();
        let text = rec.text();
        assert!(text.find("let first").unwrap() < text.find("notice-between").unwrap());
        assert!(text.find("notice-between").unwrap() < text.find("let second").unwrap());
        assert_eq!(rec.count("let second = 2;"), 1);
        assert_eq!(ui.input.text(), "draft 界🙂");
    }

    #[test]
    fn rebuild_reasoning_joins_soft_wraps_but_not_hard_breaks() {
        let mut ui = ui(true);
        let mut rec = Recorder::new(11);
        let text = "alpha beta gamma delta epsilon zeta eta theta\nsecond hard line\n";
        for ch in text.chars() {
            ui.stream_reasoning(&mut rec, &ch.to_string()).unwrap();
        }
        ui.flush_reasoning().unwrap();
        rec.width = 100;
        ui.refit(&mut rec).unwrap();
        assert_eq!(
            rec.scrollback,
            [
                "",
                "BRUH",
                "",
                "alpha beta gamma delta epsilon zeta eta theta",
                "second hard line"
            ]
        );
        assert!(rec.styled[3].starts_with("[d "));
    }

    #[test]
    fn preserve_is_live_config_and_manual_rebuild_can_override_it() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(12);
        let (config, receiver) = tokio::sync::watch::channel(Scrollback {
            rebuild: false,
            items: 0,
        });
        ui.opts.scrollback = receiver;
        ui.stream(&mut rec, "This sentence should use the new wider width.")
            .unwrap();
        ui.flush_md().unwrap();
        ui.draw(&mut rec).unwrap();
        let old = rec.styled.clone();
        rec.width = 80;
        ui.refit(&mut rec).unwrap();
        assert_eq!(rec.styled, old);
        ui.input.insert_str("keep the draft");
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL)),
            Action::Rebuild
        ));
        assert_eq!(ui.input.text(), "keep the draft");
        assert!(matches!(Ui::command(":redraw"), Action::Rebuild));
        ui.rebuild_requested = true;
        rec.reject_rebuild = true;
        ui.refit(&mut rec).unwrap();
        assert!(ui.rebuild_requested, "rejected reset lost its request");
        assert_eq!(rec.styled, old, "rejected reset touched the screen");
        rec.reject_rebuild = false;
        ui.refit(&mut rec).unwrap();
        assert!(!ui.rebuild_requested);
        assert_eq!(
            rec.count("This sentence should use the new wider width."),
            1
        );
        config
            .send(Scrollback {
                rebuild: true,
                items: 0,
            })
            .unwrap();
        rec.width = 20;
        ui.refit(&mut rec).unwrap();
        assert!(rec.scrollback.iter().all(|line| line.width() <= 20));
    }

    #[test]
    fn rejected_rebuild_keeps_pending_source_until_the_full_history_is_accepted() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(12);
        ui.emit_item(rec.width, &entry(&Item::user("a prompt that must widen")));
        ui.stream(&mut rec, "A completed answer that must widen.")
            .unwrap();
        ui.flush_md().unwrap();
        rec.reject_history = true;
        ui.draw(&mut rec).unwrap();
        assert!(rec.scrollback.is_empty());
        assert!(!ui.pending.is_empty());
        rec.width = 80;
        rec.reject_rebuild = true;
        ui.refit(&mut rec).unwrap();
        assert!(rec.scrollback.is_empty());
        assert!(!ui.pending.is_empty());
        rec.reject_rebuild = false;
        rec.reject_history = false;
        ui.refit(&mut rec).unwrap();
        assert!(ui.pending.is_empty());
        assert_eq!(rec.count("a prompt that must widen"), 1);
        assert_eq!(rec.count("A completed answer that must widen."), 1);
        let rebuilt = rec.styled.clone();
        ui.draw(&mut rec).unwrap();
        assert_eq!(
            rec.styled, rebuilt,
            "ordinary draw reinserted superseded history"
        );
    }

    #[test]
    fn resumed_history_rebuild_uses_source_and_the_canonical_tool_projection() {
        let mut ui = ui(true);
        let mut rec = Recorder::new(10);
        let items = vec![
            Item::user("a user prompt with continuation indentation"),
            Item::assistant(
                "- a bullet with a hanging indent\n\n| Name | Value |\n| --- | --- |\n| restored-cell | 42 |",
            ),
            Item::ToolCall {
                id: "a".into(),
                name: "bash".into(),
                args: "echo tool-output".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "a".into(),
                output: "tool-output".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
        ];
        ui.emit_history(rec.width, &entries(&items), 7, None);
        rec.width = 80;
        ui.refit(&mut rec).unwrap();
        assert_eq!(ui.conversation.turn, 7, "replay advanced turn numbering");
        assert!(ui.pending.is_empty());
        let expected: Vec<_> = view::Conversation::default()
            .history_lines(&entries(&items), 7, true, 80, &Palette::default())
            .into_iter()
            .flat_map(|line| view::wrap_row(line, 80))
            .collect();
        assert_eq!(
            rec.styled,
            expected.iter().map(|line| sketch(line)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn each_finished_block_stays_in_scrollback_as_the_next_arrives() {
        // The first shipped bug: the live region held the whole block and every
        // new line overwrote the last, so only the final line survived.
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("one\n\n".into()),
                Event::TextDelta("two\n\n".into()),
                Event::TextDelta("three".into()),
                assistant("one\n\ntwo\n\nthree"),
            ],
        );

        let lines: Vec<&String> = rec.scrollback.iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines,
            ["BRUH", "one", "two", "three"],
            "{:?}",
            rec.scrollback
        );
    }

    #[test]
    fn three_lines_of_one_paragraph_are_one_paragraph() {
        // Markdown, not lines: single newlines inside a paragraph are spaces,
        // and the old renderer showed them as three rows.
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("one\n".into()),
                Event::TextDelta("two\n".into()),
                Event::TextDelta("three".into()),
                assistant("one\ntwo\nthree"),
            ],
        );

        let lines: Vec<&String> = rec.scrollback.iter().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines, ["BRUH", "one two three"], "{:?}", rec.scrollback);
    }

    // ---- markdown -------------------------------------------------------

    #[test]
    fn emphasis_reaches_the_transcript_as_weight_not_as_asterisks() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("say **bold** and *soft*\n\nnext".into()),
                assistant("say **bold** and *soft*\n\nnext"),
            ],
        );

        assert!(
            rec.styles().contains("say [b bold] and [i soft]"),
            "{}",
            rec.styles()
        );
        assert_eq!(rec.count("**"), 0, "markup leaked into the transcript");
    }

    #[test]
    fn a_heading_is_bold_and_coloured() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("# Title\n\nbody".into()),
                assistant("# Title\n\nbody"),
            ],
        );

        assert!(
            rec.styles().contains("[b [c:Magenta Title]]"),
            "{}",
            rec.styles()
        );
        assert_eq!(rec.count("#"), 0, "the marker is style, not text");
    }

    #[test]
    fn a_code_fence_streams_into_the_transcript_line_by_line() {
        // The one block that can be longer than the screen. Each complete line
        // is final the moment it arrives, so it must not wait for the closing
        // fence — and it must not arrive twice when it does.
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(&mut ui, Event::TextDelta("```rust\n".into()), &mut rec);
        feed(&mut ui, Event::TextDelta("let a = 1;\n".into()), &mut rec);
        assert_eq!(rec.count("let a = 1;"), 1, "{}", rec.text());
        feed(&mut ui, Event::TextDelta("let b = 2;\n".into()), &mut rec);
        assert_eq!(rec.count("let b = 2;"), 1, "{}", rec.text());
        feed(&mut ui, Event::TextDelta("```".into()), &mut rec);
        feed(
            &mut ui,
            assistant("```rust\nlet a = 1;\nlet b = 2;\n```"),
            &mut rec,
        );

        assert_eq!(rec.count("let a = 1;"), 1, "{}", rec.text());
        assert_eq!(rec.count("let b = 2;"), 1, "{}", rec.text());
        assert_eq!(rec.count("```"), 0, "the fence itself is not content");
        // Coloured by the fence's language, each line still streamed once.
        let keyword = match view::SyntaxPalette::default().get("@keyword").fg {
            Some(ratatui::style::Color::Rgb(r, g, b)) => format!("[c:Rgb({r}, {g}, {b}) let]"),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            rec.styles().matches(&keyword).count(),
            2,
            "{}",
            rec.styles()
        );
    }

    #[test]
    fn a_half_written_code_line_is_live_and_not_yet_in_the_transcript() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(
            &mut ui,
            Event::TextDelta("```\ndone\nhalf".into()),
            &mut rec,
        );

        assert_eq!(rec.count("done"), 1, "a complete line is final");
        assert_eq!(rec.count("half"), 0, "a partial line is not");
        assert_eq!(rec.tail(), "  half");
    }

    #[test]
    fn the_live_region_closes_markup_that_is_still_being_written() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(&mut ui, Event::TextDelta("say **bol".into()), &mut rec);
        assert!(
            rec.head_styles().iter().any(|r| r == "say [b bol]"),
            "{:?}",
            rec.head_styles()
        );

        // And the guess never reaches the transcript: what lands is the text.
        feed(&mut ui, Event::TextDelta("d** ok".into()), &mut rec);
        feed(&mut ui, assistant("say **bold** ok"), &mut rec);
        assert!(rec.styles().contains("say [b bold] ok"), "{}", rec.styles());
    }

    #[test]
    fn a_list_gets_markers_and_a_hanging_indent() {
        let src = "- first item\n- a second item long enough to wrap over the edge\n";
        let rec = play(
            false,
            30,
            vec![Event::TextDelta(src.into()), assistant(src)],
        );

        let rows: Vec<&String> = rec.scrollback.iter().filter(|r| !r.is_empty()).collect();
        assert_eq!(
            rows,
            [
                "BRUH",
                "• first item",
                "• a second item long enough to",
                "  wrap over the edge"
            ],
            "{:?}",
            rec.scrollback
        );
    }

    #[test]
    fn an_ordinary_list_uses_the_live_rows_available_for_it() {
        // This is the shape that exposed the bug: the list needs twelve rows,
        // the live region has room for twelve, but the separate eight-row head
        // cap cropped its first item. Those rows vanished until the list closed
        // and the complete block landed in scrollback. Stable prefixes may
        // now land earlier; a phrase must remain in the live view or transcript.
        let items = [
            (
                "- **PTY master/slave pair** — `pty.rs`\n  - bruh gets the slave as stdin/stdout/stderr.\n  - The test controls the master, acting like a terminal.\n",
                "PTY master/slave",
            ),
            (
                "- **Terminal emulator** — `vt.rs`\n  - Parses the actual output.\n  - Maintains a screen grid and scrollback.\n  - Answers cursor-position reports.\n",
                "Terminal emulator",
            ),
            (
                "- **Scripted provider** — `Session::new(...)`\n  - Runs the real CLI with the mock provider.\n  - Supplies deterministic output.\n",
                "Scripted provider",
            ),
        ];
        let mut ui = ui(false);
        let mut rec = Recorder::new(70);
        let mut appeared = Vec::new();

        for (delta, phrase) in items {
            feed(&mut ui, Event::TextDelta(delta.into()), &mut rec);
            appeared.push(phrase);
            let head = rec.head();
            for phrase in &appeared {
                assert!(
                    rec.text().contains(phrase) || head.iter().any(|row| row.contains(phrase)),
                    "{phrase:?} disappeared as the next item streamed even though the complete list fits: {head:#?}"
                );
            }
            assert!(head.len() <= LIVE_MAX - 3, "{head:#?}");
        }
    }

    #[test]
    fn completed_numbered_findings_do_not_disappear_as_the_next_one_streams() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(36);
        let first = "1. first finding has enough explanation to wrap across several rows but still fit while it is the only item\n\n";
        feed(
            &mut ui,
            Event::TextDelta(format!("## Findings\n\n{first}")),
            &mut rec,
        );
        assert!(
            rec.head().iter().any(|row| row.contains("first finding")),
            "the first item was never visible: {:?}",
            rec.head()
        );

        feed(
            &mut ui,
            Event::TextDelta(
                "2. second finding also has enough explanation to occupy the live region as it arrives"
                    .into(),
            ),
            &mut rec,
        );

        assert!(
            rec.text().contains("first finding"),
            "the completed item was overwritten instead of moved to scrollback: {:?}",
            rec.head()
        );
        assert!(
            rec.head().iter().any(|row| row.contains("second finding")),
            "the item being written is not live: {:?}",
            rec.head()
        );
    }

    #[test]
    fn completed_blocks_inside_one_list_item_do_not_crop_each_other() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(36);
        let parts = [
            "The EXAMPLE behavior change is implemented in the shared `examples` package used by EXAMPLE:\n\n1. `examples/matcher.go`\n\n   ◦ Previously accepted only named-field expressions:\n",
            "   ```\n   item.field != \"value\"\n   ```\n",
            "   ◦ Now also accepts whole-value expressions:\n",
            "   ```\n   item != \"value\"\n   ```\n",
            "   ◦ `Matcher.Accepts` now receives `any`, allowing it to compare the scalar itself.\n\n",
            "2. `examples/predicate.go`\n",
        ];
        let completed = [
            None,
            Some("Previously accepted only"),
            Some("item.field != \"value\""),
            Some("Now also accepts whole-value"),
            Some("item != \"value\""),
            Some("Matcher.Accepts"),
        ];
        let mut source = String::new();
        for (part, completed) in parts.into_iter().zip(completed) {
            source.push_str(part);
            feed(&mut ui, Event::TextDelta(part.into()), &mut rec);
            if let Some(completed) = completed {
                assert_eq!(
                    rec.count(completed),
                    1,
                    "a completed block disappeared behind the bounded live tail:\nscrollback: {:#?}\nlive: {:#?}",
                    rec.scrollback,
                    rec.head()
                );
            }
            assert!(rec.head().len() <= HEAD_MAX, "{:#?}", rec.head());
        }

        feed(&mut ui, assistant(&source), &mut rec);
        for phrase in [
            "Previously accepted only",
            "item.field != \"value\"",
            "Now also accepts whole-value",
            "item != \"value\"",
            "Matcher.Accepts",
        ] {
            assert_eq!(
                rec.count(phrase),
                1,
                "{phrase:?} was lost or duplicated:\n{}",
                rec.text()
            );
        }
    }

    #[test]
    fn example_bullets_never_vanish_from_the_combined_view_while_streaming() {
        let source = include_str!("../../md/tests/fixtures/nested-release-notes.md");
        let markers = [
            "named-field",
            "item.field",
            "whole-value",
            "Matcher.Accepts",
            "ExamplePredicate",
        ];
        for width in [20, 36, 80] {
            for n in [1, 2, 5, 13, 64] {
                let mut ui = ui(false);
                let mut rec = Recorder::new(width);
                let mut appeared = [false; 5];
                let chars: Vec<_> = source.chars().collect();
                for delta in chars.chunks(n) {
                    feed(&mut ui, Event::TextDelta(delta.iter().collect()), &mut rec);
                    let shown = format!("{}\n{}", rec.text(), rec.head().join("\n"));
                    for (i, marker) in markers.iter().enumerate() {
                        if appeared[i] {
                            assert!(
                                shown.contains(marker),
                                "{marker:?} disappeared: width={width}, chunk={n}\n{shown}"
                            );
                        }
                        appeared[i] |= shown.contains(marker);
                    }
                    assert!(rec.head().len() <= HEAD_MAX);
                }
                assert!(appeared.into_iter().all(|seen| seen));
                feed(&mut ui, assistant(source), &mut rec);
                let expected: Vec<_> = bruh_md::render(source, width)
                    .into_iter()
                    .map(|row| view::md_line_with_palette(row, &MarkdownPalette::default()))
                    .map(|row| sketch(&row))
                    .collect();
                assert_eq!(rec.count("BRUH"), 1);
                assert_eq!(rec.styled[2..], expected, "width={width}, chunk={n}");
                assert!(rec.unpaid_shrinks().is_empty(), "{}", rec.trace());
            }
        }
    }

    #[test]
    fn a_table_lands_as_a_table() {
        let src = "| lang | ok |\n|------|----|\n| rust | y  |\n";
        let rec = play(
            false,
            40,
            vec![Event::TextDelta(src.into()), assistant(src)],
        );

        let rows: Vec<&String> = rec.scrollback.iter().filter(|r| !r.is_empty()).collect();
        assert_eq!(
            rows,
            [
                "BRUH",
                "lang                 │ ok",
                "─────────────────────┼──────────────────",
                "rust                 │ y",
            ],
            "{:?}",
            rows
        );
    }

    #[test]
    fn reasoning_stays_plain_dim_text() {
        // Thinking is half-written markup by nature; rendering it as Markdown
        // would give it headings and code blocks it did not mean.
        let rec = play(
            true,
            80,
            vec![
                Event::ReasoningDelta("maybe **this** or\n".into()),
                Event::ReasoningDelta("maybe that\n".into()),
                reasoning_item("maybe **this** or\nmaybe that\n"),
            ],
        );

        assert!(
            rec.styles().contains("[d maybe **this** or]"),
            "{}",
            rec.styles()
        );
    }

    #[test]
    fn a_message_that_never_streamed_is_rendered_the_same_way() {
        // Some providers hand over a whole message with no deltas at all. It
        // has to look identical to one that was watched arriving.
        let src = "# Title\n\n- a\n- b\n";
        let streamed = play(
            false,
            40,
            vec![Event::TextDelta(src.into()), assistant(src)],
        );
        let whole = play(false, 40, vec![assistant(src)]);

        assert_eq!(streamed.styles(), whole.styles());
    }

    #[test]
    fn resumed_history_is_rendered_the_same_way_as_it_streamed() {
        let src = "## Plan\n\n1. one\n2. two\n\n```sh\nls -l\n```\n";
        let streamed = play(
            false,
            40,
            vec![Event::TextDelta(src.into()), assistant(src)],
        );
        let resumed = view::history_lines(&[entry(&Item::assistant(src))], false, 40);

        assert_eq!(
            streamed.styles(),
            resumed
                .iter()
                .map(|line| sketch(line))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    #[test]
    fn two_prose_blocks_around_a_tool_call_each_land_once() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("Let me look.\n\n".into()),
                assistant("Let me look."),
                start("c1", "bash", 1),
                end("c1", "ok"),
                Event::TextDelta("# Done\n\nAll good.".into()),
                assistant("# Done\n\nAll good."),
            ],
        );

        assert_eq!(rec.count("Let me look."), 1, "{}", rec.text());
        assert_eq!(rec.count("Done"), 1, "{}", rec.text());
        assert_eq!(rec.count("All good."), 1, "{}", rec.text());
    }

    #[test]
    fn an_interrupted_turn_keeps_the_block_it_was_writing() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("a partial answer".into()),
                Event::Error("interrupted".into()),
            ],
        );

        assert_eq!(rec.count("a partial answer"), 1, "{}", rec.text());
    }

    #[test]
    fn a_streaming_table_commits_completed_rows_without_collapsing() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(46);
        feed(
            &mut ui,
            Event::TextDelta("| record | year |\n|--------|------|\n".into()),
            &mut rec,
        );
        assert!(rec.head().iter().any(|row| row.starts_with("record")));
        assert!(!rec.text().contains("record"));
        for index in 0..30 {
            let name = format!("row-{index:02}");
            feed(
                &mut ui,
                Event::TextDelta(format!("| {name} | 2026 |")),
                &mut rec,
            );
            assert!(
                !rec.text().contains(&name),
                "an unfinished row was committed"
            );
            assert!(rec.head().iter().any(|row| row.contains(&name)));
            feed(&mut ui, Event::TextDelta("\n".into()), &mut rec);
            assert_eq!(rec.text().matches(&name).count(), 1);
            assert!(rec.head().is_empty(), "{:?}", rec.head());
            assert!(!rec.text().contains("more rows"));
            assert_eq!(rec.text().matches("record").count(), 1);
        }
        let committed = rec.text();
        feed(&mut ui, Event::TextDelta("\nafter".into()), &mut rec);
        assert_eq!(rec.text(), committed, "block closure repeated table rows");
        assert!(rec.head().iter().any(|row| row == "after"));
    }

    #[test]
    fn a_tool_call_mid_paragraph_lands_under_it_not_over_it() {
        // The open block has to be closed *before* the tool line is appended,
        // or the transcript has the answer after the call that came later.
        let rec = play(
            false,
            60,
            vec![
                Event::TextDelta("Let me check the file".into()),
                start("c1", "bash", 1),
                end("c1", "ok"),
                Event::TextDelta("It says yes.".into()),
                assistant("It says yes."),
            ],
        );

        let text = rec.text();
        let prose = text.find("Let me check").expect("the prose");
        let call = text.find("bash").expect("the call");
        let after = text.find("It says yes.").expect("the second block");
        assert!(prose < call && call < after, "out of order:\n{text}");
    }

    #[test]
    fn reasoning_and_prose_can_alternate_within_one_response() {
        let rec = play(
            true,
            60,
            vec![
                Event::ReasoningDelta("first thought".into()),
                Event::TextDelta("# Answer\n\nhere it is".into()),
                Event::ReasoningDelta("second thought".into()),
                Event::TextDelta("and more".into()),
                reasoning_item("first thought"),
                assistant("# Answer\n\nhere it is"),
            ],
        );

        let text = rec.text();
        for phrase in [
            "first thought",
            "Answer",
            "here it is",
            "second thought",
            "and more",
        ] {
            assert_eq!(
                text.matches(phrase).count(),
                1,
                "{phrase:?} did not appear exactly once:\n{text}"
            );
        }
        // Reasoning stays dim and prose does not, even alternating.
        assert!(
            rec.styles().contains("[d first thought]"),
            "{}",
            rec.styles()
        );
        assert!(
            rec.styles().contains("[b [c:Magenta Answer]]"),
            "{}",
            rec.styles()
        );
    }

    #[test]
    fn an_empty_delta_draws_nothing_and_breaks_nothing() {
        let rec = play(
            false,
            60,
            vec![
                Event::TextDelta(String::new()),
                Event::TextDelta("real text".into()),
                Event::TextDelta(String::new()),
                assistant("real text"),
            ],
        );
        assert_eq!(rec.count("real text"), 1, "{}", rec.text());
    }

    #[test]
    fn an_error_inside_an_open_fence_keeps_the_code_and_records_the_diagnostic() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(60);
        feed(
            &mut ui,
            Event::TextDelta("```rust\nlet a = 1;\nlet b =".into()),
            &mut rec,
        );
        feed(&mut ui, Event::Error("connection reset".into()), &mut rec);

        let text = rec.text();
        assert_eq!(text.matches("let a = 1;").count(), 1, "{text}");
        assert!(
            text.contains("let b ="),
            "the partial line was lost:\n{text}"
        );
        assert!(!text.contains("connection reset"));
        assert!(
            ui.diagnostics
                .lines(80)
                .iter()
                .any(|line| line.to_string().contains("connection reset"))
        );
        assert!(rec.status().trim_end().ends_with(" ! 1"));
    }

    #[test]
    fn markdown_survives_a_terminal_four_columns_wide() {
        // Nothing here is readable at this size. It must still not panic, and
        // the region must still honour its budget.
        for width in [1, 2, 4, 8] {
            let mut ui = ui(false);
            let mut rec = Recorder::new(width);
            feed(
                &mut ui,
                Event::TextDelta(
                    "# Title\n\n- an item\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\ntail".into(),
                ),
                &mut rec,
            );
            feed(&mut ui, assistant("x"), &mut rec);
            let (rows, _) = ui.live_rows(width, LIVE_MAX, 0);
            assert!(rows.len() <= LIVE_MAX, "width {width}: {} rows", rows.len());
            // The Markdown rows, which are the ones this crate laid out. (The
            // Powerline status bar has always overflowed a width like this and
            // is not what is under test here.)
            let head: Vec<String> = ui.head_rows(2).iter().map(|line| flatten(line)).collect();
            for row in rec.scrollback.iter().chain(head.iter()) {
                assert!(
                    UnicodeWidthStr::width(row.as_str()) <= width.max(1),
                    "width {width}: {row:?} is {} columns",
                    UnicodeWidthStr::width(row.as_str())
                );
            }
        }
    }

    #[test]
    fn selecting_visible_markdown_before_styling_preserves_every_row() {
        // The previous projection styled the entire tail, then cropped it.
        fn style_then_crop(ui: &Ui, budget: usize) -> Vec<OutputRow> {
            if budget == 0 {
                return Vec::new();
            }
            let (rows, sticky): (Vec<_>, _) = match ui.md.map(|id| ui.transcript.doc(id)) {
                Some(doc) if !doc.is_empty() => (
                    doc.tail()
                        .into_iter()
                        .map(|row| {
                            view::background(
                                view::md_line_with_palette(row, &ui.markdown_palette()),
                                ui.bruh_background(),
                            )
                        })
                        .collect(),
                    doc.tail_sticky(),
                ),
                _ => (
                    vec![view::background(
                        view::assistant_line(&ui.streaming, true),
                        ui.bruh_background(),
                    )],
                    0,
                ),
            };
            if rows.is_empty() {
                return Vec::new();
            }
            let budget = budget.max(1);
            if rows.len() <= budget {
                return rows;
            }
            let sticky = sticky.min(rows.len()).min(budget.saturating_sub(2));
            if sticky == 0 {
                return rows[rows.len() - budget..].to_vec();
            }
            let mut out = rows[..sticky].to_vec();
            out.push(view::background(
                view::note(&format!("… {} more rows", rows.len() - budget + 1)),
                ui.bruh_background(),
            ));
            out.extend_from_slice(&rows[rows.len() - (budget - sticky - 1)..]);
            out
        }

        for source in [
            String::new(),
            "**styled** 界 and `code` with [link](/target) ".repeat(30),
            format!(
                "| a | b |\n|---|---|\n{}| next",
                "| one | two |\n".repeat(30)
            ),
            "- first\n\n  paragraph\n\n  - nested\n\n- second".into(),
            "```rust\nlet sealed = 42;\nlet partial".into(),
            "```rust\nlet sealed = 42;\n".into(),
        ] {
            let mut ui = ui(false);
            let mut doc = bruh_md::Doc::new(80);
            doc.push(&source);
            let id = ui.transcript.start_md(doc.width());
            *ui.transcript.doc_mut(id) = doc;
            ui.md = Some(id);
            ui.streaming = "fallback text".into();
            for width in [1, 2, 12, 40, 80] {
                ui.transcript.doc_mut(ui.md.unwrap()).set_width(width);
                for budget in 0..=25 {
                    assert_eq!(
                        ui.head_rows(budget),
                        style_then_crop(&ui, budget),
                        "width {width}, budget {budget}, source {source:?}"
                    );
                }
            }
            ui.md = None;
            assert_eq!(ui.head_rows(0), style_then_crop(&ui, 0));
        }
    }

    #[test]
    #[ignore = "offline performance probe; no timing assertion"]
    fn unchanged_live_markdown_redraw_cost() {
        use std::hint::black_box;
        use std::time::Instant;

        let table = format!(
            "| file | status |\n|---|---|\n{}",
            (0..2_000)
                .map(|i| format!("| source_{i}.rs | pending |\n"))
                .collect::<String>()
        );
        let paragraph = "A long **streaming** paragraph with `code` and links. ".repeat(2_000);
        let fence = format!(
            "```rust\n{}let unfinished",
            "let value = 42;\n".repeat(2_000)
        );
        for (name, text) in [("table", table), ("paragraph", paragraph), ("fence", fence)] {
            let mut ui = ui(false);
            let mut doc = bruh_md::Doc::new(80);
            doc.push(&text);
            let id = ui.transcript.start_md(doc.width());
            *ui.transcript.doc_mut(id) = doc;
            ui.md = Some(id);
            let expected = ui.head_rows(12);
            let started = Instant::now();
            for _ in 0..200 {
                assert_eq!(black_box(ui.head_rows(12)), expected);
            }
            println!("{name}: 200 unchanged redraws in {:?}", started.elapsed());
        }
    }

    #[test]
    fn a_streaming_table_with_no_room_to_spare_still_shows_its_newest_row() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(30);
        feed(
            &mut ui,
            Event::TextDelta("| who | year |\n|---|---|\n| Kirby | 1992 |".into()),
            &mut rec,
        );
        let head = ui.head_rows(1);
        assert_eq!(head.len(), 1);
        assert!(
            flatten(&head[0]).contains("1992"),
            "{:?}",
            flatten(&head[0])
        );
    }

    #[test]
    fn a_resize_lays_the_open_block_out_at_the_new_width() {
        // The block is still live, so it is the one thing a resize can and must
        // relay out. Rows already in scrollback belong to the terminal.
        let mut ui = ui(false);
        let mut rec = Recorder::new(40);
        feed(
            &mut ui,
            Event::TextDelta("a paragraph long enough to wrap twice at forty columns".into()),
            &mut rec,
        );
        assert!(rec.head().len() > 2, "{:?}", rec.head());

        rec.width = 120;
        ui.refit(&mut rec).unwrap();
        assert_eq!(
            rec.head(),
            ["", "a paragraph long enough to wrap twice at forty columns"],
            "the open block did not reflow"
        );
    }

    #[test]
    fn resizing_streamed_code_neither_replays_nor_skips_source() {
        let prefix = "```text\n0123456789ABCDEFGHIJKLMNOPQRST\nuvwx";
        let suffix = "yz\n```\n";
        for (before, after) in [(40, 10), (10, 40)] {
            let mut ui = ui(false);
            let mut rec = Recorder::new(before);
            feed(&mut ui, Event::TextDelta(prefix.into()), &mut rec);
            rec.width = after;
            ui.refit(&mut rec).unwrap();
            feed(&mut ui, Event::TextDelta(suffix.into()), &mut rec);
            feed(&mut ui, assistant(&format!("{prefix}{suffix}")), &mut rec);
            assert_eq!(rec.count("BRUH"), 1);
            let code: String = rec
                .scrollback
                .iter()
                .skip(2)
                .map(|row| row.trim_start())
                .collect();
            assert_eq!(
                code, "0123456789ABCDEFGHIJKLMNOPQRSTuvwxyz",
                "{before} -> {after}"
            );
        }
    }

    #[test]
    fn a_long_block_is_cropped_in_the_live_region_and_lands_in_full() {
        // The live region is a window on the open block, not a limit on it.
        let long: String = (1..=40).map(|i| format!("word{i} ")).collect();
        let mut ui = ui(false);
        let mut rec = Recorder::new(40);

        feed(&mut ui, Event::TextDelta(long.clone()), &mut rec);
        assert!(
            rec.head().len() <= HEAD_MAX,
            "{} rows of head: {:?}",
            rec.head().len(),
            rec.head()
        );
        assert!(
            rec.head().iter().any(|r| r.contains("word40")),
            "the end is what shows: {:?}",
            rec.head()
        );

        feed(&mut ui, assistant(&long), &mut rec);
        let text = rec.text();
        let words: Vec<&str> = text.split_whitespace().collect();
        for i in 1..=40 {
            let word = format!("word{i}");
            assert_eq!(
                words.iter().filter(|w| **w == word).count(),
                1,
                "{word} did not land exactly once:\n{}",
                rec.text()
            );
        }
    }

    // ---- streaming mechanics ---------------------------------------------

    #[test]
    fn a_block_reaches_scrollback_before_its_item_does() {
        // Scrollback must grow while the model is still talking, not in one
        // lump at the end. A paragraph is final once the next block starts.
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(&mut ui, Event::TextDelta("first\n\n".into()), &mut rec);
        assert_eq!(rec.count("first"), 0, "a paragraph alone is not final yet");

        feed(&mut ui, Event::TextDelta("second".into()), &mut rec);
        assert_eq!(rec.count("first"), 1, "nothing was shown until the item");
        assert_eq!(rec.tail(), "second", "and the next block is live");
    }

    #[test]
    fn the_unfinished_line_stays_live_and_is_not_in_scrollback_yet() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(&mut ui, Event::TextDelta("half a li".into()), &mut rec);

        assert_eq!(rec.tail(), "half a li");
        assert_eq!(rec.count("half a li"), 0, "a partial line was committed");
    }

    #[test]
    fn a_paragraph_with_no_newlines_wraps_into_scrollback() {
        // Models write whole paragraphs unbroken; without wrapping this would
        // buffer forever in a one-line live region.
        let long = "word ".repeat(40);
        let rec = play(
            false,
            40,
            vec![Event::TextDelta(long.clone()), assistant(&long)],
        );

        assert!(rec.scrollback.len() > 3, "{:?}", rec.scrollback);
        for line in &rec.scrollback {
            assert!(line.width() <= 40, "line too wide: {line:?}");
        }
    }

    #[test]
    fn streamed_wide_text_wraps_before_the_terminal_clips_it() {
        let long = "日本語".repeat(20);
        let rec = play(
            false,
            20,
            vec![Event::TextDelta(long.clone()), assistant(&long)],
        );

        assert!(rec.scrollback.len() > 3, "{:?}", rec.scrollback);
        assert!(
            rec.scrollback.iter().all(|line| line.width() <= 20),
            "{:?}",
            rec.scrollback
        );
    }

    #[test]
    fn deltas_split_mid_word_still_reassemble() {
        // The network splits wherever it likes.
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("hel".into()),
                Event::TextDelta("lo wor".into()),
                Event::TextDelta("ld\n".into()),
                assistant("hello world"),
            ],
        );

        assert_eq!(rec.count("hello world"), 1, "{}", rec.text());
    }

    #[test]
    fn an_item_that_never_streamed_is_printed() {
        // A user echo, or a provider that sends an item with no deltas at all.
        let rec = play(false, 80, vec![Event::Item(Item::user("typed this"))]);

        assert_eq!(rec.count("typed this"), 1, "{}", rec.text());
    }

    #[test]
    fn a_long_unstreamed_item_wraps_instead_of_losing_its_tail() {
        let answer = "a provider may return one long sentence without deltas and its tail survives";
        let rec = play(false, 24, vec![assistant(answer)]);

        assert!(rec.text().contains("tail survives"), "{}", rec.text());
        assert!(
            rec.scrollback.iter().all(|line| line.width() <= 24),
            "{:?}",
            rec.scrollback
        );
    }

    #[test]
    fn an_interrupted_turn_does_not_lose_the_partial_line() {
        // No item ever arrives, so only the final flush can save it.
        let rec = play(false, 80, vec![Event::TextDelta("I was saying".into())]);

        assert_eq!(rec.count("I was saying"), 1, "{}", rec.text());
    }

    #[test]
    fn switching_from_reasoning_to_prose_closes_the_reasoning_line() {
        let rec = play(
            true,
            80,
            vec![
                Event::ReasoningDelta("thinking hard".into()),
                Event::TextDelta("the answer".into()),
                assistant("the answer"),
            ],
        );

        assert_eq!(rec.count("thinking hard"), 1, "{}", rec.text());
        assert_eq!(rec.count("the answer"), 1, "{}", rec.text());
    }

    // ---- tools and status ------------------------------------------------

    #[test]
    fn a_tool_call_interrupts_prose_without_eating_it() {
        let rec = play(
            false,
            80,
            vec![
                Event::TextDelta("let me check".into()),
                Event::ToolStart {
                    id: "c1".into(),
                    name: "bash".into(),
                    args: r#"{"command":"ls"}"#.into(),
                    of: 1,
                },
                Event::ToolEnd {
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    id: "c1".into(),
                    output: "a.txt".into(),
                    is_error: false,
                    elapsed: None,
                    presentation: None,
                },
            ],
        );

        assert_eq!(rec.count("let me check"), 1, "partial prose was dropped");
        assert_eq!(rec.count("❯ bash"), 1, "{}", rec.text());
        assert_eq!(rec.count("a.txt"), 1, "{}", rec.text());
    }

    /// Feed an event and paint, which is what the loops do — `event` only
    /// marks the live region dirty now, so a test that inspects it has to ask
    /// for the frame the same way production does.
    fn feed(ui: &mut Ui, ev: Event, rec: &mut Recorder) {
        ui.event(ev, rec).unwrap();
        ui.draw_now(rec).unwrap();
    }

    fn start(id: &str, name: &str, of: usize) -> Event {
        Event::ToolStart {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            of,
        }
    }

    fn end(id: &str, output: &str) -> Event {
        Event::ToolEnd {
            output_kind: Default::default(),
            metadata: Default::default(),
            id: id.into(),
            output: output.into(),
            is_error: false,
            elapsed: None,
            presentation: None,
        }
    }

    /// Parallel requests are committed only with their own response, while a
    /// fast pair still does not wait for an earlier slow pair.
    #[test]
    fn parallel_tool_requests_and_responses_stay_paired() {
        let rec = play(
            false,
            80,
            vec![
                start("c1", "sleep", 2),
                start("c2", "sleep", 2),
                end("c2", "slept 5000ms"),
                end("c1", "slept 15000ms"),
            ],
        );

        let text = rec.text();
        let calls: Vec<_> = text.match_indices("• sleep").map(|(at, _)| at).collect();
        let fast = text.find("slept 5000ms").expect(&text);
        let slow = text.find("slept 15000ms").expect(&text);
        assert_eq!(calls.len(), 2, "{text}");
        assert!(calls[0] < fast, "fast response lost its request: {text}");
        assert!(fast < calls[1], "slow request split the fast pair: {text}");
        assert!(calls[1] < slow, "slow response lost its request: {text}");
    }

    #[test]
    fn completed_tool_events_keep_each_duration_on_its_own_call_line() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        feed(&mut ui, start("slow", "bash", 2), &mut rec);
        feed(&mut ui, start("fast", "read", 2), &mut rec);
        for (id, output, is_error, seconds) in [
            ("fast", "not found", true, 30),
            ("slow", "built", false, 90),
        ] {
            feed(
                &mut ui,
                Event::ToolEnd {
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    id: id.into(),
                    output: output.into(),
                    is_error,
                    elapsed: Some(Duration::from_secs(seconds)),
                    presentation: None,
                },
                &mut rec,
            );
            // The durable item arrives later; it must not print the timing twice.
            feed(
                &mut ui,
                Event::Item(Item::ToolResult {
                    id: id.into(),
                    output: output.into(),
                    is_error,
                    elapsed: Some(Duration::from_secs(seconds)),
                    presentation: None,
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    synthetic: None,
                    images: Vec::new(),
                }),
                &mut rec,
            );
        }
        assert_eq!(
            rec.text(),
            "  ✘ 30.0s read\n  ⎿ not found\n  ❯ 1m30s bash\n  ⎿ built"
        );
        assert!(rec.unpaid_shrinks().is_empty(), "{}", rec.trace());
    }

    #[test]
    fn a_finished_call_does_not_wait_for_an_earlier_one() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        for ev in [start("c1", "bash", 2), start("c2", "read", 2)] {
            feed(&mut ui, ev, &mut rec);
        }
        feed(&mut ui, end("c2", "file contents"), &mut rec);

        let text = rec.text();
        assert!(
            !text.contains("❯ bash"),
            "slow request was detached: {text}"
        );
        assert!(text.contains("• read"), "{text}");
        assert!(text.contains("file contents"), "result was held: {text}");
        assert!(!text.contains("ok"), "{text}");

        feed(&mut ui, end("c1", "ok"), &mut rec);
        assert!(rec.text().contains("ok"), "{}", rec.text());
    }

    /// A turn cut short leaves an input already shown but no answer, so the end
    /// of the turn explicitly closes it.
    #[test]
    fn an_unanswered_call_is_still_written_when_the_turn_ends() {
        let rec = play(false, 80, vec![start("c1", "bash", 1)]);

        let text = rec.text();
        assert!(text.contains("⏹ bash"), "the call vanished: {text}");
        assert!(text.contains("(no result)"), "{text}");
    }

    #[test]
    fn retries_are_visible_not_assistant_prose_or_terminal_errors() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        feed(&mut ui, Event::Phase(Phase::AwaitingProvider), &mut rec);
        feed(
            &mut ui,
            Event::Retry {
                attempt: 2,
                max_retries: 3,
                delay: Duration::from_secs(2),
                error: "503 upstream connection refused".into(),
                reset_output: true,
            },
            &mut rec,
        );
        assert!(!rec.text().contains("503 upstream connection refused"));
        assert!(ui.diagnostics.lines(100).iter().any(|line| {
            line.to_string()
                .contains("retry 2/3 in 2s: 503 upstream connection refused")
        }));
        assert!(rec.status().trim_end().ends_with(" ⚠ 1"));
        assert!(rec.status().contains("PROVIDR"));
        assert!(ui.streaming.is_empty());
        assert_eq!(ui.cost.steps, 0);
        feed(&mut ui, Event::TextDelta("recovered".into()), &mut rec);
        feed(&mut ui, assistant("recovered"), &mut rec);
        assert_eq!(rec.count("recovered"), 1);
        assert_eq!(rec.count("retry 2/3"), 0);
    }

    fn provider_retry_boundary(fallback: bool) -> Event {
        if fallback {
            Event::Notice {
                source: "provider_retry".into(),
                message: "switching transport".into(),
            }
        } else {
            Event::Retry {
                attempt: 1,
                max_retries: 5,
                delay: Duration::from_millis(200),
                error: "stream interrupted".into(),
                reset_output: true,
            }
        }
    }

    #[test]
    fn retry_boundaries_seal_partial_markdown_and_start_a_fresh_attempt() {
        for fallback in [false, true] {
            let mut ui = ui(false);
            let mut rec = Recorder::new(100);
            feed(
                &mut ui,
                Event::TextDelta("```text\nfailed partial".into()),
                &mut rec,
            );
            feed(&mut ui, provider_retry_boundary(fallback), &mut rec);
            assert!(ui.md.is_none());
            assert!(ui.streaming.is_empty());
            assert!(!ui.drawn.text);
            assert!(!ui.drawn.reasoning);
            assert!(!ui.attempt_output);
            assert_eq!(rec.count("failed partial"), 1, "{}", rec.text());
            assert_eq!(rec.count("provider attempt failed"), 1);
            feed(&mut ui, Event::TextDelta("**recovered**".into()), &mut rec);
            feed(&mut ui, assistant("**recovered**"), &mut rec);
            assert_eq!(rec.count("recovered"), 1, "{}", rec.text());
            assert!(!rec.text().contains("**recovered**"), "{}", rec.text());
            assert!(
                rec.text().find("failed partial").unwrap()
                    < rec.text().find("provider attempt failed").unwrap()
            );
            assert!(
                rec.text().find("provider attempt failed").unwrap()
                    < rec.text().find("recovered").unwrap()
            );
            assert_eq!(ui.cost.steps, 0);
        }
    }

    #[test]
    fn auxiliary_retries_leave_the_main_attempt_stream_intact() {
        for reasoning in [false, true] {
            for fallback in [false, true] {
                let mut ui = ui(true);
                let mut rec = Recorder::new(100);
                feed(
                    &mut ui,
                    if reasoning {
                        Event::ReasoningDelta("main ".into())
                    } else {
                        Event::TextDelta("```text\nmain ".into())
                    },
                    &mut rec,
                );
                let markdown = ui.md;
                let tail = ui.streaming.clone();
                feed(
                    &mut ui,
                    if fallback {
                        Event::Notice {
                            source: "provider_retry_auxiliary".into(),
                            message: "switching auxiliary transport".into(),
                        }
                    } else {
                        Event::Retry {
                            attempt: 1,
                            max_retries: 5,
                            delay: Duration::from_millis(200),
                            error: "auxiliary stream interrupted".into(),
                            reset_output: false,
                        }
                    },
                    &mut rec,
                );
                assert_eq!(ui.md, markdown);
                assert_eq!(ui.streaming, tail);
                assert!(ui.drawn.started(reasoning));
                assert!(ui.attempt_output);
                assert_eq!(rec.count("provider attempt failed"), 0);
                feed(
                    &mut ui,
                    if reasoning {
                        Event::ReasoningDelta("answer".into())
                    } else {
                        Event::TextDelta("answer\n```".into())
                    },
                    &mut rec,
                );
                feed(
                    &mut ui,
                    if reasoning {
                        reasoning_item("main answer")
                    } else {
                        assistant("```text\nmain answer\n```")
                    },
                    &mut rec,
                );
                assert_eq!(rec.count("main answer"), 1, "{}", rec.text());
                assert_eq!(rec.count("provider attempt failed"), 0);
                assert!(ui.diagnostics.lines(100).iter().any(|line| {
                    line.to_string().contains(if fallback {
                        "switching auxiliary transport"
                    } else {
                        "auxiliary stream interrupted"
                    })
                }));
            }
        }
    }

    #[test]
    fn retry_boundaries_do_not_suppress_unstreamed_successful_items() {
        for fallback in [false, true] {
            let rec = play(
                true,
                100,
                vec![
                    Event::ReasoningDelta("failed reasoning".into()),
                    Event::TextDelta("failed prose".into()),
                    provider_retry_boundary(fallback),
                    reasoning_item("successful reasoning"),
                    assistant("successful prose"),
                ],
            );
            for text in [
                "failed reasoning",
                "failed prose",
                "successful reasoning",
                "successful prose",
            ] {
                assert_eq!(rec.count(text), 1, "{}", rec.text());
            }
            assert_eq!(rec.count("provider attempt failed"), 1, "{}", rec.text());
        }
    }

    #[test]
    fn retry_boundaries_label_visible_reasoning_but_not_hidden_or_empty_output() {
        for fallback in [false, true] {
            let rec = play(
                true,
                100,
                vec![
                    Event::ReasoningDelta("failed reasoning\n".into()),
                    provider_retry_boundary(fallback),
                    Event::ReasoningDelta("fresh reasoning".into()),
                    reasoning_item("fresh reasoning"),
                ],
            );
            assert_eq!(rec.count("failed reasoning"), 1, "{}", rec.text());
            assert_eq!(rec.count("fresh reasoning"), 1, "{}", rec.text());
            assert_eq!(rec.count("provider attempt failed"), 1, "{}", rec.text());
            let rec = play(
                false,
                100,
                vec![
                    Event::ReasoningDelta("hidden reasoning".into()),
                    Event::TextDelta(" \n".into()),
                    provider_retry_boundary(fallback),
                    provider_retry_boundary(fallback),
                    assistant("successful prose"),
                ],
            );
            assert_eq!(rec.count("provider attempt failed"), 0, "{}", rec.text());
            assert_eq!(rec.count("hidden reasoning"), 0, "{}", rec.text());
            assert_eq!(rec.count("successful prose"), 1, "{}", rec.text());
        }
    }

    #[test]
    fn switch_countdown_obeys_flicker_guard_ticks_reverse_and_parses_handoff_header() {
        use bruh_core::switching::{COUNTDOWN_DELAY, SwitchPhase, SwitchProgress};
        let t0 = Instant::now();
        let state = SwitchUiState {
            progress: switch(Some(SwitchProgress {
                phase: SwitchPhase::Closing,
                target_id: "s0123456789ab".into(),
                target_label: "Auth refactor".into(),
                remaining_ms: 10_000,
                total_ms: 10_000,
                processes: 2,
                active_agents: 0,
                error: None,
            })),
            anchored_at: t0,
            closing_started: Some(t0),
        };
        // Hidden before the 300 ms flicker guard.
        assert!(state.banner(t0 + Duration::from_millis(150)).is_none());
        // Visible after 300 ms with reverse countdown.
        let b1 = state
            .banner(t0 + COUNTDOWN_DELAY + Duration::from_millis(200))
            .unwrap();
        assert!(b1.contains("switching to Auth refactor"), "{b1}");
        assert!(b1.contains("2 background jobs"), "{b1}");
        assert!(b1.contains("(10s)"), "{b1}");
        assert!(b1.contains("Esc to kill now"), "{b1}");
        let b2 = state.banner(t0 + Duration::from_secs(4)).unwrap();
        assert!(b2.contains("(6s)"), "{b2}");
        let b3 = state.banner(t0 + Duration::from_secs(10)).unwrap();
        assert!(b3.contains("finishing…"), "{b3}");

        let hdr =
            agents::header("[session handoff from Auth refactor (s0123456789ab)]\nCheck refresh.")
                .unwrap();
        assert_eq!(hdr.from, "Auth refactor (s0123456789ab)");
        assert_eq!(hdr.body, "Check refresh.");
    }

    #[test]
    fn auxiliary_progress_is_visible_without_becoming_assistant_prose() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        // The ways the host ends idle auxiliary work: its last progress, the
        // action that ran it finishing, or a failure.
        for finish in [
            Event::Progress {
                purpose: "compaction".into(),
                completed: 100,
                total: 100,
            },
            Event::ActionFinished {
                action: bruh_core::action::PendingAction {
                    id: 1,
                    generation: 0,
                    action: bruh_core::action::Action::Compact,
                    running: true,
                },
                result: Ok(bruh_core::action::Outcome::Compact(
                    bruh_core::compaction::Outcome::NothingToCompact,
                )),
                elapsed: Duration::from_millis(5),
            },
            Event::Error("summary failed".into()),
        ] {
            feed(
                &mut ui,
                Event::Progress {
                    purpose: "compaction".into(),
                    completed: 25,
                    total: 100,
                },
                &mut rec,
            );
            assert!(ui.progress.as_deref().unwrap().contains("compaction: 25%"));
            assert!(ui.progress.as_deref().unwrap().contains("Esc to cancel"));
            assert!(ui.streaming.is_empty());
            assert!(
                rec.live_rows
                    .iter()
                    .any(|row| row.contains("compaction: 25%"))
            );
            feed(&mut ui, finish, &mut rec);
            assert!(ui.progress.is_none());
        }
    }

    #[test]
    fn the_status_line_follows_the_machine() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(&mut ui, Event::Phase(Phase::AwaitingProvider), &mut rec);
        assert!(rec.status().contains("PROVIDR"), "{}", rec.status());

        feed(&mut ui, Event::Phase(Phase::RunningTools), &mut rec);
        assert!(rec.status().contains("TOOLCLL"), "{}", rec.status());

        feed(&mut ui, Event::Phase(Phase::Idle), &mut rec);
        assert!(!rec.status().contains("PROVIDR"), "{}", rec.status());
        assert!(rec.status().contains("gpt-5.6-sol"), "{}", rec.status());
    }

    #[tokio::test]
    async fn a_palette_update_repaints_the_status_bar_immediately() {
        let initial = Palette::default();
        let (updates, receiver) = tokio::sync::watch::channel(initial.clone());
        let mut ui = ui(false);
        ui.palette = receiver;
        let mut rec = Recorder::new(80);
        ui.draw(&mut rec).unwrap();
        let paints = rec.ops.len();

        let mut changed = initial;
        changed.status.background = [1, 2, 3];
        changed.status.model_background = [4, 5, 6];
        changed.state.waiting.background = [7, 8, 9];
        updates.send(changed).unwrap();
        let news = ui.palette.changed().await;
        ui.palette_news(news, &mut rec).unwrap();

        assert!(rec.ops.len() > paints, "the update did not repaint");
        let status = ui.status_line(80);
        assert_eq!(
            status.spans[0].style.bg,
            Some(ratatui::style::Color::Rgb(7, 8, 9))
        );
        assert_eq!(
            status.spans[2].style.bg,
            Some(ratatui::style::Color::Rgb(4, 5, 6))
        );
        assert_eq!(
            status.spans.last().unwrap().style.bg,
            Some(ratatui::style::Color::Rgb(1, 2, 3))
        );
    }

    #[tokio::test]
    async fn a_palette_update_recolours_live_markdown_code() {
        let initial = Palette::default();
        let (updates, receiver) = tokio::sync::watch::channel(initial.clone());
        let mut ui = ui(false);
        ui.palette = receiver;
        let mut rec = Recorder::new(80);
        feed(&mut ui, Event::TextDelta("`code".into()), &mut rec);
        assert!(
            rec.head_styles()
                .iter()
                .any(|row| row.contains("[c:Green code]")),
            "{:?}",
            rec.head_styles()
        );

        let cached_rows = ui.transcript.doc(ui.md.unwrap()).tail_rows().as_ptr();
        let mut changed = initial;
        changed.markdown.code = Some([166, 226, 46]);
        updates.send(changed).unwrap();
        let news = ui.palette.changed().await;
        ui.palette_news(news, &mut rec).unwrap();
        assert_eq!(
            ui.transcript.doc(ui.md.unwrap()).tail_rows().as_ptr(),
            cached_rows
        );

        assert!(
            rec.head_styles()
                .iter()
                .any(|row| row.contains("[c:Rgb(166, 226, 46) code]")),
            "{:?}",
            rec.head_styles()
        );
    }

    #[tokio::test]
    async fn turn_backgrounds_survive_streaming_tools_reload_and_rebuild() {
        use ratatui::style::Color;
        let initial = Palette::default();
        let user = initial.turns.user[0];
        let colour = |[r, g, b]: [u8; 3]| Some(Color::Rgb(r, g, b));
        let (updates, receiver) = tokio::sync::watch::channel(initial.clone());
        let mut ui = ui(true);
        ui.palette = receiver;
        let mut rec = Recorder::new(24);
        ui.event(Event::Item(Item::user("question")), &mut rec)
            .unwrap();
        let bruh = ui.bruh_background().unwrap();
        ui.stream(
            &mut rec,
            "**first** paragraph\n\n```rust\nlet value = 1;\nlet next",
        )
        .unwrap();
        assert!(
            ui.head_rows(12)
                .iter()
                .all(|line| line.style.bg == colour(bruh))
        );

        let mut changed = initial;
        changed.turns.user = vec![[1, 2, 3], [4, 5, 6]];
        changed.turns.bruh = vec![[7, 8, 9], [10, 11, 12]];
        updates.send(changed).unwrap();
        let news = ui.palette.changed().await;
        ui.palette_news(news, &mut rec).unwrap();
        assert!(
            ui.head_rows(12)
                .iter()
                .all(|line| line.style.bg == colour(bruh))
        );
        ui.stream(&mut rec, " = 2;\n```\n").unwrap();
        ui.stream_reasoning(&mut rec, "thinking across a soft wrap and a hard\nbreak")
            .unwrap();
        assert!(
            ui.head_rows(12)
                .iter()
                .all(|line| line.style.bg == colour(bruh))
        );
        assert!(
            ui.head_rows(12)[0]
                .style
                .add_modifier
                .contains(Modifier::DIM)
        );
        ui.event(
            Event::ToolStart {
                id: "c".into(),
                name: "bash".into(),
                args: "echo output".into(),
                of: 1,
            },
            &mut rec,
        )
        .unwrap();
        let (live, caret) = ui.live_rows(24, LIVE_MAX, 0);
        assert_eq!(
            live.iter()
                .find(|line| line.to_string().contains("bash"))
                .unwrap()
                .style
                .bg,
            colour(bruh)
        );
        assert!(
            live[caret.1 as usize].style.bg.is_none(),
            "the prompt must stay unshaded"
        );
        ui.event(
            Event::ToolEnd {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: "c".into(),
                output: "output".into(),
                is_error: false,
                elapsed: None,
                presentation: None,
            },
            &mut rec,
        )
        .unwrap();
        ui.event(
            Event::Notice {
                source: "runtime".into(),
                message: "aside".into(),
            },
            &mut rec,
        )
        .unwrap();
        ui.finish_turn_work("done").unwrap();
        let snapshot = ui.transcript.render(80);
        for text in [
            "BRUH · 1",
            "first paragraph",
            "let value",
            "let next",
            "thinking",
            "break",
            "bash",
            "output",
            "done ·",
        ] {
            let line = snapshot
                .iter()
                .find(|line| line.to_string().contains(text))
                .unwrap();
            assert_eq!(line.style.bg, colour(bruh), "{text}: {line:?}");
        }
        assert_eq!(
            snapshot
                .iter()
                .find(|line| line.to_string() == "> question")
                .unwrap()
                .style
                .bg,
            colour(user)
        );
        assert!(
            !snapshot
                .iter()
                .any(|line| line.to_string().contains("aside"))
        );
        assert!(
            ui.diagnostics
                .lines(80)
                .iter()
                .any(|line| line.to_string().contains("aside"))
        );
        for width in [9, 40, 120] {
            rec.width = width;
            ui.refit(&mut rec).unwrap();
            assert_eq!(ui.conversation.turn, 1);
            assert_eq!(ui.transcript.render(80), snapshot);
            assert!(ui.transcript.render(width).iter().all(|line| {
                line.style.bg.is_none()
                    || line.style.bg == colour(user)
                    || line.style.bg == colour(bruh)
            }));
        }
        ui.event(Event::Item(Item::user("next question")), &mut rec)
            .unwrap();
        ui.stream(&mut rec, "next answer").unwrap();
        assert_eq!(ui.conversation.turn, 2);
        assert!(
            ui.head_rows(12)
                .iter()
                .all(|line| line.style.bg == colour([10, 11, 12]))
        );
        ui.flush_streaming().unwrap();
        let history = ui.transcript.render(80);
        assert_eq!(
            history
                .iter()
                .find(|line| line.to_string() == "> next question")
                .unwrap()
                .style
                .bg,
            colour([4, 5, 6])
        );
        assert_eq!(
            history
                .iter()
                .find(|line| line.to_string() == "next answer")
                .unwrap()
                .style
                .bg,
            colour([10, 11, 12])
        );
        assert_eq!(&history[..snapshot.len()], snapshot);
    }

    #[test]
    fn a_pending_line_is_flushed_before_the_turn_footer() {
        // A short reply with no trailing newline sits in the live tail. Usage
        // must settle it before the aggregate footer reaches scrollback.
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        ui.start_turn_work();
        feed(
            &mut ui,
            Event::TextDelta("Hi! How can I help?".into()),
            &mut rec,
        );
        feed(
            &mut ui,
            Event::Usage {
                usage: Usage {
                    input: 1_200,
                    output: 56,
                    ..Default::default()
                },
                elapsed: Duration::from_millis(1_800),
                ttft: Some(Duration::from_millis(3)),
                thinking: Vec::new(),
            },
            &mut rec,
        );
        ui.finish_turn_work("done").unwrap();
        ui.draw_now(&mut rec).unwrap();

        let text = rec
            .scrollback
            .iter()
            .position(|l| l.contains("Hi! How can I help?"));
        let cost = rec.scrollback.iter().position(|l| l.contains("1.2k new"));
        assert!(
            text < cost,
            "cost line landed above the reply: {:?}",
            rec.scrollback
        );
    }

    pub(super) fn recovery(items: Vec<Item>) -> link::Recovery {
        let cost = cost_of(&[Usage {
            input: 1200,
            output: 30,
            ..Default::default()
        }]);
        let settings = bruh_web::proto_conv::settings_to_proto(&bruh_core::action::Settings {
            provider: ProviderId::default_instance("openai-compat"),
            model: "recovered-model".into(),
            effort: Some("high".into()),
        });
        link::Recovery {
            switch_from: None,
            switched_to: None,
            reloaded: false,
            items: entries(&items),
            human_turns: 8,
            status: pb::AgentStatus {
                provider: settings.provider,
                model: settings.model,
                effort: settings.effort.unwrap_or_default(),
                cwd: "/remote/project".into(),
                cost: cost.into(),
                phase: pb::Phase::AwaitingProvider.into(),
                ..Default::default()
            },
            context_files: vec!["/remote/project/AGENTS.md".into()],
            context_measured: false,
            running_turn: Some(42),
            streaming_text: String::new(),
            streaming_reasoning: String::new(),
            title: Some("Recovered session".into()),
            title_revision: 9,
            applied: None,
            reconnected: None,
            earlier: None,
        }
    }

    #[test]
    fn recovery_replaces_native_history_pending_rows_and_streaming_tails() {
        let mut ui = ui(true);
        let mut rec = Recorder::new(100);
        ui.input.insert_str("keep this draft");
        ui.input.left();
        let cursor = ui.input.cursor();
        ui.event(Event::Item(Item::user("stale question")), &mut rec)
            .unwrap();
        ui.event(start("old-call", "stale_tool", 1), &mut rec)
            .unwrap();
        ui.event(
            Event::ReasoningDelta("stale reasoning\nstale tail".into()),
            &mut rec,
        )
        .unwrap();
        ui.event(
            Event::TextDelta("stale paragraph\n\nstale live prose".into()),
            &mut rec,
        )
        .unwrap();
        ui.draw_now(&mut rec).unwrap();
        assert!(rec.text().contains("stale paragraph"));
        assert!(
            rec.live_rows
                .iter()
                .any(|line| line.contains("stale live prose"))
        );

        let mut snapshot = recovery(vec![
            Item::user("current question"),
            Item::assistant("current answer"),
        ]);
        snapshot.streaming_reasoning = "recovered reasoning\n".into();
        snapshot.streaming_text = "recovered partial".into();
        ui.recover(snapshot, 100).unwrap();
        assert!(ui.rebuild_requested);
        assert_eq!(ui.input.text(), "keep this draft");
        assert_eq!(ui.input.cursor(), cursor);
        assert_eq!(ui.running_turn, Some(42));
        assert_eq!(ui.status.phase, pb::Phase::AwaitingProvider);
        assert_eq!(ui.status.model, "recovered-model");
        assert_eq!(ui.status.effort, "high");
        assert_eq!(ui.status.input, 1200);
        assert_eq!(ui.status.output, 30);
        assert_eq!(ui.cost.context, 1200);
        assert!(!ui.context_known);
        assert_eq!(ui.conversation.turn, 8);
        assert_eq!(ui.pwd, "/remote/project");
        assert_eq!(ui.session_name.as_deref(), Some("Recovered session"));
        assert_eq!(ui.session_name_revision, 9);
        assert!(!ui.tool_transcript.has_pending());
        ui.refit(&mut rec).unwrap();
        let shown = format!("{}\n{}", rec.text(), rec.live_rows.join("\n"));
        assert!(!shown.contains("stale"), "{shown}");
        for text in [
            "current question",
            "current answer",
            "recovered reasoning",
            "recovered partial",
            "AGENTS.md",
        ] {
            assert!(shown.contains(text), "missing {text}: {shown}");
        }
        assert!(ui.pending.is_empty());
        assert!(!ui.rebuild_requested);

        ui.event(Event::TextDelta(" continued".into()), &mut rec)
            .unwrap();
        ui.event(
            Event::Item(Item::assistant("recovered partial continued")),
            &mut rec,
        )
        .unwrap();
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.text().matches("recovered partial continued").count(), 1);
    }

    #[test]
    fn a_failed_session_selection_is_visible_without_failing_the_current_turn() {
        let mut ui = ui(false);
        ui.running_turn = Some(4);
        ui.cost = cost_of(&[Usage {
            input: 512,
            cached_input: 13,
            cache_write: 5,
            output: 8,
            reasoning: 0,
        }]);
        ui.input.insert_str("current sessions draft");
        ui.input.left();
        let cursor = ui.input.cursor();
        let cost = ui.cost.clone();
        let history = ui.transcript.len();
        ui.fold_event(
            Event::Notice {
                source: "session".into(),
                message:
                    "could not open the session: it is open in another bruh process\nfull cause"
                        .into(),
            },
            100,
        )
        .unwrap();
        assert_eq!(
            ui.message.as_deref(),
            Some("could not open the session: it is open in another bruh process")
        );
        assert_eq!(ui.running_turn, Some(4));
        assert!(ui.turn_failed.is_none());
        assert_eq!(ui.input.text(), "current sessions draft");
        assert_eq!(ui.input.cursor(), cursor);
        assert_eq!(
            (
                ui.cost.steps,
                ui.cost.fresh_input,
                ui.cost.cached_input,
                ui.cost.cache_write,
                ui.cost.output,
                ui.cost.context
            ),
            (
                cost.steps,
                cost.fresh_input,
                cost.cached_input,
                cost.cache_write,
                cost.output,
                cost.context
            ),
        );
        assert_eq!(ui.transcript.len(), history);
    }

    #[test]
    fn session_switches_restore_each_sessions_draft_caret_and_editor_history() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jsonl");
        let b = dir.path().join("b.jsonl");
        // Each session's queue, as the connection shows it once switched.
        let a_queue: Arc<dyn link::Queue> = Arc::new(fake::Queue::with(Some(&a), None));
        let b_queue: Arc<dyn link::Queue> = Arc::new(fake::Queue::with(Some(&b), None));
        let mut ui = ui(false);
        ui.inbox = a_queue.clone();
        ui.input.insert_str("submitted in A");
        assert_eq!(ui.input.submit().as_deref(), Some("submitted in A"));
        ui.input.insert_str("draft in A 界");
        ui.input.left();
        let a_cursor = ui.input.cursor();
        ui.message = Some("old session feedback".into());
        ui.previous_dir = Some("/old/previous".into());

        let switch = |previous| {
            let mut next = recovery(Vec::new());
            next.switch_from = Some(previous);
            next.running_turn = None;
            next.status.phase = pb::Phase::Idle.into();
            next
        };
        ui.inbox = b_queue.clone();
        ui.recover(switch(a.clone()), 100).unwrap();
        assert!(ui.input.is_empty());
        assert!(ui.message.is_none());
        assert!(ui.previous_dir.is_none());
        ui.input.history_prev();
        assert!(ui.input.is_empty(), "A's editor history leaked into B");
        ui.input.insert_str("submitted in B");
        assert_eq!(ui.input.submit().as_deref(), Some("submitted in B"));
        ui.input.insert_str("draft in B");
        ui.input.left();
        let b_cursor = ui.input.cursor();

        ui.inbox = a_queue.clone();
        ui.recover(switch(b.clone()), 100).unwrap();
        assert_eq!(ui.input.text(), "draft in A 界");
        assert_eq!(ui.input.cursor(), a_cursor);
        ui.input.history_prev();
        assert_eq!(ui.input.text(), "submitted in A");
        ui.input.history_next();
        assert_eq!(ui.input.text(), "draft in A 界");
        assert_eq!(ui.input.cursor(), a_cursor);

        ui.inbox = b_queue.clone();
        ui.recover(switch(a), 100).unwrap();
        assert_eq!(ui.input.text(), "draft in B");
        assert_eq!(ui.input.cursor(), b_cursor);
        ui.input.history_prev();
        assert_eq!(ui.input.text(), "submitted in B");
        ui.input.history_next();
        assert_eq!(ui.input.text(), "draft in B");
        assert_eq!(ui.input.cursor(), b_cursor);
    }

    #[test]
    fn recovery_preserves_outstanding_remote_calls_for_their_later_results() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        let mut snapshot = recovery(vec![
            Item::user("run the command"),
            Item::ToolCall {
                id: "recovered-call".into(),
                name: "bash".into(),
                args: r#"{"command":"echo recovered"}"#.into(),
                opaque: None,
            },
        ]);
        snapshot.status.phase = pb::Phase::RunningTools.into();
        ui.recover(snapshot, 100).unwrap();
        assert!(ui.tool_transcript.has_pending());
        ui.refit(&mut rec).unwrap();
        assert!(
            rec.live_rows
                .iter()
                .any(|line| line.contains("echo recovered"))
        );
        ui.event(end("recovered-call", "command finished"), &mut rec)
            .unwrap();
        ui.draw_now(&mut rec).unwrap();
        assert!(!ui.tool_transcript.has_pending());
        assert_eq!(rec.text().matches("echo recovered").count(), 1);
        assert!(rec.text().contains("command finished"));
        assert!(!rec.text().contains("no result"));
    }

    #[tokio::test]
    async fn panels_apply_recovery_before_acknowledging_and_accept_later_news() {
        let mut ui = ui(false);
        let (root, mut news) = scripted();
        ui.root = Some(root);
        let (recoveries, rx) = tokio::sync::mpsc::unbounded_channel();
        ui.recoveries = Some(rx);
        let (mut keys, _key_tx) = keys::Keys::scripted();
        news.event(Event::TextDelta("obsolete queued text".into()));
        let (applied, mut acknowledged) = tokio::sync::oneshot::channel();
        let mut snapshot = recovery(vec![Item::user("current question")]);
        snapshot.streaming_text = "recovered partial".into();
        snapshot.applied = Some(applied);
        recoveries.send(snapshot).unwrap();
        assert!(matches!(
            ui.panel_wake(&mut keys, 100).await.unwrap(),
            PanelWake::Turn
        ));
        assert_eq!(acknowledged.try_recv(), Ok(()));
        assert!(ui.root.as_mut().unwrap().news.try_recv().is_err());
        assert!(ui.rebuild_requested);
        news.event(Event::TextDelta(" plus later news".into()));
        assert!(matches!(
            ui.panel_wake(&mut keys, 100).await.unwrap(),
            PanelWake::Turn
        ));
        let mut rec = Recorder::new(100);
        ui.refit(&mut rec).unwrap();
        let shown = format!("{}\n{}", rec.text(), rec.live_rows.join("\n"));
        assert!(
            shown.contains("recovered partial plus later news"),
            "{shown}"
        );
        assert!(!shown.contains("obsolete"), "{shown}");
    }

    #[tokio::test]
    async fn main_loop_receives_and_rebuilds_a_remote_recovery() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        ui.event(Event::TextDelta("obsolete live text".into()), &mut rec)
            .unwrap();
        let (recoveries, rx) = tokio::sync::mpsc::unbounded_channel();
        ui.recoveries = Some(rx);
        let (mut keys, key_tx) = keys::Keys::scripted();
        let (applied, acknowledged) = tokio::sync::oneshot::channel();
        let mut snapshot = recovery(vec![
            Item::user("recovered question"),
            Item::assistant("recovered answer"),
        ]);
        snapshot.running_turn = None;
        snapshot.status.phase = pb::Phase::Idle.into();
        snapshot.applied = Some(applied);
        recoveries.send(snapshot).unwrap();
        let producer = async move {
            acknowledged.await.unwrap();
            key_tx
                .send(Ok(TermEvent::Key(KeyEvent::new(
                    KeyCode::Char('d'),
                    KeyModifiers::CONTROL,
                ))))
                .unwrap();
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                ui.interact(&mut rec, &mut keys, RootLocation::Attached),
                producer
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(rec.text().contains("recovered answer"));
        assert!(!rec.text().contains("obsolete"));
        assert!(!ui.rebuild_requested);
    }

    /// Plugin statuses that a test changes while the terminal is idle.
    struct Statuses {
        statuses: std::sync::Mutex<Vec<bruh_proto::pb::PluginStatusInfo>>,
        updates: tokio::sync::watch::Sender<u64>,
    }

    impl link::CommandSource for Statuses {
        fn names(&self) -> Vec<String> {
            Vec::new()
        }
        fn prepare(&self, _: &str) -> Result<Option<bruh_proto::pb::SendResponse>> {
            Ok(None)
        }
        fn statuses(&self) -> Vec<bruh_proto::pb::PluginStatusInfo> {
            self.statuses.lock().unwrap().clone()
        }
        fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
            self.updates.subscribe()
        }
    }

    /// A plugin's status changes with nothing else happening (no turn, no
    /// key, no timer): the status bar shows it without waiting for some
    /// other repaint.
    #[tokio::test]
    async fn a_plugin_status_that_changes_while_idle_is_shown() {
        use bruh_proto::pb;
        let status = |state: pb::PluginStateKind| pb::PluginStatusInfo {
            label: "goal".into(),
            description: "test the change".into(),
            state: state.into(),
            ..Default::default()
        };
        let statuses = Arc::new(Statuses {
            statuses: std::sync::Mutex::new(vec![status(pb::PluginStateKind::Working)]),
            updates: tokio::sync::watch::channel(0).0,
        });
        let mut ui = ui(false);
        ui.commands = statuses.clone();
        let frames = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut rec = Recorder::new(100);
        rec.frames = Some(frames.clone());
        let (mut keys, key_tx) = keys::Keys::scripted();
        let shown = |frames: &std::sync::Mutex<Vec<Vec<String>>>| {
            frames
                .lock()
                .unwrap()
                .iter()
                .any(|rows| rows.iter().any(|row| row.contains("goal paused")))
        };
        let producer = {
            let frames = frames.clone();
            async move {
                // Idle: the first frame is drawn, then nothing happens.
                while frames.lock().unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                *statuses.statuses.lock().unwrap() = vec![status(pb::PluginStateKind::Paused)];
                statuses.updates.send_modify(|version| *version += 1);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !shown(&frames) && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let painted = shown(&frames);
                key_tx
                    .send(Ok(TermEvent::Key(KeyEvent::new(
                        KeyCode::Char('d'),
                        KeyModifiers::CONTROL,
                    ))))
                    .unwrap();
                painted
            }
        };
        let (result, painted) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                ui.interact(&mut rec, &mut keys, RootLocation::Attached),
                producer
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(painted, "the status bar never showed the paused goal");
    }

    fn press(ui: &mut Ui, c: char) -> Action {
        ui.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    /// Quitting mid-turn beside a daemon asks, and only the answer acts.
    #[test]
    fn the_quit_question_takes_b_s_and_c() {
        let mut ui = ui(false);
        ui.quit_prompt = true;
        assert!(matches!(press(&mut ui, 'x'), Action::Message(_)));
        assert!(ui.quit_prompt, "a stray key answers nothing");
        assert!(matches!(press(&mut ui, 'B'), Action::QuitBackground));
        assert!(!ui.quit_prompt);

        ui.quit_prompt = true;
        assert!(matches!(press(&mut ui, 's'), Action::QuitStop));
        ui.quit_prompt = true;
        assert!(matches!(press(&mut ui, 'c'), Action::Message(_)));
        assert!(!ui.quit_prompt);
        ui.quit_prompt = true;
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            Action::Message(_)
        ));
        assert!(!ui.quit_prompt, "Esc cancels");
    }

    /// Without a daemon there is nothing to hand a turn to: no question.
    #[tokio::test]
    async fn the_background_is_offered_only_beside_a_daemon() {
        let mut ui = ui(false);
        assert!(!ui.background_possible().await);
        ui.opts.daemon = Some(Arc::new(|| Box::pin(async { true })));
        assert!(ui.background_possible().await);
        ui.opts.daemon = Some(Arc::new(|| Box::pin(async { false })));
        assert!(!ui.background_possible().await);
    }

    /// A host's suspend ends the terminal without stopping the turn: the
    /// root's loop is told to suspend, and the terminal reports it.
    #[tokio::test]
    async fn a_suspend_request_leaves_the_turn_running() {
        let mut ui = ui(false);
        let (root, _news) = scripted();
        let suspended = root.suspender();
        ui.root = Some(root);
        ui.running_turn = Some(1);
        let (exit, requests) = exit_channel();
        ui.opts.exit = Some(requests);
        exit.send(Some(ExitRequest::Suspend)).unwrap();
        let mut rec = Recorder::new(100);
        let (mut keys, _key_tx) = keys::Keys::scripted();
        tokio::time::timeout(
            Duration::from_secs(2),
            ui.interact(&mut rec, &mut keys, RootLocation::Embedded),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(suspended.load(std::sync::atomic::Ordering::SeqCst));
        assert!(ui.root.is_none(), "the handle went with the suspension");
        assert!(ui.final_session().suspended);
    }

    /// A stop request is what Esc-then-quit is: it asks the turn to stop and
    /// waits for its end, and suspends nothing.
    #[tokio::test]
    async fn a_stop_request_stops_the_turn() {
        let mut ui = ui(false);
        let (root, news) = scripted();
        let suspended = root.suspender();
        ui.root = Some(root);
        ui.running_turn = Some(1);
        let (exit, requests) = exit_channel();
        ui.opts.exit = Some(requests);
        exit.send(Some(ExitRequest::Stop)).unwrap();
        let mut rec = Recorder::new(100);
        let (mut keys, _key_tx) = keys::Keys::scripted();
        let ended = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            news.send(ended_news(
                None,
                Some(Vec::new()),
                Phase::Idle,
                Default::default(),
            ));
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                ui.interact(&mut rec, &mut keys, RootLocation::Embedded),
                ended
            )
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(!suspended.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!ui.final_session().suspended);
    }

    /// A panel over a running turn still learns what the turn does: its phase
    /// and spend reach the UI's state while the panel owns the screen.
    #[tokio::test]
    async fn a_panel_over_a_turn_keeps_folding_its_events() {
        let mut ui = ui(false);
        let (root, news) = scripted();
        ui.root = Some(root);
        let mut tx = news;
        let (mut keys, key_tx) = keys::Keys::scripted();

        tx.send(link::News::Started(1));
        tx.event(Event::Phase(Phase::RunningTools));
        tx.event(Event::Usage {
            usage: Usage {
                input: 1200,
                output: 30,
                ..Default::default()
            },
            elapsed: Duration::from_millis(5),
            ttft: None,
            thinking: Vec::new(),
        });
        assert!(matches!(
            ui.panel_wake(&mut keys, 80).await.unwrap(),
            PanelWake::Turn
        ));
        assert_eq!(ui.running_turn, Some(1));
        assert_eq!(ui.status.phase, pb::Phase::RunningTools);
        assert_eq!(
            crate::tokens::input(&ui.cost),
            1200,
            "both queued events were folded"
        );
        assert!(!ui.pending.is_empty(), "rows wait for the primary screen");

        key_tx
            .send(Ok(TermEvent::Key(KeyEvent::from(KeyCode::Down))))
            .unwrap();
        assert!(matches!(
            ui.panel_wake(&mut keys, 80).await.unwrap(),
            PanelWake::Terminal(Some(Ok(TermEvent::Key(_))))
        ));

        // No root loop: a panel waits for keys alone.
        ui.root = None;
        key_tx
            .send(Ok(TermEvent::Key(KeyEvent::from(KeyCode::Up))))
            .unwrap();
        assert!(matches!(
            ui.panel_wake(&mut keys, 80).await.unwrap(),
            PanelWake::Terminal(_)
        ));
    }

    #[test]
    fn diagnostics_shortcut_preserves_the_draft_and_caret() {
        let mut ui = ui(false);
        ui.input.insert_str("keep this draft");
        ui.input.left();
        let cursor = ui.input.cursor();
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)),
            Action::Diagnostics
        ));
        assert_eq!(ui.input.text(), "keep this draft");
        assert_eq!(ui.input.cursor(), cursor);
        assert!(matches!(Ui::command(":diagnostics"), Action::Diagnostics));
        ui.input.clear();
        ui.input.insert_str(":diag");
        ui.complete_command();
        assert_eq!(ui.input.text(), ":diagnostics");
        assert!(ui.inbox.is_empty());
    }

    #[tokio::test]
    async fn panels_receive_frontend_diagnostics_without_painting_chat() {
        let mut ui = ui(false);
        let (notices, pending) = tokio::sync::mpsc::unbounded_channel();
        ui.opts.notices = Some(pending);
        let (mut keys, _key_tx) = keys::Keys::scripted();
        notices.send("configuration rejected".into()).unwrap();
        assert!(matches!(
            ui.panel_wake(&mut keys, 80).await.unwrap(),
            PanelWake::Turn
        ));
        ui.selection_saves =
            selection::Saves::new(Some(Arc::new(|_, _, _| anyhow::bail!("disk full"))));
        ui.selection_saves.push(bruh_core::action::Settings {
            provider: ProviderId::default_instance("openai-compat"),
            model: "model".into(),
            effort: None,
        });
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), ui.panel_wake(&mut keys, 80))
                .await
                .unwrap()
                .unwrap(),
            PanelWake::Turn
        ));
        let text = ui
            .diagnostics
            .lines(100)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("configuration rejected"));
        assert!(text.contains("selection not saved: disk full"));
        assert!(ui.pending.is_empty());
        assert!(ui.transcript.render(80).is_empty());
    }

    #[test]
    fn diagnostics_stay_out_of_rebuilt_chat_but_command_and_tool_output_remain() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(100);
        feed(
            &mut ui,
            Event::Notice {
                source: "runtime".into(),
                message: "runtime-notice".into(),
            },
            &mut rec,
        );
        feed(
            &mut ui,
            Event::Notice {
                source: "command".into(),
                message: "command-output".into(),
            },
            &mut rec,
        );
        feed(&mut ui, start("c", "bash", 1), &mut rec);
        feed(
            &mut ui,
            Event::ToolEnd {
                id: "c".into(),
                output: "tool-error".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: true,
                presentation: None,
            },
            &mut rec,
        );
        feed(&mut ui, Event::Error("provider-error".into()), &mut rec);
        ui.notice("config-warning".into(), &mut rec).unwrap();
        for width in [1, 12, 80, 120] {
            assert!(ui.status_line(width).width() <= width);
            let text = ui
                .transcript
                .render(width)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("");
            for diagnostic in ["runtime-notice", "provider-error", "config-warning"] {
                assert!(!text.contains(diagnostic), "{text}");
            }
        }
        let text = rec.text();
        assert!(text.contains("command-output"));
        assert!(text.contains("tool-error"));
        assert!(rec.status().trim_end().ends_with(" ! 3"));
    }

    #[test]
    fn a_failed_turn_names_its_reason_above_the_footer() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(120);
        feed(&mut ui, Event::Item(Item::user("question")), &mut rec);
        ui.start_turn_work();
        ui.turn_ended(
            ended(
                Some("provider: stream closed\nfull wire detail".into()),
                None,
                Phase::Idle,
                ui.cost.clone(),
            ),
            120,
        )
        .unwrap();
        ui.draw_now(&mut rec).unwrap();
        let rebuilt = ui
            .transcript
            .render(120)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        for text in [rec.text(), rebuilt] {
            let reason = text.find("error: provider: stream closed").expect(&text);
            let footer = text.find("failed").expect(&text);
            assert!(reason < footer, "{text}");
            assert_eq!(text.matches("error: provider: stream closed").count(), 1);
            assert!(!text.contains("full wire detail"), "{text}");
        }
        assert!(
            ui.diagnostics
                .lines(120)
                .iter()
                .any(|line| line.to_string().contains("full wire detail"))
        );
        ui.start_turn_work();
        assert!(ui.turn_failed.is_none());
    }

    #[test]
    fn each_step_keeps_its_timing_before_tools_and_across_redraws() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(160);
        feed(&mut ui, Event::Item(Item::user("question")), &mut rec);
        let background = ui
            .bruh_background()
            .map(|[r, g, b]| ratatui::style::Color::Rgb(r, g, b));
        feed(
            &mut ui,
            Event::TextDelta("Checking source.".into()),
            &mut rec,
        );
        feed(
            &mut ui,
            Event::Usage {
                usage: Usage {
                    input: 62_000,
                    cached_input: 61_000,
                    cache_write: 500,
                    output: 340,
                    reasoning: 100,
                },
                elapsed: Duration::from_millis(2100),
                ttft: Some(Duration::from_millis(400)),
                thinking: Vec::new(),
            },
            &mut rec,
        );
        feed(&mut ui, start("c", "read", 1), &mut rec);
        feed(&mut ui, end("c", "source"), &mut rec);
        feed(&mut ui, Event::TextDelta("Finished.".into()), &mut rec);
        feed(
            &mut ui,
            Event::Usage {
                usage: Usage {
                    input: 1_000,
                    cached_input: 800,
                    output: 40,
                    ..Default::default()
                },
                elapsed: Duration::from_millis(900),
                ttft: None,
                thinking: Vec::new(),
            },
            &mut rec,
        );
        ui.finish_turn_work("done").unwrap();
        ui.draw_now(&mut rec).unwrap();
        let expected = [
            "  step · 62k in · 61k cached · 500 written · 340 out (100 thinking) · 2.1s · ttft 400ms · 162 tok/s overall",
            "  step · 1k in · 800 cached · 40 out · 900ms · 44 tok/s overall",
        ];
        let rows = ui.transcript.render(160);
        let steps: Vec<_> = rows
            .iter()
            .filter(|row| row.to_string().starts_with("  step · "))
            .collect();
        assert_eq!(
            steps.iter().map(|row| row.to_string()).collect::<Vec<_>>(),
            expected
        );
        assert!(steps.iter().all(
            |row| row.style.bg == background && row.style.add_modifier.contains(Modifier::DIM)
        ));
        let at = |needle: &str| {
            rec.scrollback
                .iter()
                .position(|row| row.contains(needle))
                .unwrap()
        };
        assert!(at("Checking source.") < at(expected[0]));
        assert!(at(expected[0]) < at("read"));
        assert!(at("Finished.") < at(expected[1]));
        assert!(at(expected[1]) < at("done · 1 tool"));
        assert_eq!(rec.count("ttft"), 1, "unknown TTFT must not be fabricated");
        assert_eq!(rec.count("tok/s overall"), 2);
        assert_eq!(rec.count("done ·"), 1);
        assert_eq!(ui.cost.steps, 2);
        assert_eq!(ui.cost.output, 380);
        assert_eq!(ui.cost.fresh_input, 700);
        assert_eq!(rec.live_rows[0], "> ", "no spacer after the footer");
        let original = rec.styled.clone();
        for width in [24, 160] {
            rec.width = width;
            ui.refit(&mut rec).unwrap();
        }
        assert_eq!(
            rec.styled, original,
            "replay lost or duplicated step statistics"
        );
    }

    #[tokio::test]
    async fn picker_metadata_keeps_catalog_labels_separate_from_choice_ids() {
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(
                r#"{
                    "model":"opaque-id",
                    "models":["unnamed-id"],
                    "display_names":{"opaque-id":"Friendly name"},
                    "efforts":["low","high"],
                    "unavailable":[{"name":"Locked model","reason":"Account upgrade required."}],
                    "steps":[]
                }"#,
            )
            .unwrap(),
        )));
        let local = LocalProviders(providers);
        let name = ProviderId::default_instance("mock");
        let entry = listed(&link::Providers::list(&local), &name).cloned();
        let (name, loaded) = load_catalog(Arc::new(local), entry, name).await;
        let CatalogLoad::Ready(choices, unavailable) = loaded else {
            panic!("mock catalog was not ready");
        };
        assert_eq!(choices[0].id, "opaque-id");
        assert_eq!(
            choices[0].info.display_name.as_deref(),
            Some("Friendly name")
        );
        assert_eq!(choices[0].info.efforts, ["low", "high"]);
        assert_eq!(choices[1].id, "unnamed-id");
        assert!(choices[1].info.display_name.is_none());
        let mut picker = picker::Picker::new(vec![name.clone()], &name);
        picker.set_catalog(&name, choices, unavailable);
        picker.key(KeyCode::Enter);
        assert_eq!(
            picker.rows(),
            [
                "Friendly name [opaque-id]",
                "unnamed-id",
                "Locked model · Account upgrade required.",
            ]
        );
    }

    #[test]
    fn only_a_provider_that_reports_itself_unready_is_offered_a_login() {
        struct Refused;
        #[async_trait::async_trait]
        impl bruh_core::provider::Provider for Refused {
            fn name(&self) -> &str {
                "refused"
            }
            fn default_model(&self) -> &str {
                "m"
            }
            fn ready(&self) -> Result<()> {
                anyhow::bail!("the saved login was refused")
            }
            async fn stream(
                &self,
                _: bruh_core::provider::Request<'_>,
                _: &bruh_core::event::EventTx,
            ) -> Result<bruh_core::provider::Response> {
                anyhow::bail!("not called")
            }
        }
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(Arc::new(Refused));
        providers.register(Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(r#"{"steps":[]}"#).unwrap(),
        )));

        let providers = link::Providers::list(&LocalProviders(providers));
        assert!(needs_login(
            &providers,
            &ProviderId::default_instance("refused")
        ));
        // An ordinary failure from a provider still vouching for its
        // credentials must not open a browser.
        assert!(!needs_login(
            &providers,
            &ProviderId::default_instance("mock")
        ));
        assert!(!needs_login(
            &providers,
            &ProviderId::default_instance("missing")
        ));
    }

    #[test]
    fn inherited_cost_is_not_a_fork_context_measurement() {
        let mut ui = ui(false);
        // The source's history, which the host's cost for the fork carries.
        ui.fold_event(
            Event::Usage {
                usage: Usage {
                    input: 62_000,
                    output: 100,
                    ..Default::default()
                },
                elapsed: Duration::ZERO,
                ttft: None,
                thinking: Vec::new(),
            },
            120,
        )
        .unwrap();
        ui.status.window = Some(200_000);
        // A fork starts from it without having measured its own context.
        ui.context_known = false;
        assert!(ui.status_line(120).to_string().ends_with(" · ? "));
        assert_eq!(ui.cost.context, 62_000);
        ui.fold_event(
            Event::AuxiliaryUsage {
                usage: Usage {
                    input: 500,
                    output: 10,
                    ..Default::default()
                },
                elapsed: Duration::ZERO,
                ttft: None,
            },
            120,
        )
        .unwrap();
        ui.turn_ended(ended(None, None, Phase::Idle, ui.cost.clone()), 120)
            .unwrap();
        assert!(ui.status_line(120).to_string().ends_with(" · ? "));
        assert_eq!(ui.cost.context, 62_000);
        ui.fold_event(
            Event::Usage {
                usage: Usage {
                    input: 100,
                    output: 10,
                    ..Default::default()
                },
                elapsed: Duration::ZERO,
                ttft: None,
                thinking: Vec::new(),
            },
            120,
        )
        .unwrap();
        assert!(ui.context_known);
        assert!(ui.status_line(120).to_string().ends_with(" · 100/200k 0% "));
    }

    #[test]
    fn usage_reaches_the_status_line() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        feed(
            &mut ui,
            Event::Usage {
                usage: Usage {
                    input: 62_000,
                    output: 100,
                    ..Default::default()
                },
                elapsed: std::time::Duration::from_millis(900),
                ttft: Some(std::time::Duration::from_millis(420)),
                thinking: Vec::new(),
            },
            &mut rec,
        );

        assert!(rec.status().contains("62k↑|100↓"), "{}", rec.status());
        assert!(rec.status().ends_with(" · 62k "), "{}", rec.status());
    }

    #[test]
    fn repairs_are_announced_without_cluttering_chat() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        feed(
            &mut ui,
            Event::Repaired("ClosedOpenCall { id: \"c1\" }".into()),
            &mut rec,
        );
        assert!(!rec.text().contains("repaired history"));
        assert!(
            ui.diagnostics
                .lines(80)
                .iter()
                .any(|line| line.to_string().contains("repaired history"))
        );
        assert!(rec.status().trim_end().ends_with(" ⚠ 1"));
    }

    /// What a frame costs, by live-region height.
    ///
    /// Not a correctness test — run it with
    /// `cargo test -p bruh-tui frame_cost -- --nocapture --ignored`.
    /// It exists because "make the live region taller" is a design question whose
    /// answer is a number, and the number that matters is bytes written per frame:
    /// CPU is free at these sizes, a write syscall over SSH is not.
    #[test]
    #[ignore]
    fn frame_cost_by_viewport_height() {
        use ratatui::layout::Rect;
        use std::time::Instant;

        const FRAMES: usize = 2_000;
        const WIDTH: u16 = 100;

        println!(
            "{:>5} {:>13} {:>11} {:>11}",
            "rows", "bytes/frame", "us/frame", "total KB"
        );
        for height in [3u16, 6, 12, 24, 50] {
            // A counting sink: ratatui's `writer()` accessor is unstable, so the
            // meter goes on the outside.
            #[derive(Clone)]
            struct Counted(std::sync::Arc<std::sync::atomic::AtomicUsize>);
            impl std::io::Write for Counted {
                fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                    self.0
                        .fetch_add(b.len(), std::sync::atomic::Ordering::Relaxed);
                    Ok(b.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let meter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mut term = Terminal::with_options(
                CrosstermBackend::new(Counted(meter.clone())),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, WIDTH, height)),
                },
            )
            .unwrap();

            let started = Instant::now();
            for i in 0..FRAMES {
                // One line changes per frame, which is what streaming a token does.
                let live = format!("assistant is writing token {i} ...");
                term.draw(|f| {
                    let area = f.area();
                    for y in 0..area.height {
                        let text = if y == 0 {
                            live.clone()
                        } else {
                            format!("static row {y}")
                        };
                        f.render_widget(
                            Paragraph::new(Line::from(text)),
                            Rect::new(0, y, area.width, 1),
                        );
                    }
                })
                .unwrap();
            }
            let secs = started.elapsed().as_secs_f64();
            let bytes = meter.load(std::sync::atomic::Ordering::Relaxed);
            println!(
                "{:>5} {:>13.1} {:>11.1} {:>11.0}",
                height,
                bytes as f64 / FRAMES as f64,
                secs * 1e6 / FRAMES as f64,
                bytes as f64 / 1024.0
            );
        }
    }

    /// The live region is what the user is looking at while nothing is in
    /// scrollback yet, so its shape is worth pinning.
    fn region(ui: &Ui, width: usize) -> Vec<String> {
        ui.live_rows(width, LIVE_MAX, 0)
            .0
            .iter()
            .map(|line| flatten(line))
            .collect()
    }

    #[test]
    fn the_status_name_precedes_the_directory_and_unnamed_layout_is_unchanged() {
        let mut ui = ui(false);
        let unnamed = flatten(&ui.status_line(160));
        assert_eq!(
            unnamed,
            flatten(&view::status(
                &ui.status,
                ui.tasks.tally(),
                ui.tools,
                &ui.pwd,
                160
            ))
        );
        ui.session_name = Some("cache investigation".into());
        let named = flatten(&ui.status_line(160));
        assert!(
            named.contains("cache investigation · ~/projects/bruh"),
            "{named}"
        );
        ui.session_name = None;
        assert_eq!(flatten(&ui.status_line(160)), unnamed);
        ui.session_name = Some("調査👩‍💻".repeat(40));
        for width in 40..200 {
            assert_eq!(ui.status_line(width).width(), width, "width {width}");
        }
    }

    #[test]
    fn an_idle_region_has_a_status_bar_and_empty_command_line() {
        let rows = region(&ui(false), 80);
        assert_eq!(rows.len(), BASE_LIVE);
        assert_eq!(rows[0], "> ", "no idle output placeholder");
        assert!(
            rows[1].contains("openai-compat"),
            "the status bar: {rows:?}"
        );
        assert_eq!(rows[2], "", "the command line is normally empty");
    }

    /// Queued messages sit above the prompt and are indented past its marker,
    /// so they read as waiting rather than as something being edited.
    #[tokio::test]
    async fn pending_effort_is_marked_until_core_applies_it_even_before_events_are_read() {
        let settings = |effort: Option<&str>| {
            bruh_web::proto_conv::settings_to_proto(&bruh_core::action::Settings {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                effort: effort.map(str::to_owned),
            })
        };
        let queue = Arc::new(fake::Queue::with(None, Some(settings(Some("low")))));
        let mut ui = ui(false);
        ui.inbox = queue.clone();
        ui.status = Status::new(ProviderId::default_instance("mock"), "mock-1");
        ui.status.effort = "low".into();
        assert!(ui.queue_action(&Action::Effort(Some("high".into()))));
        assert_eq!(queue.inbox.lock().unwrap().actions.len(), 1);
        // The host lists what the queued action will select.
        queue.inbox.lock().unwrap().desired = pb::DesiredSettings {
            settings: settings(Some("high")).into(),
            effort_label: Some("high".into()),
            effort_pending: true,
            ..Default::default()
        }
        .into();
        assert!(flatten(&ui.status_line(100)).contains("high (pending)"));
        // Core applied it: the queue's snapshot says so before any event does.
        {
            let mut inbox = queue.inbox.lock().unwrap();
            inbox.desired = pb::DesiredSettings {
                settings: settings(Some("high")).into(),
                effort_label: Some("high".into()),
                ..Default::default()
            }
            .into();
            inbox.actions.clear();
            inbox.pending.clear();
            inbox.settings = settings(Some("high")).into();
        }
        // Deliberately do not consume the events. The snapshot is authoritative.
        let status = flatten(&ui.status_line(100));
        assert!(status.contains("high"), "{status}");
        assert!(!status.contains("(pending)"), "{status}");
        assert_eq!(ui.status.effort, "low");
    }

    #[tokio::test]
    async fn renaming_is_immediate_while_the_agent_waits_and_never_enters_its_inbox() {
        use bruh_core::session::Meta;
        use bruh_core::session_store::SessionStore;
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
        let path = dir.path().join("sessions/active.jsonl");
        let meta = Meta {
            provider: ProviderId::default_instance("mock"),
            model: "mock-1".into(),
            cwd: "/project".into(),
        };
        store.create(&path, &meta).unwrap();
        let queue = Arc::new(fake::Queue::with(Some(&path), None));
        let mut ui = ui(false);
        ui.opts.sessions = Some(LocalSessions::of(store.clone()));
        ui.name_saves = names::Saves::new(Some(LocalSessions::of(store.clone())));
        ui.inbox = queue.clone();
        let mut screen = Recorder::new(160);
        {
            // The agent is waiting on its provider for "keep working".
            for event in [
                Event::Item(Item::user("keep working")),
                Event::Phase(Phase::AwaitingProvider),
            ] {
                feed(&mut ui, event, &mut screen);
            }
            for (command, expected) in [(":name bedrock-ux", Some("bedrock-ux")), (":name -", None)]
            {
                ui.input.insert_str(command);
                let action = ui.key(KeyEvent::from(KeyCode::Enter));
                assert!(!ui.queue_action(&action));
                let Action::Name(name) = action else {
                    panic!("not a name command")
                };
                ui.name_session(name);
                assert_eq!(
                    ui.session_name.as_deref(),
                    expected,
                    "label waited for IO or the agent"
                );
                assert!(
                    ui.inbox.is_empty(),
                    "metadata was queued into the agent loop"
                );
                ui.draw_now(&mut screen).unwrap();
                if let Some(name) = expected {
                    assert!(screen.status().contains(name));
                }
                // Do not poll the agent future: the name must save independently.
                let saved = tokio::time::timeout(Duration::from_secs(2), ui.name_saves.rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                ui.name_saved(saved, &mut screen).unwrap();
                assert_eq!(store.metadata(&path).unwrap().name.as_deref(), expected);
            }
            ui.name_session(None);
            assert_eq!(ui.message.as_deref(), Some("session is unnamed"));
            ui.name_session(Some("bad\nname".into()));
            assert!(
                ui.message
                    .as_deref()
                    .unwrap()
                    .contains("control characters")
            );
            assert!(ui.session_name.is_none());
            assert!(ui.inbox.is_empty());
        }
        // Nothing of it reached the agent's queue.
        assert!(queue.pending().is_empty());
        // A slow completion remains bound to the path that was named, not the
        // session selected while the metadata worker was finishing.
        ui.name_session(Some("old-session-name".into()));
        let other = dir.path().join("sessions/other.jsonl");
        store.create(&other, &meta).unwrap();
        {
            let mut inbox = queue.inbox.lock().unwrap();
            inbox.session_path = other.display().to_string();
            inbox.generation += 1;
        }
        ui.session_name = Some("other-session".into());
        let saved = ui.name_saves.rx.recv().await.unwrap();
        ui.name_saved(saved, &mut screen).unwrap();
        assert_eq!(ui.session_name.as_deref(), Some("other-session"));
        assert_eq!(
            store.metadata(&path).unwrap().name.as_deref(),
            Some("old-session-name")
        );
    }

    #[test]
    fn queued_commands_and_messages_are_projected_in_delivery_order() {
        let mut ui = ui(false);
        ui.inbox.push_user("before setting".into()).unwrap();
        assert!(ui.queue_action(&Action::Effort(Some("high".into()))));
        ui.inbox.push_user("after setting".into()).unwrap();
        let mut screen = Recorder::new(100);
        ui.draw_now(&mut screen).unwrap();
        let before = screen
            .live_rows
            .iter()
            .position(|line| line.contains("before setting"))
            .unwrap();
        let action = screen
            .live_rows
            .iter()
            .position(|line| line.contains("effort high (queued)"))
            .unwrap();
        let after = screen
            .live_rows
            .iter()
            .position(|line| line.contains("after setting"))
            .unwrap();
        assert!(before < action && action < after);
    }

    #[test]
    fn queued_agent_messages_preserve_note_reply_and_request_labels() {
        for (message, expected) in [
            ("[note from child]\nCI is red", "  ⇢ child note: CI is red"),
            (
                "[reply from child]\nCI is green",
                "  ⇢ child reply: CI is green",
            ),
            (
                "[request #4 from child]\ncount them",
                "  ⇢ child request #4: count them",
            ),
        ] {
            let mut ui = ui(false);
            let queue = Arc::new(fake::Queue::new());
            ui.inbox = queue.clone();
            queue.push_message(message);
            let rows = region(&ui, 80);
            assert_eq!(
                rows.iter().find(|row| row.starts_with("  ⇢ ")),
                Some(&expected.to_string()),
                "{rows:?}"
            );
        }

        let ui = ui(false);
        ui.inbox.push_user("ordinary human message".into()).unwrap();
        let rows = region(&ui, 80);
        assert_eq!(
            rows.iter().find(|row| row.starts_with("  ⇢ ")),
            Some(&"  ⇢ ordinary human message".to_string()),
            "{rows:?}"
        );
    }

    #[test]
    fn queued_messages_sit_above_the_prompt_indented() {
        let ui = ui(false);
        ui.inbox.push_user("fix the tests too".into()).unwrap();
        ui.inbox.push_user("then commit".into()).unwrap();

        let rows = region(&ui, 80);

        assert!(rows[0].contains("input #1 · queued"), "{rows:?}");
        assert!(rows[0].contains(":delivery"), "{rows:?}");
        assert!(rows[1].starts_with("  ⇢ "), "{rows:?}");
        assert!(rows[1].contains("fix the tests too"), "{rows:?}");
        assert!(rows[2].contains("then commit"), "{rows:?}");
        // And the prompt is still directly above the status bar.
        assert!(rows[3].starts_with("> "), "{rows:?}");
        assert!(rows[4].contains("openai-compat"), "{rows:?}");
    }

    /// Fifty queued messages do not get fifty rows.
    #[test]
    fn a_long_queue_becomes_a_count() {
        let ui = ui(false);
        for i in 0..50 {
            ui.inbox.push_user(format!("message {i}")).unwrap();
        }

        let rows = region(&ui, 80);

        assert!(rows.len() <= LIVE_MAX, "{} rows: {rows:?}", rows.len());
        assert!(
            rows.iter().any(|r| r.contains("+47 more queued")),
            "{rows:?}"
        );
    }

    /// A multi-line prompt makes the region taller, which is the whole reason
    /// the viewport had to stop being a constant.
    #[test]
    fn the_region_grows_with_the_prompt_and_shrinks_again() {
        let mut ui = ui(false);
        assert_eq!(region(&ui, 80).len(), BASE_LIVE);

        ui.input.insert_str("one\ntwo\nthree");
        assert_eq!(region(&ui, 80).len(), BASE_LIVE + 2);

        ui.input.clear();
        assert_eq!(region(&ui, 80).len(), BASE_LIVE);
    }

    /// Whatever is typed, the region fits the budget it was given: a prompt
    /// that can grow until it owns the screen hides the answer it is about.
    #[test]
    fn nothing_typed_or_queued_can_burst_the_budget() {
        let mut ui = ui(false);
        ui.input.insert_str(&"word ".repeat(400));
        for i in 0..200 {
            ui.inbox.push_user(format!("queued {i}")).unwrap();
        }

        for budget in BASE_LIVE..=LIVE_MAX {
            let rows = ui.live_rows(80, budget, 0).0;
            assert!(rows.len() <= budget, "{} rows for {budget}", rows.len());
        }
    }

    /// Typing during a turn queues rather than being dropped on the floor,
    /// which is what it used to do.
    #[test]
    fn enter_during_a_turn_queues_the_line() {
        let mut ui = ui(false);
        for c in "and also fix the docs".chars() {
            ui.input.insert(c);
        }

        // What the turn loop does with a key that is not Escape.
        let action = ui.key(KeyEvent::from(KeyCode::Enter));

        assert!(matches!(action, Action::Submit(ref l) if l == "and also fix the docs"));
        assert!(ui.input.is_empty(), "the prompt should be clear to type in");
    }

    #[test]
    fn escape_cancels_inflight_work_instead_of_ctrl_c() {
        assert!(cancels_inflight(&KeyEvent::from(KeyCode::Esc)));
        assert!(!cancels_inflight(&KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        )));
    }

    /// Shift-Enter is the binding people reach for; Alt-Enter and Ctrl-J are
    /// what survive a terminal that cannot report it.
    #[test]
    fn every_newline_binding_inserts_one_instead_of_submitting() {
        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        ] {
            let mut ui = ui(false);
            ui.input.insert('a');

            let action = ui.key(key);

            assert!(matches!(action, Action::Redraw), "{key:?} submitted");
            assert_eq!(ui.input.text(), "a\n", "{key:?}");
        }
    }

    #[test]
    fn adversarial_clipboard_edits_keep_grapheme_boundaries_and_renderable_carets() {
        use unicode_segmentation::UnicodeSegmentation;
        let mut ui = ui(false);
        let fragments = [
            "a",
            " ",
            "\t",
            "\n",
            "日",
            "e\u{301}",
            "👩‍💻",
            "🇩🇪",
            "👍🏽",
            "1️⃣",
            "\u{301}",
            "\u{200d}",
            "\u{1b}[31m",
            ":quit\n",
        ];
        let keys = [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Backspace,
            KeyCode::Delete,
        ];
        for seed in 1..=32u64 {
            ui.input.clear();
            let mut random = seed;
            for step in 0..1000 {
                random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
                match (random >> 32) % 13 {
                    0..=3 => ui.paste(fragments[(random as usize >> 8) % fragments.len()]),
                    4..=10 => {
                        ui.key(KeyEvent::from(keys[(random as usize >> 8) % keys.len()]));
                    }
                    11 => {
                        let text = ui.input.text().to_string();
                        if !input::is_command(&text) {
                            let action = ui.key(KeyEvent::from(KeyCode::Enter));
                            assert!(if text.trim().is_empty() {
                                matches!(action, Action::Redraw)
                            } else {
                                matches!(action, Action::Submit(ref actual) if actual == &text)
                            });
                        }
                    }
                    _ => ui.input.clear(),
                }
                let text = ui.input.text();
                let cursor = ui.input.cursor();
                assert!(
                    cursor == text.len() || text.grapheme_indices(true).any(|(at, _)| at == cursor),
                    "seed {seed} step {step}: {text:?} cursor {cursor}"
                );
                for width in [4, 5, 8, 13, 40, 80] {
                    let (rows, (col, row)) = ui.live_rows(width, LIVE_MAX, 0);
                    if !input::is_command(text) {
                        let (prompt, _) = view::prompt_rows(text, cursor, width, 10);
                        assert!(
                            prompt.iter().all(|line| line.width() <= width),
                            "seed {seed} step {step} width {width}: {text:?}, prompt {prompt:?}"
                        );
                    }
                    assert!(
                        (col as usize) < width && (row as usize) < rows.len(),
                        "seed {seed} step {step} width {width}: {text:?} cursor {cursor}, caret {col},{row}"
                    );
                }
            }
        }
    }

    #[test]
    fn recalling_a_multiline_colon_message_cannot_turn_it_into_a_command() {
        let mut ui = ui(false);
        ui.paste(":quit\n");
        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Submit(_)
        ));
        ui.key(KeyEvent::from(KeyCode::Up));
        assert!(matches!(ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Submit(ref line) if line == ":quit\n"));
    }

    #[test]
    fn multiline_colon_paste_is_a_message_not_a_hidden_command() {
        for text in [":quit\nexplain this", ":name\nnot a name", ":quit\n"] {
            let mut ui = ui(false);
            ui.paste(text);
            let (rows, _) = ui.live_rows(80, LIVE_MAX, 0);
            let rows: Vec<_> = rows.iter().map(|r| r.to_string()).collect();
            assert!(rows.iter().any(|r| r.starts_with("> :")), "{rows:#?}");
            assert!(matches!(ui.key(KeyEvent::from(KeyCode::Enter)),
                Action::Submit(ref line) if line == text));
        }
    }

    #[test]
    fn ctrl_h_is_backspace() {
        let mut ui = ui(false);
        ui.input.insert_str("draft");
        // As a terminal that disambiguates keys reports it, not as Backspace.
        ui.key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL));
        assert_eq!(ui.input.text(), "draf");
    }

    #[test]
    fn cd_and_pwd_parse_and_expand_like_a_shell() {
        assert!(matches!(Ui::command(":cd"), Action::Cd(None)));
        assert!(matches!(Ui::command(":cd  "), Action::Cd(None)));
        assert!(matches!(Ui::command(":cd ~/x y"), Action::Cd(Some(d)) if d == "~/x y"));
        assert!(matches!(Ui::command(":pwd"), Action::Pwd));

        let mut ui = ui(false);
        ui.places.home = Some("/home/me".into());
        let at = |ui: &Ui, typed| ui.directory(typed);
        assert_eq!(at(&ui, None), Some("/home/me".into()));
        assert_eq!(at(&ui, Some("~")), Some("/home/me".into()));
        assert_eq!(at(&ui, Some("~/code")), Some("/home/me/code".into()));
        assert_eq!(at(&ui, Some("crates/core")), Some("crates/core".into()));
        assert_eq!(at(&ui, Some("-")), None);
        ui.previous_dir = Some("/before".into());
        assert_eq!(at(&ui, Some("-")), Some("/before".into()));

        ui.previous_dir = None;
        assert!(!ui.queue_action(&Action::Cd(Some("-".into()))));
        ui.directory_message(&Action::Cd(Some("-".into())));
        assert_eq!(ui.message.as_deref(), Some("E186: No previous directory"));
        assert!(ui.queue_action(&Action::Cd(Some("~/code".into()))));
        let queued = ui.inbox.snapshot().actions;
        assert_eq!(
            queued[0].action.as_option(),
            Some(&link::action(link::ActionKind::ChangeDirectory(
                "/home/me/code".into()
            )))
        );
    }

    #[test]
    fn a_move_updates_every_path_shown_and_says_what_it_loaded() {
        let mut ui = ui(false);
        ui.places = view::Places {
            cwd: Some("/home/me/a".into()),
            home: Some("/home/me".into()),
            ..Default::default()
        };
        let mut rec = Recorder::new(80);
        let finished = |result| Event::ActionFinished {
            action: bruh_core::action::PendingAction {
                id: 1,
                generation: 0,
                action: bruh_core::action::Action::ChangeDirectory("../b".into()),
                running: true,
            },
            result,
            elapsed: Duration::from_millis(3),
        };
        ui.event(
            finished(Ok(bruh_core::action::Outcome::Directory(
                bruh_core::action::Directory {
                    cwd: "/home/me/b".into(),
                    previous: "/home/me/a".into(),
                    context_files: vec!["/home/me/b/AGENTS.md".into()],
                },
            ))),
            &mut rec,
        )
        .unwrap();
        ui.draw_now(&mut rec).unwrap();

        assert_eq!(ui.pwd, "~/b");
        assert_eq!(ui.places.cwd.as_deref(), Some(Path::new("/home/me/b")));
        assert_eq!(ui.previous_dir.as_deref(), Some(Path::new("/home/me/a")));
        assert_eq!(ui.message.as_deref(), Some("cd ~/b"));
        let text = rec.text();
        assert!(text.contains("directory  ~/b"), "{text}");
        assert!(text.contains("context  ~/b/AGENTS.md"), "{text}");

        ui.event(
            finished(Err("cd: /home/me/c: No such file".into())),
            &mut rec,
        )
        .unwrap();
        assert_eq!(ui.pwd, "~/b", "a refused move changes nothing");
    }

    #[test]
    fn ctrl_m_opens_the_mcp_runtime_view_without_editing_the_prompt() {
        let mut ui = ui(false);
        ui.input.insert_str("draft");

        let action = ui.key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL));

        assert!(matches!(action, Action::Mcps));
        assert_eq!(ui.input.text(), "draft");
    }

    #[test]
    fn ctrl_k_opens_skills_and_ctrl_s_keeps_session_navigation() {
        let mut ui = ui(false);
        ui.input.insert_str("draft");
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            Action::Skills
        ));
        assert!(matches!(
            ui.key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
            Action::Sessions
        ));
        assert_eq!(ui.input.text(), "draft");
        assert!(matches!(Ui::command(":sessions"), Action::Sessions));
        assert!(matches!(Ui::command(":name"), Action::GenerateName));
        assert!(matches!(Ui::command(":name  "), Action::GenerateName));
        assert!(matches!(Ui::command(":name x"), Action::Name(Some(name)) if name == "x"));
        ui.input.clear();
        ui.input.insert_str(":skills");
        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Skills
        ));
    }

    #[test]
    fn mcp_command_is_the_fallback_for_terminals_where_ctrl_m_is_enter() {
        let mut ui = ui(false);
        ui.input.insert_str(":mcp");

        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Mcps
        ));
    }

    #[test]
    fn compact_command_is_local() {
        let mut ui = ui(false);
        ui.input.insert_str(":compact");

        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Compact
        ));
    }

    #[test]
    fn browser_profile_command_is_local_and_carries_an_optional_profile() {
        let mut bare = ui(false);
        bare.input.insert_str(":browser-profile");
        assert!(matches!(
            bare.key(KeyEvent::from(KeyCode::Enter)),
            Action::BrowserProfile(None)
        ));

        let mut named = ui(false);
        named.input.insert_str(":browser-profile default-esr");
        match named.key(KeyEvent::from(KeyCode::Enter)) {
            Action::BrowserProfile(Some(name)) => assert_eq!(name, "default-esr"),
            _ => panic!(":browser-profile with a name should carry it"),
        }
        assert!(matches!(
            Ui::command(":browser-profile --unlink"),
            Action::BrowserProfile(Some(name)) if name == "--unlink"
        ));
        assert!(matches!(
            Ui::command(":browser-profile /profiles/with spaces"),
            Action::BrowserProfile(Some(name)) if name == "/profiles/with spaces"
        ));
    }

    /// Without a frontend that can do it, the command says so rather than
    /// silently doing nothing.
    #[test]
    fn a_build_with_no_browser_says_so() {
        let ui = ui(false);
        assert!(
            ui.opts.browser_profile.is_none(),
            "the test harness supplies none"
        );
    }

    #[test]
    fn effort_command_is_local_and_carries_an_optional_level() {
        let mut show = ui(false);
        show.input.insert_str(":effort");
        assert!(matches!(
            show.key(KeyEvent::from(KeyCode::Enter)),
            Action::Effort(None)
        ));

        let mut select = ui(false);
        select.input.insert_str(":effort high");
        assert!(matches!(
            select.key(KeyEvent::from(KeyCode::Enter)),
            Action::Effort(Some(level)) if level == "high"
        ));
    }

    #[test]
    fn command_catalog_includes_plugins_and_deduplicates_frontend_names() {
        let mut ui = ui(false);
        ui.commands = Arc::new(link::FixedCommands(bruh_proto::pb::CommandCatalog {
            names: vec!["fixture-command".into(), "skills".into()],
            ..Default::default()
        }));
        let names = ui.command_names();
        assert!(names.iter().any(|name| name == "fixture-command"));
        assert_eq!(names.iter().filter(|name| *name == "skills").count(), 1);
        ui.input.insert_str(":fixture-");
        ui.key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(ui.input.text(), ":fixture-command");
    }

    #[test]
    fn tab_completes_a_colon_command_prefix() {
        let mut ui = ui(false);
        ui.input.insert_str(":co");

        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Tab)),
            Action::Redraw
        ));
        assert_eq!(ui.input.text(), ":compact");
        assert_eq!(ui.input.cursor(), ":compact".len());
    }

    #[test]
    fn repeated_tabs_cycle_all_colon_commands() {
        let mut ui = ui(false);
        ui.input.insert(':');

        for command in COLON_COMMANDS {
            ui.key(KeyEvent::from(KeyCode::Tab));
            assert_eq!(ui.input.text(), format!(":{command}"));
        }
        ui.key(KeyEvent::from(KeyCode::Tab));
        assert_eq!(ui.input.text(), format!(":{}", COLON_COMMANDS[0]));
    }

    #[test]
    fn tab_does_not_rewrite_command_arguments() {
        let mut ui = ui(false);
        ui.input.insert_str(":effort hi");

        ui.key(KeyEvent::from(KeyCode::Tab));

        assert_eq!(ui.input.text(), ":effort hi");
    }

    #[test]
    fn colon_commands_move_below_the_powerline() {
        let mut ui = ui(false);
        ui.input.insert_str(":effort high");

        let (rows, caret) = ui.live_rows(80, LIVE_MAX, 0);
        let rows: Vec<String> = rows.iter().map(|line| flatten(line)).collect();

        assert_eq!(rows[rows.len() - 1], ":effort high", "{rows:?}");
        assert!(rows[rows.len() - 2].contains("openai-compat"), "{rows:?}");
        assert_eq!(
            caret,
            (":effort high".len() as u16, (rows.len() - 1) as u16)
        );
    }

    #[test]
    fn an_unknown_colon_command_reports_on_the_command_line() {
        let mut ui = ui(false);
        ui.input.insert_str(":wat");

        let Action::Message(message) = ui.key(KeyEvent::from(KeyCode::Enter)) else {
            panic!("unknown command did not produce a message");
        };
        ui.message = Some(message);

        let rows = region(&ui, 80);
        assert!(rows.last().unwrap().contains("E492"), "{rows:?}");
        assert!(!rows.last().unwrap().contains("openai-compat"), "{rows:?}");
    }

    #[test]
    fn shift_tab_cycles_effort_instead_of_editing_the_prompt() {
        let mut ui = ui(false);
        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::BackTab)),
            Action::CycleEffort
        ));
    }

    /// Plain Enter still sends. The whole feature is worthless if it costs the
    /// ordinary case.
    #[test]
    fn plain_enter_still_submits() {
        let mut ui = ui(false);
        ui.input.insert('a');
        assert!(matches!(
            ui.key(KeyEvent::from(KeyCode::Enter)),
            Action::Submit(_)
        ));
    }
    /// The live region's height across a whole turn.
    ///
    /// It grows to hold the block being written and shrinks back the moment
    /// that block is final. Both directions matter: a region that never grows
    /// shows one row of a paragraph, and one that never shrinks steals the
    /// conversation's rows for the rest of the session.
    #[test]
    fn the_region_grows_for_the_open_block_and_shrinks_when_it_lands() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        // The user is typing a colon command while the turn runs.
        ui.input.insert_str(":quit");
        let mut log: Vec<(String, usize)> = Vec::new();
        let step = |ui: &mut Ui, rec: &mut Recorder, ev: Event, log: &mut Vec<(String, usize)>| {
            let name: String = format!("{ev:?}").chars().take(28).collect();
            ui.event(ev, rec).unwrap();
            ui.draw(rec).unwrap();
            log.push((name, rec.height));
        };
        step(
            &mut ui,
            &mut rec,
            Event::Phase(Phase::AwaitingProvider),
            &mut log,
        );
        let prose = [
            "Here is a plan. ",
            "First I will look at the file, ",
            "then I will change it, ",
            "and then run the tests to be sure.\n\n",
        ];
        for d in prose {
            step(&mut ui, &mut rec, Event::TextDelta(d.into()), &mut log);
        }
        let whole: String = prose.concat();
        let streaming = log.iter().map(|(_, h)| *h).max().unwrap();
        step(&mut ui, &mut rec, assistant(&whole), &mut log);
        let landed = log.last().unwrap().1;
        step(
            &mut ui,
            &mut rec,
            Event::Usage {
                usage: Usage::default(),
                elapsed: Duration::from_secs(1),
                ttft: None,
                thinking: Vec::new(),
            },
            &mut log,
        );
        for (id, cmd) in [("c1", "ls"), ("c2", "cargo test")] {
            step(
                &mut ui,
                &mut rec,
                Event::ToolStart {
                    id: id.into(),
                    name: "bash".into(),
                    args: format!("{{\"command\":\"{cmd}\"}}"),
                    of: 2,
                },
                &mut log,
            );
        }
        for id in ["c1", "c2"] {
            step(
                &mut ui,
                &mut rec,
                Event::ToolEnd {
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    id: id.into(),
                    output: "ok".into(),
                    is_error: false,
                    elapsed: None,
                    presentation: None,
                },
                &mut log,
            );
        }

        let trace = || {
            log.iter()
                .map(|(n, h)| format!("{h:>2} rows  after {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            streaming > BASE_LIVE,
            "the region never grew for the open paragraph:\n{}",
            trace()
        );
        assert_eq!(
            landed,
            BASE_LIVE,
            "the region kept its rows after the block landed:\n{}",
            trace()
        );
        for (name, height) in &log {
            assert!(
                (BASE_LIVE..=LIVE_MAX).contains(height),
                "{height} rows after {name} is outside the budget:\n{}",
                trace()
            );
        }
    }

    // ---- the region has to stay where it was put -------------------------
    //
    // The report: "as we go from TOOLCLL to PROVIDR the black space under the
    // command line gets bigger, and smaller again when it goes back". Rows the
    // region gives back are not free. Its top stays where it is, so a shrink
    // leaves a blank band between the command line and the bottom of the
    // screen, and nothing but an insertion above the region can close it again.
    // A turn is full of shrinks — a spinner stops, a paragraph closes — and
    // each one moved the status bar and the command line up a row until the
    // next line of output pushed them back down.

    /// One round trip's events, in the order the machine really produces them.
    fn round_trip(prose: &[&str], calls: &[(&str, &str)]) -> Vec<Event> {
        let mut out = vec![Event::Phase(Phase::AwaitingProvider)];
        out.extend(prose.iter().map(|d| Event::TextDelta((*d).into())));
        if !prose.is_empty() {
            out.push(assistant(&prose.concat()));
        }
        out.push(Event::Usage {
            usage: Usage::default(),
            elapsed: Duration::from_secs(1),
            ttft: None,
            thinking: Vec::new(),
        });
        if calls.is_empty() {
            return out;
        }
        out.push(Event::Phase(Phase::RunningTools));
        for (id, cmd) in calls {
            out.push(Event::ToolStart {
                id: (*id).into(),
                name: "bash".into(),
                args: format!("{{\"command\":\"{cmd}\"}}"),
                of: calls.len(),
            });
        }
        // Out of order, because tools finish when they finish.
        for (id, _) in calls.iter().rev() {
            out.push(Event::ToolEnd {
                output_kind: Default::default(),
                metadata: Default::default(),
                id: (*id).into(),
                output: format!("{id} says ok").into(),
                is_error: false,
                elapsed: None,
                presentation: None,
            });
        }
        out
    }

    /// Three round trips: prose and parallel tools, then a single tool, then
    /// the answer. Long enough that every transition happens twice.
    fn a_whole_turn() -> Vec<Event> {
        let mut evs = round_trip(
            &[
                "Here is a plan. ",
                "First I will look at the file, ",
                "then I will change it, ",
                "and then run the tests to be sure.\n\n",
            ],
            &[("c1", "ls"), ("c2", "cargo test"), ("c3", "cargo clippy")],
        );
        evs.extend(round_trip(
            &["Now the tests.\n\n"],
            &[("c4", "cargo test --all")],
        ));
        evs.extend(round_trip(&["All green, and the diff is small.\n\n"], &[]));
        evs.push(Event::Phase(Phase::Idle));
        evs
    }

    /// The whole of it, on a screen that records the *order* of what it was
    /// asked to do.
    ///
    /// Every shrink in a turn has to be paid for by the lines that take the
    /// rows, in that order — shrink, then insert — or the region walks up the
    /// screen and back down for as long as the turn lasts.
    #[test]
    fn nothing_gives_back_rows_without_lines_to_take_them() {
        for width in [40, 80, 200] {
            let mut ui = ui(true);
            let mut rec = Recorder::new(width);
            for ev in a_whole_turn() {
                ui.event(ev, &mut rec).unwrap();
                // What the turn loop does when the frame budget allows, and
                // what the spinner timer does while a call is running: paint.
                ui.draw(&mut rec).unwrap();
            }
            ui.flush_streaming().unwrap();
            ui.flush_batch().unwrap();
            ui.draw(&mut rec).unwrap();

            let unpaid = rec.unpaid_shrinks();
            assert!(
                unpaid.is_empty(),
                "at {width} columns the region gave rows back with nothing to \
                 take them:\n{}\n--- ops ---\n{}",
                unpaid.join("\n"),
                rec.trace()
            );
        }
    }

    /// The same, while the user is typing a colon command.
    ///
    /// This is the shape the report was made in: the command line is the last
    /// row of the region, so anything that moves the region moves the line
    /// being typed in.
    #[test]
    fn a_command_being_typed_is_not_moved_by_the_turn_behind_it() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        ui.input.insert_str(":quit");

        let mut seen: Vec<(String, usize, String)> = Vec::new();
        for ev in a_whole_turn() {
            let name: String = format!("{ev:?}").chars().take(24).collect();
            ui.event(ev, &mut rec).unwrap();
            ui.draw(&mut rec).unwrap();
            seen.push((name, rec.height, rec.live_rows.last().cloned().unwrap()));
        }

        let trace = || {
            seen.iter()
                .map(|(n, h, last)| format!("{h:>2} rows, last {last:?}  after {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        };
        assert!(
            rec.unpaid_shrinks().is_empty(),
            "{}\n{}\n--- ops ---\n{}",
            rec.unpaid_shrinks().join("\n"),
            trace(),
            rec.trace()
        );
        // And it stayed the command line throughout, with the status bar above
        // it: the region's bottom two rows are not something a turn may claim.
        for (name, _, last) in &seen {
            assert_eq!(last, ":quit", "the command line was displaced after {name}");
        }
        for row in &rec.live_rows[..rec.live_rows.len() - 2] {
            assert!(
                !row.contains(''),
                "a second status bar in the region: {:?}",
                rec.live_rows
            );
        }
        assert!(rec.status().contains(''), "{:?}", rec.live_rows);
    }

    /// A redraw is not a licence to resize downwards.
    ///
    /// Called with no scrollback in sight — the spinner timer, a focus event, a
    /// deferred frame — so a shrink here is one nothing can pay for. The rows
    /// the tools were using are held as blanks instead, above the prompt, and
    /// the prompt, status bar and command line do not move.
    #[test]
    fn a_redraw_alone_never_takes_rows_back() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        let calls: Vec<Item> = ["c1", "c2", "c3"]
            .iter()
            .map(|id| Item::ToolCall {
                id: (*id).into(),
                name: "bash".into(),
                args: r#"{"command":"cargo test"}"#.into(),
                opaque: None,
            })
            .collect();
        for call in &calls {
            ui.tool_transcript
                .push(&entry(call), &view::SyntaxPalette::default());
        }
        ui.status.phase = pb::Phase::RunningTools;
        ui.draw(&mut rec).unwrap();

        let running = rec.height;
        let bar = rec.status();
        assert_eq!(running, BASE_LIVE + 3, "{:?}", rec.live_rows);

        // The calls answer, but nothing is written to scrollback: this is the
        // paint that used to shrink the region behind the user's back.
        for id in ["c1", "c2", "c3"] {
            ui.tool_transcript.push(
                &entry(&Item::ToolResult {
                    id: id.into(),
                    output: "ok".into(),
                    is_error: false,
                    presentation: None,
                    output_kind: Default::default(),
                    metadata: Default::default(),
                    synthetic: None,
                    elapsed: None,
                    images: Vec::new(),
                }),
                &view::SyntaxPalette::default(),
            );
        }
        ui.status.phase = pb::Phase::AwaitingProvider;
        ui.draw(&mut rec).unwrap();

        assert_eq!(
            rec.height, running,
            "the region shrank on a redraw:\n{:#?}",
            rec.live_rows
        );
        assert_eq!(
            rec.live_rows.len(),
            running,
            "the frame is a different size from the region it is drawn into"
        );
        assert!(
            rec.status().contains("PROVIDR"),
            "the phase did not change: {}",
            rec.status()
        );
        assert_eq!(
            rec.status().len(),
            bar.len(),
            "the status bar changed width with the phase"
        );
        // The rows the spinners had are blank, not gone.
        assert!(
            rec.live_rows[..running - 3].iter().all(|r| r.is_empty()),
            "{:#?}",
            rec.live_rows
        );
        // Not "the shrink was paid for" — no resize downwards happened at all.
        assert!(
            !rec.ops
                .iter()
                .any(|op| matches!(op, Op::Height(h) if *h < running)),
            "a shrink slipped through:\n{}",
            rec.trace()
        );
    }

    /// A keystroke inserts nothing above the region to close the band a shrink
    /// would leave: the only visible effect would be the status bar climbing
    /// the screen. Rows go back only with history in the same frame.
    #[test]
    fn input_redraw_holds_the_rows_rather_than_moving_the_status_bar() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);
        ui.tool_transcript.push(
            &entry(&Item::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                args: r#"{"command":"cargo test"}"#.into(),
                opaque: None,
            }),
            &view::SyntaxPalette::default(),
        );
        ui.draw(&mut rec).unwrap();
        assert_eq!(rec.height, BASE_LIVE + 1);

        ui.tool_transcript.push(
            &entry(&Item::ToolResult {
                id: "c1".into(),
                output: "ok".into(),
                is_error: false,
                presentation: None,
                output_kind: Default::default(),
                metadata: Default::default(),
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            }),
            &view::SyntaxPalette::default(),
        );
        ui.draw(&mut rec).unwrap();
        assert_eq!(rec.height, BASE_LIVE + 1, "held, as it should be");

        ui.input.insert_str("x");
        ui.draw(&mut rec).unwrap();
        assert_eq!(
            rec.height,
            BASE_LIVE + 1,
            "input gave a row back for nothing"
        );
        assert_eq!(rec.live_rows.len(), BASE_LIVE + 1);
        // Held, so the rows above the prompt are blank — and the status bar is
        // still the second-to-last row of the region.
        let prompt = rec
            .live_rows
            .iter()
            .position(|r| r.starts_with('>'))
            .expect("a prompt");
        assert!(
            rec.live_rows[..prompt].iter().all(|r| r.trim().is_empty()),
            "{:#?}",
            rec.live_rows
        );
        assert_eq!(prompt, rec.live_rows.len() - 3, "{:#?}", rec.live_rows);
        assert!(
            !rec.ops
                .iter()
                .any(|op| matches!(op, Op::Height(h) if *h < BASE_LIVE + 1)),
            "a shrink slipped through:\n{}",
            rec.trace()
        );
    }

    /// A prompt that grew and then shrank back keeps its rows until output
    /// arrives to pay for them, one row per line.
    ///
    /// The report: recall a multi-line message from history, go back to the
    /// one-line draft, and the status bar climbed the screen. Giving all four
    /// rows back on the first emitted line is the same bug one line later —
    /// an insertion pushes the region down by as many rows as it inserts, and
    /// no further.
    #[test]
    fn output_gives_back_only_the_rows_it_can_pay_for() {
        let mut ui = ui(false);
        let mut rec = Recorder::new(80);

        ui.input.insert_str("one\ntwo\nthree\nfour\nfive");
        ui.draw(&mut rec).unwrap();
        assert_eq!(
            rec.height,
            BASE_LIVE + 4,
            "the prompt did not take its rows"
        );

        ui.input.clear();
        ui.draw(&mut rec).unwrap();
        assert_eq!(rec.height, BASE_LIVE + 4, "held, so the bar cannot move");

        // One line of output, one row back — and in that order.
        for expect in (BASE_LIVE..BASE_LIVE + 4).rev() {
            ui.emit(vec![view::note("out")]);
            ui.draw_now(&mut rec).unwrap();
            assert_eq!(rec.height, expect, "ops:\n{}", rec.trace());
        }
        // At its natural size it stays there: nothing left to give back.
        ui.emit(vec![view::note("out")]);
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(rec.height, BASE_LIVE);
        assert!(
            rec.unpaid_shrinks().is_empty(),
            "{}\n--- ops ---\n{}",
            rec.unpaid_shrinks().join("\n"),
            rec.trace()
        );
    }

    /// The same rule under everything a prompt can be put through, in orders
    /// nobody would think to write down.
    ///
    /// A fixed seed, so a failure is a bug report and not a mood. The
    /// invariants are the ones a person sees: the region is exactly as tall as
    /// the frame drawn into it, its last two rows are the status bar and the
    /// command line, and no row is ever given back without lines to take it.
    #[test]
    fn no_sequence_of_edits_can_move_the_status_bar() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut roll = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };

        for width in [24, 40, 80] {
            let mut ui = ui(false);
            let mut rec = Recorder::new(width);
            ui.draw(&mut rec).unwrap();
            let mut log: Vec<String> = Vec::new();
            for _ in 0..600 {
                let what = match roll(10) {
                    0 => {
                        ui.key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
                        "newline"
                    }
                    1 => {
                        ui.key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
                        "backspace"
                    }
                    2 => {
                        ui.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
                        "kill to start"
                    }
                    3 => {
                        ui.key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
                        "up"
                    }
                    4 => {
                        ui.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                        "down"
                    }
                    5 => {
                        ui.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                        "submit"
                    }
                    6 => {
                        ui.paste("pasted\nover\nseveral\nlines\nand more");
                        "paste"
                    }
                    7 => {
                        // A colon at the head moves editing to the command
                        // line, which changes the whole shape of the region.
                        ui.input.home();
                        ui.key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
                        "colon"
                    }
                    8 => {
                        ui.emit(vec![view::note("one line of output")]);
                        "emit"
                    }
                    _ => {
                        for c in "typing a rather long question about it".chars() {
                            ui.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                        }
                        "type"
                    }
                };
                ui.draw(&mut rec).unwrap();
                log.push(format!("{what} → {} rows", rec.height));

                let trace = || {
                    format!(
                        "at {width} columns, after:\n{}\n--- rows ---\n{:#?}\n--- ops ---\n{}",
                        log.join("\n"),
                        rec.live_rows,
                        rec.trace()
                    )
                };
                assert_eq!(rec.live_rows.len(), rec.height, "{}", trace());
                assert!(rec.height <= LIVE_MAX, "{}", trace());
                assert!(rec.height >= BASE_LIVE, "{}", trace());
                assert!(
                    rec.live_rows[rec.height - 2].contains(''),
                    "no status bar above the last row: {}",
                    trace()
                );
                assert!(
                    rec.live_rows[..rec.height - 2]
                        .iter()
                        .all(|r| !r.contains('')),
                    "a second status bar: {}",
                    trace()
                );
                assert!(
                    rec.unpaid_shrinks().is_empty(),
                    "{}\n{}",
                    rec.unpaid_shrinks().join("\n"),
                    trace()
                );
            }
        }
    }

    /// Held rows go above the prompt, and the region still ends with the status
    /// bar and the command/message line whatever it is holding.
    #[test]
    fn held_rows_sit_above_the_prompt_and_never_burst_the_budget() {
        for typed in ["", "a short question", ":effort high", "one\ntwo\nthree"] {
            for floor in 0..=LIVE_MAX + 10 {
                for budget in BASE_LIVE..=LIVE_MAX {
                    let mut ui = ui(false);
                    ui.input.insert_str(typed);
                    let natural = ui.live_rows(80, budget, 0).0.len();
                    let (rows, caret) = ui.live_rows(80, budget, floor);
                    let flat: Vec<String> = rows.iter().map(|line| flatten(line)).collect();

                    let what = format!("{typed:?} floor {floor} budget {budget}: {flat:#?}");
                    assert!(rows.len() <= budget, "burst the budget: {what}");
                    assert!(rows.len() >= BASE_LIVE, "below the idle floor: {what}");
                    assert_eq!(
                        rows.len(),
                        natural.max(floor.min(budget)),
                        "held more rows than the content and floor need: {what}"
                    );
                    assert!(
                        flat[flat.len() - 2].contains(''),
                        "the status bar is not second from last: {what}"
                    );
                    assert!(
                        flat[..flat.len() - 2].iter().all(|r| !r.contains('')),
                        "two status bars: {what}"
                    );
                    // The caret is where the text being typed is: on the last
                    // row in command mode, on the last row of the prompt block
                    // otherwise — never on a held row.
                    let expected = if typed.starts_with(':') {
                        rows.len() - 1
                    } else {
                        rows.len() - 3
                    };
                    assert_eq!(caret.1 as usize, expected, "the caret moved: {what}");
                    // Held rows go above the prompt, so the prompt is still
                    // directly above the status bar.
                    if !typed.starts_with(':') {
                        assert!(
                            flat[flat.len() - 3].starts_with('>')
                                || flat[flat.len() - 3].starts_with("  "),
                            "the prompt is not directly above the status bar: {what}"
                        );
                    }
                }
            }
        }
    }
}
