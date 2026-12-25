//! Prototype A of a full-screen terminal renderer: `bruh --renderer
//! fullscreen-tachyonfx`.
//!
//! A client of `BruhService` exactly as the inline terminal is (RFC 0037):
//! it is handed the same [`link::Start`] and [`link::Root`] by whoever
//! connected it, to the host in this process or a daemon, and draws the
//! protocol's messages with the inline terminal's own rows (`bruh_tui::kit`)
//! in an alternate screen it scrolls itself. Only the rows on screen are laid
//! out and drawn, frames are synchronized (mode 2026), and tachyonfx adds a
//! few short effects; nothing redraws while nothing changes.

mod app;
mod blocks;
mod composer;
mod draw;
mod term;
mod theme;
mod wrap;

use std::io::Write;
use std::time::{Duration, Instant};

use anyhow::Result;
use bruh_proto::pb;
use bruh_tui::link;
use bruh_tui::{ExitRequest, FinalSession, Options};
use crossterm::event::EventStream;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::{Action, App, Seed};

/// The shortest time between two frames of streamed output: 60 a second.
/// Keys and mouse draw at once.
const FRAME: Duration = Duration::from_millis(16);
/// The spinner's and the clock's frame, while a turn runs.
const TICK: Duration = Duration::from_millis(80);
/// How often a drag past an edge scrolls.
const AUTOSCROLL: Duration = Duration::from_millis(50);
/// Rows of the transcript written to the normal screen on exit, unless
/// `BRUH_FULLSCREEN_SCROLLBACK` says otherwise (a number, `all`, or `0`).
const EXIT_ROWS: usize = 2_000;

/// The terminal on a conversation its own process hosts (RFC 0037), owned
/// by it: quitting stops or suspends a running turn as the inline terminal
/// does.
pub async fn run_embedded(
    start: link::Start,
    root: link::Root,
    opts: Options,
) -> Result<FinalSession> {
    run(start, root, opts, true).await
}

/// The terminal on a daemon's conversation: quitting only lets go of it.
pub async fn run_attached(start: link::Start, root: link::Root, opts: Options) -> Result<()> {
    run(start, root, opts, false).await.map(|_| ())
}

async fn next_news(root: &mut Option<link::Root>) -> Option<link::News> {
    match root {
        Some(root) => root.news.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_recovery(
    recoveries: &mut Option<tokio::sync::mpsc::UnboundedReceiver<link::Recovery>>,
) -> Option<link::Recovery> {
    match recoveries {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_earlier(
    earlier: &mut Option<tokio::sync::oneshot::Receiver<Vec<pb::Entry>>>,
) -> Option<Vec<pb::Entry>> {
    let Some(rx) = earlier else {
        return std::future::pending().await;
    };
    let items = rx.await.ok();
    *earlier = None;
    items
}

async fn next_exit(
    watch: &mut Option<tokio::sync::watch::Receiver<Option<ExitRequest>>>,
) -> Option<ExitRequest> {
    let Some(rx) = watch else {
        return std::future::pending().await;
    };
    loop {
        if let Some(request) = *rx.borrow_and_update() {
            return Some(request);
        }
        if rx.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

async fn next_notice(
    notices: &mut Option<tokio::sync::mpsc::UnboundedReceiver<String>>,
) -> Option<String> {
    match notices {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

type Term = Terminal<CrosstermBackend<std::io::Stdout>>;

/// One frame, synchronized: the terminal shows it whole or not yet.
fn paint(terminal: &mut Term, app: &mut App) -> Result<()> {
    queue_sync(terminal, true)?;
    terminal.draw(|frame| app.draw(frame))?;
    queue_sync(terminal, false)?;
    terminal.backend_mut().flush()?;
    Ok(())
}

fn queue_sync(terminal: &mut Term, begin: bool) -> Result<()> {
    let out = terminal.backend_mut();
    if begin {
        crossterm::queue!(out, BeginSynchronizedUpdate)?;
    } else {
        crossterm::queue!(out, EndSynchronizedUpdate)?;
    }
    Ok(())
}

async fn run(
    start: link::Start,
    root: link::Root,
    mut opts: Options,
    owned: bool,
) -> Result<FinalSession> {
    let link::Start {
        items,
        human_turns,
        provider,
        model,
        effort,
        cwd,
        home,
        cost,
        status,
        inbox,
        mut task_news,
        recoveries,
        earlier,
        ..
    } = start;
    let palette = opts.palette.borrow().clone();
    let mut app = App::new(Seed {
        provider,
        model,
        effort,
        cwd,
        home,
        cost,
        status,
        palette,
    });
    app.load(&items, human_turns);
    drop(items);
    let (mut earlier, _earlier_count) = match earlier {
        Some(earlier) => (Some(earlier.items), earlier.count),
        None => (None, 0),
    };
    let mut recoveries = recoveries;
    let mut exit = opts.exit.take();
    let mut notices = opts.notices.take();
    let daemon = opts.daemon.clone();

    let guard = term::Guard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;
    let mut events = EventStream::new();
    let mut root = Some(root);
    // `BRUH_FULLSCREEN_TRACE=path`: every input event and what it did.
    let mut trace = std::env::var_os("BRUH_FULLSCREEN_TRACE").and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    let mut suspended = false;
    let mut suspend_requested = false;

    if let Ok(size) = terminal.size() {
        app.resize(size.width);
    }
    paint(&mut terminal, &mut app)?;
    app.live = true;
    let mut painted = Instant::now();

    loop {
        if app.exit_ready() {
            break;
        }
        let now = Instant::now();
        if (app.toast_expired() || app.dirty || app.animating()) && now >= painted + FRAME {
            paint(&mut terminal, &mut app)?;
            painted = Instant::now();
        }
        inbox.frame_boundary();
        // When to wake with nothing else happening: never, when idle.
        let wake = if app.dirty || app.animating() {
            Some(painted + FRAME)
        } else if app.autoscroll != 0 {
            Some(painted + AUTOSCROLL)
        } else if app.running_turn.is_some()
            || app.blocks.iter().rev().take(8).any(|b| b.volatile())
        {
            Some(painted + TICK)
        } else {
            app.toast_due()
        };
        let mut input = false;
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(event)) => {
                    input = true;
                    let traced = trace.is_some().then(|| format!("{event:?}"));
                    let action = app.event(event);
                    if let (Some(file), Some(event)) = (&mut trace, traced) {
                        let _ = writeln!(file, "{event} -> {action:?} markers={:?}", app.map.markers);
                    }
                    match action {
                        Action::None => {}
                        Action::Submit(text) => {
                            if let Err(error) = inbox.push_user(text.clone()) {
                                app.composer.paste(&text);
                                app.message = Some(format!("not sent: {error}"));
                            } else {
                                app.sent += 1;
                                if let Some(agents) = &opts.agents {
                                    agents.human_input();
                                }
                            }
                        }
                        Action::Stop => stop(&root, &app),
                        Action::Quit => {
                            let probe = match (&daemon, owned && app.running_turn.is_some()) {
                                (Some(probe), true) => probe().await,
                                _ => false,
                            };
                            if probe {
                                app.quit.prompt = true;
                            } else {
                                app.quit.requested = true;
                                stop(&root, &app);
                            }
                        }
                        Action::QuitStop => {
                            app.quit.requested = true;
                            stop(&root, &app);
                        }
                        Action::QuitBackground => {
                            suspend_requested = true;
                            suspended = app.running_turn.is_some();
                            if let Some(root) = root.take() {
                                root.suspend();
                            }
                            break;
                        }
                        Action::Copy(text) => {
                            term::copy(&text);
                            let lines = text.lines().count();
                            app.toast(if lines > 1 {
                                format!("copied {lines} lines")
                            } else {
                                format!("copied {} chars", text.chars().count())
                            });
                        }
                        Action::ToggleMouse => {
                            app.mouse = !app.mouse;
                            guard.mouse(app.mouse);
                            app.selection = None;
                        }
                    }
                }
                // The terminal is gone: nobody asked to stop, so an owned
                // turn is left for whoever continues the journal.
                _ => {
                    if owned {
                        suspend_requested = true;
                        suspended = app.running_turn.is_some();
                        if let Some(root) = root.take() {
                            root.suspend();
                        }
                    }
                    break;
                }
            },
            news = next_news(&mut root) => match news {
                Some(news) => {
                    app.news(news);
                    // Everything already waiting goes into the same frame.
                    if let Some(root) = &mut root {
                        while let Ok(news) = root.news.try_recv() {
                            app.news(news);
                        }
                    }
                }
                None => break,
            },
            Some(recovery) = next_recovery(&mut recoveries) => {
                app.recover(&recovery);
                if let Some(applied) = recovery.applied {
                    let _ = applied.send(());
                }
                if let Some(more) = recovery.earlier {
                    earlier = Some(more.items);
                }
            }
            Some(items) = next_earlier(&mut earlier) => app.prepend(&items),
            Some(request) = next_exit(&mut exit) => {
                exit = None;
                match request {
                    ExitRequest::Suspend => {
                        suspend_requested = true;
                        suspended = app.running_turn.is_some();
                        if let Some(root) = root.take() {
                            root.suspend();
                        }
                        break;
                    }
                    ExitRequest::Stop => {
                        app.quit.requested = true;
                        stop(&root, &app);
                    }
                }
            }
            Some(notice) = next_notice(&mut notices) => app.diagnostic(notice),
            Some(_) = task_news.recv() => {}
            _ = tokio::time::sleep_until(wake.unwrap_or(now).into()), if wake.is_some() => {
                app.autoscroll_tick();
                if app.running_turn.is_some() && painted.elapsed() >= TICK {
                    app.frame = app.frame.wrapping_add(1);
                    app.dirty = true;
                }
            }
        }
        if input && app.dirty {
            // A key or a click is drawn at once, not at the next frame.
            paint(&mut terminal, &mut app)?;
            painted = Instant::now();
        }
    }

    let snapshot = inbox.snapshot();
    let effort = (app.status.effort != "default").then(|| app.status.effort.clone());
    let final_session = FinalSession {
        path: link::path(&snapshot.session_path),
        provider: app.status.provider.clone(),
        model: app.status.model.clone(),
        effort,
        steps: app.status.cost.steps,
        suspended,
        suspend_requested,
    };
    let columns = terminal.size().map(|size| size.width).unwrap_or(100);
    drop(terminal);
    drop(guard);
    write_scrollback(&mut app, columns);
    Ok(final_session)
}

/// Stop the running turn; idle, cancel what the host does meanwhile.
fn stop(root: &Option<link::Root>, app: &App) {
    if let Some(root) = root {
        match app.running_turn {
            Some(turn) => root.stop(turn),
            None => root.cancel_maintenance(),
        }
    }
}

/// The transcript's last rows to the normal screen, where they join native
/// scrollback as the inline terminal's do, and a line saying what happened.
fn write_scrollback(app: &mut App, columns: u16) {
    let rows = match std::env::var("BRUH_FULLSCREEN_SCROLLBACK").ok().as_deref() {
        Some("all") => usize::MAX,
        Some(n) => n.parse().unwrap_or(EXIT_ROWS),
        None => EXIT_ROWS,
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if rows > 0 && !app.blocks.is_empty() {
        app.resize(columns);
        let mut picked: Vec<(usize, usize)> = Vec::new();
        let mut b = app.blocks.len();
        while b > 0 && picked.len() < rows {
            b -= 1;
            let len = app.layout(b).rows.len();
            for r in (0..len).rev() {
                picked.push((b, r));
                if picked.len() >= rows {
                    break;
                }
            }
        }
        picked.reverse();
        for (b, r) in picked {
            let row = &app.layout(b).rows[r];
            let (bar, line) = draw::row_spans(row);
            let _ = term::write_row(&mut out, bar, line);
        }
    }
    let cost = &app.status.cost;
    let input = bruh_tui::kit::input_tokens(cost);
    let _ = writeln!(
        out,
        "\n\x1b[2mbruh · {} sent this run · {} steps · {}↑ {}↓ tokens in the session\x1b[0m",
        app.sent,
        cost.steps,
        bruh_core::fmt::abbrev(input),
        bruh_core::fmt::abbrev(cost.output),
    );
    let _ = out.flush();
}

#[cfg(test)]
mod tests;
