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
mod commands;
mod composer;
mod draw;
mod overlay;
mod term;
mod theme;
mod wrap;

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use bruh_proto::pb;
use bruh_tui::link;
use bruh_tui::{BrowserGraphics, BrowserWake, ExitRequest, FinalSession, Keys, Options};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::future::BoxFuture;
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

fn apply_recovery(
    app: &mut App,
    root: &mut Option<link::Root>,
    earlier: &mut Option<tokio::sync::oneshot::Receiver<Vec<pb::Entry>>>,
    recovery: link::Recovery,
    path: Option<&Path>,
) {
    // Queued news and earlier history belong to the old projection.
    if let Some(root) = root {
        while root.news.try_recv().is_ok() {}
    }
    app.recover(&recovery, path);
    *earlier = recovery.earlier.map(|more| more.items);
    if let Some(applied) = recovery.applied {
        let _ = applied.send(());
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

type PendingFork = BoxFuture<'static, Result<link::ForkOpening>>;

async fn next_fork(fork: &mut Option<PendingFork>) -> Result<link::ForkOpening> {
    match fork {
        Some(fork) => fork.await,
        None => std::future::pending().await,
    }
}

async fn overlay_changed(overlay: &mut Option<overlay::Host>) -> bruh_tui::overlays::Step {
    match overlay {
        Some(host) => host.panel.changed().await,
        None => std::future::pending().await,
    }
}

/// The browser takes the screen, not the conversation or the input reader.
/// A route change or exit leaves the panel first, so it can hand back control.
enum BrowserDeparture {
    Back,
    Recovery(Box<link::Recovery>),
    Exit(ExitRequest),
    TerminalGone,
}

/// The connection's handles the panels and `:` commands use.
struct Handles {
    inbox: std::sync::Arc<dyn link::Queue>,
    commands: std::sync::Arc<dyn link::CommandSource>,
    tasks: std::sync::Arc<dyn link::TaskView>,
    providers: Option<std::sync::Arc<dyn link::Providers>>,
    sessions: Option<std::sync::Arc<dyn link::Sessions>>,
    browser_profile: Option<std::sync::Arc<dyn bruh_tui::BrowserProfile>>,
    agents: Option<link::Agents>,
    mcp_runtime: Option<std::sync::Arc<bruh_tui::McpRuntime>>,
    mcp_control: Option<std::sync::Arc<dyn bruh_tui::McpControl>>,
}

impl Handles {
    fn open(&self, app: &mut App, panel: commands::Panel) {
        use bruh_tui::overlays as o;
        use commands::Panel;
        let panel: Box<dyn o::Overlay> = match panel {
            Panel::Models => match self.providers.clone().and_then(|providers| {
                o::Picker::open(providers, self.inbox.clone(), &app.status.provider)
            }) {
                Some(picker) => Box::new(picker),
                None => return app.message = Some("no providers to pick from".into()),
            },
            Panel::Sessions => match self.sessions.clone() {
                Some(store) => Box::new(o::Sessions::open(store, self.inbox.snapshot())),
                None => return app.message = Some("session storage is disabled".into()),
            },
            Panel::Skills => Box::new(o::Skills::open(self.commands.clone())),
            Panel::Mcp => match self.mcp_runtime.clone() {
                Some(runtime) => Box::new(o::Mcp::open(runtime, self.mcp_control.clone())),
                None => {
                    return app.message = Some("MCP runtime is unavailable in this build".into());
                }
            },
            Panel::Tasks => Box::new(o::Tasks::open(self.tasks.clone(), app.look.places.clone())),
            Panel::Agents => match self.agents.clone() {
                Some(agents) => Box::new(o::Agents::open(
                    agents,
                    app.root_status(),
                    app.look.places.clone(),
                )),
                None => return app.message = Some("agents are unavailable in this session".into()),
            },
            Panel::Outputs => Box::new(o::Outputs::open(app.tool_calls())),
            Panel::Help => Box::new(o::Help::open(commands::help())),
        };
        app.open_overlay(panel);
    }

    fn browser_profile(&self, app: &mut App, source: Option<String>) {
        if app.running_turn.is_some() || app.switching {
            app.message = Some("finish or cancel the current activity first".into());
            return;
        }
        let Some(control) = &self.browser_profile else {
            app.message = Some("this build has no browser to give a profile to".into());
            return;
        };
        if let Some(source) = source {
            // Deliberately synchronous: another selection must not overtake
            // an import or unlink that is already underway.
            app.message = Some(
                match bruh_tui::apply_browser_profile(control.as_ref(), &source) {
                    Ok(message) => message,
                    Err(error) => format!("{error:#}"),
                },
            );
        } else {
            match bruh_tui::overlays::BrowserProfiles::open(control.as_ref()) {
                Ok(panel) => app.open_overlay(Box::new(panel)),
                Err(error) => app.message = Some(format!("{error:#}")),
            }
        }
        app.dirty = true;
    }

    /// A `:` command for the root's queue or the session.
    fn command(&self, app: &mut App, command: commands::Command) {
        use commands::Command;
        use link::ActionKind;
        let queue = |kind| self.inbox.push_action(link::action(kind));
        match command {
            Command::Compact => {
                queue(ActionKind::Compact(true));
                app.message = Some("compacting…".into());
            }
            Command::Effort(level) => queue(ActionKind::Effort(level)),
            Command::GenerateName => queue(ActionKind::GenerateName(true)),
            Command::Cd(dir) => {
                let home = app.look.places.home.clone();
                let dir = match (dir.as_deref(), home) {
                    (None | Some("~"), Some(home)) => Some(home),
                    (Some(path), Some(home)) if path.starts_with("~/") => {
                        Some(home.join(&path[2..]))
                    }
                    (Some(path), _) => Some(path.into()),
                    (None, None) => None,
                };
                match dir {
                    Some(dir) => queue(ActionKind::ChangeDirectory(dir.display().to_string())),
                    None => app.message = Some("cd: no home directory".into()),
                }
            }
            Command::Pwd => app.message = Some(app.status.cwd.clone()),
            Command::Name(name) => {
                let Some(sessions) = self.sessions.clone() else {
                    return app.message = Some("session storage is disabled".into());
                };
                let Some(shown) = sessions.shown() else {
                    return app.message = Some("no saved session to name yet".into());
                };
                let title = if name == "-" { String::new() } else { name };
                let rename = sessions.rename(pb::RenameConversationRequest {
                    id: shown.id.clone(),
                    title: title.clone(),
                    ..Default::default()
                });
                // The connection's title news follows; the name shows at once.
                tokio::spawn(async move {
                    let _ = rename.await;
                });
                app.title = (!title.is_empty()).then(|| title.clone());
                app.message = Some(if title.is_empty() {
                    "session name cleared".into()
                } else {
                    format!("session named: {title}")
                });
            }
            Command::Open(_)
            | Command::Fork
            | Command::Browser
            | Command::BrowserProfile(_)
            | Command::Quit
            | Command::Say(_) => {}
        }
    }
}

type Term = Terminal<CrosstermBackend<std::io::Stdout>>;

/// The terminal, set up and painted before the conversation was open.
static EARLY: std::sync::Mutex<Option<term::Guard>> = std::sync::Mutex::new(None);

/// Take the screen and paint the chrome now, before the host is built and
/// the conversation opened: what the human sees at once, filled in when
/// [`run_embedded`] or [`run_attached`] starts. Call [`release_early`]
/// once the terminal is no longer going to start, so an error is printed on
/// the normal screen.
pub fn early_frame() -> Result<()> {
    let guard = term::Guard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;
    let mut app = App::new(Seed {
        provider: bruh_core::provider::ProviderId::default_instance("bruh"),
        model: String::new(),
        effort: None,
        cwd: std::env::current_dir().unwrap_or_default(),
        home: std::env::var_os("HOME").map(Into::into),
        cost: pb::Cost::default(),
        status: pb::AgentStatus::default(),
        palette: bruh_tui::Palette::default(),
    });
    app.opening = true;
    if let Ok(size) = terminal.size() {
        app.resize(size.width);
    }
    paint(&mut terminal, &mut app)?;
    bruh_core::startup::mark("terminal: early frame");
    *EARLY.lock().unwrap_or_else(|e| e.into_inner()) = Some(guard);
    Ok(())
}

/// Give the screen back if [`early_frame`] took it and nothing used it.
pub fn release_early() {
    drop(EARLY.lock().unwrap_or_else(|e| e.into_inner()).take());
}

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
        commands: start_commands,
        tasks: start_tasks,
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
    bruh_core::startup::mark("terminal: run starts");
    app.load(&items, human_turns);
    drop(items);
    let (mut earlier, _earlier_count) = match earlier {
        Some(earlier) => (Some(earlier.items), earlier.count),
        None => (None, 0),
    };
    let handles = Handles {
        inbox: inbox.clone(),
        commands: start_commands,
        tasks: start_tasks,
        providers: opts.providers.clone(),
        sessions: opts.sessions.clone(),
        browser_profile: opts.browser_profile.take(),
        agents: opts.agents.clone(),
        mcp_runtime: opts.mcp_runtime.clone(),
        mcp_control: opts.mcp_control.clone(),
    };
    let mut recoveries = recoveries;
    let mut exit = opts.exit.take();
    let mut notices = opts.notices.take();
    let daemon = opts.daemon.clone();

    let early = EARLY.lock().unwrap_or_else(|e| e.into_inner()).take();
    let fresh = early.is_none();
    let guard = match early {
        Some(guard) => guard,
        None => term::Guard::enter()?,
    };
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    // After an early frame the screen holds what it painted, which this
    // terminal's first diff knows nothing of: clear it in the same
    // synchronized update as the first real frame.
    if !fresh {
        crossterm::queue!(std::io::stdout(), BeginSynchronizedUpdate)?;
    }
    terminal.clear()?;
    let mut keys = Keys::start();
    let mut browser_graphics = BrowserGraphics::default();
    let mut root = Some(root);
    // `BRUH_FULLSCREEN_TRACE=path`: every input event and what it did.
    let mut trace = std::env::var_os("BRUH_FULLSCREEN_TRACE").and_then(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    let mut pending_fork = None;
    let mut suspended = false;
    let mut suspend_requested = false;

    if let Ok(size) = terminal.size() {
        app.resize(size.width);
    }
    bruh_core::startup::mark("terminal: screen set up");
    paint(&mut terminal, &mut app)?;
    bruh_tui::kit::first_frame();
    app.live = true;
    let mut painted = Instant::now();

    loop {
        // A fork or picker selection adopts its route synchronously. Apply
        // that projection before a key can act on its old composer or turn.
        if let Some(recovery) = recoveries.as_mut().and_then(|rx| rx.try_recv().ok()) {
            apply_recovery(
                &mut app,
                &mut root,
                &mut earlier,
                recovery,
                inbox.session_path().as_deref(),
            );
        }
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
        let mut action = Action::None;
        tokio::select! {
            event = keys.read_event() => match event {
                Some(Ok(event)) => {
                    input = true;
                    let traced = trace.is_some().then(|| format!("{event:?}"));
                    action = app.event(event);
                    if let (Some(file), Some(event)) = (&mut trace, traced) {
                        let _ = writeln!(file, "{event} -> {action:?} markers={:?}", app.map.markers);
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
                apply_recovery(
                    &mut app, &mut root, &mut earlier, recovery, inbox.session_path().as_deref(),
                );
            }
            result = next_fork(&mut pending_fork),
                if !app.quit.requested && !app.quit.prompt && app.overlay.is_none() => {
                pending_fork = None;
                match result.and_then(|open| if app.switching { Ok(false) } else { open() }) {
                    Ok(true) => app.switching = true,
                    Ok(false) => app.message = Some("Fork saved. Ctrl-S to open it.".into()),
                    Err(error) => app.message = Some(format!("Fork: {error:#}")),
                }
                app.dirty = true;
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
                        pending_fork = None;
                        app.quit.requested = true;
                        stop(&root, &app);
                    }
                }
            }
            Some(notice) = next_notice(&mut notices) => app.diagnostic(notice),
            step = overlay_changed(&mut app.overlay) => {
                action = app.overlay_step(step);
                let root = app.root_status();
                if let Some(host) = &mut app.overlay {
                    host.panel.root(&root);
                }
                app.dirty = true;
            }
            Some(_) = task_news.recv() => {}
            _ = tokio::time::sleep_until(wake.unwrap_or(now).into()), if wake.is_some() => {
                app.autoscroll_tick();
                if app.running_turn.is_some() && painted.elapsed() >= TICK {
                    app.frame = app.frame.wrapping_add(1);
                    app.dirty = true;
                }
            }
        }
        match action {
            Action::None => {}
            Action::Submit(text) if app.switching => {
                app.composer.paste(&text);
                app.message = Some("switching sessions…".into());
            }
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
            Action::Fork => {
                app.message = Some(if app.switching {
                    "cannot fork while switching sessions".into()
                } else if pending_fork.is_some() {
                    "A fork is already in progress".into()
                } else {
                    pending_fork = Some(inbox.clone().fork(inbox.generation()));
                    "Forking…".into()
                });
            }
            Action::SelectSession { generation, path } => {
                // A newer selection wins even before its generation changes.
                // The host can still save a fork it has already started.
                pending_fork = None;
                match inbox.select_session(generation, path) {
                    link::Selected::Done => app.switching = true,
                    link::Selected::Changed => {
                        app.message = Some(
                            "session changed while the panel was open; reopen it to select".into(),
                        );
                    }
                    link::Selected::Said(message) => app.message = Some(message),
                }
            }
            Action::BrowserProfile(source) => handles.browser_profile(&mut app, source),
            Action::Browser => {
                let Some(view) = opts.browser.clone().map(|view| view.pin()) else {
                    app.message = Some("this session has no browser to show".into());
                    continue;
                };
                if view.agents().is_empty() {
                    app.message = Some("this session has no browser to show".into());
                    continue;
                }
                browser_graphics.negotiate(&mut keys).await;
                let mut departure = BrowserDeparture::Back;
                let result = browser_graphics.show(view.as_ref(), "root", app.mouse, async || {
                    inbox.frame_boundary();
                    let wake = tokio::select! {
                        biased;
                        Some(recovery) = next_recovery(&mut recoveries) => {
                            departure = BrowserDeparture::Recovery(Box::new(recovery));
                            BrowserWake::Input(None)
                        }
                        Some(request) = next_exit(&mut exit) => {
                            departure = BrowserDeparture::Exit(request);
                            BrowserWake::Input(None)
                        }
                        event = keys.read_event() => {
                            match &event {
                                Some(Ok(crossterm::event::Event::Resize(width, _))) => app.resize(*width),
                                Some(Ok(_)) => {},
                                _ => departure = BrowserDeparture::TerminalGone,
                            }
                            BrowserWake::Input(event)
                        }
                        news = next_news(&mut root) => {
                            if let Some(news) = news {
                                app.news(news);
                                BrowserWake::Redraw
                            } else {
                                departure = BrowserDeparture::TerminalGone;
                                BrowserWake::Input(None)
                            }
                        }
                        Some(items) = next_earlier(&mut earlier) => {
                            app.prepend(&items);
                            BrowserWake::Redraw
                        }
                        Some(notice) = next_notice(&mut notices) => {
                            app.diagnostic(notice);
                            BrowserWake::Redraw
                        }
                    };
                    Ok(wake)
                }).await;
                match departure {
                    BrowserDeparture::Back => match result {
                        Ok(message) => app.message = message,
                        Err(error) => app.message = Some(format!("Browser: {error:#}")),
                    },
                    BrowserDeparture::Recovery(recovery) => {
                        apply_recovery(
                            &mut app,
                            &mut root,
                            &mut earlier,
                            *recovery,
                            inbox.session_path().as_deref(),
                        );
                    }
                    BrowserDeparture::Exit(ExitRequest::Stop) => {
                        exit = None;
                        pending_fork = None;
                        app.quit.requested = true;
                        stop(&root, &app);
                    }
                    BrowserDeparture::Exit(ExitRequest::Suspend)
                    | BrowserDeparture::TerminalGone => {
                        if owned || matches!(departure, BrowserDeparture::Exit(_)) {
                            suspend_requested = true;
                            suspended = app.running_turn.is_some();
                            if let Some(root) = root.take() {
                                root.suspend();
                            }
                        }
                        break;
                    }
                }
                // The modal wrote through its own terminal buffers. Restore
                // size and reset the conversation's buffers before painting.
                let size = terminal.size()?;
                app.resize(size.width);
                queue_sync(&mut terminal, true)?;
                terminal.clear()?;
                app.dirty = true;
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
                    pending_fork = None;
                    app.quit.requested = true;
                    stop(&root, &app);
                }
            }
            Action::QuitStop => {
                pending_fork = None;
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
            Action::Open(panel) => handles.open(&mut app, panel),
            Action::CycleEffort => {
                inbox.push_action(link::action(link::ActionKind::CycleEffort(true)));
            }
            Action::Command(command) => handles.command(&mut app, command),
            Action::ToggleMouse => {
                app.mouse = !app.mouse;
                guard.mouse(app.mouse);
                app.selection = None;
            }
        }
        if input && app.dirty {
            // A key or a click is drawn at once, not at the next frame.
            paint(&mut terminal, &mut app)?;
            painted = Instant::now();
        }
    }

    drop(pending_fork);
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
    // The resume hint follows from the caller; the run's numbers are the
    // footers' and the status bar's.
    let _ = writeln!(out);
    let _ = out.flush();
}

#[cfg(test)]
mod tests;
