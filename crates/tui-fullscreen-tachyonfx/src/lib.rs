//! The default full-screen terminal renderer.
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
mod clipboard;
mod commands;
mod composer;
mod draw;
mod keys;
mod overlay;
mod sidebar;
mod term;
mod theme;
mod wrap;

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use bruh_core::action::Settings;
use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use bruh_tui::kit::Severity;
use bruh_tui::{BrowserGraphics, BrowserWake, ExitRequest, FinalSession, Options};
use bruh_tui::{link, names, selection};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use futures_util::future::BoxFuture;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use app::{Action, App, Seed};
pub use theme::{Depth, Kind as Theme};

/// The colours the configuration asks for (`tui.theme`, `tui.colors`,
/// `palette`); `BRUH_THEME` and `BRUH_COLORS` still win, and what is left
/// unset is detected.
#[derive(Clone, Debug, Default)]
pub struct Colours {
    pub theme: Option<Theme>,
    pub depth: Option<Depth>,
    /// The colours the palette configures for code, syntax and agents, other
    /// than the built-in scheme's: drawn as written on a light background,
    /// unless equal to a chrome role (which they then turn with).
    pub kept: Vec<[u8; 3]>,
}

/// The shortest time between two frames of streamed output: 60 a second.
/// Keys and mouse draw at once.
const FRAME: Duration = Duration::from_millis(16);
/// The spinner's and the clock's frame, while a turn or an agent runs.
const TICK: Duration = Duration::from_millis(80);
/// How often a drag past an edge scrolls.
const AUTOSCROLL: Duration = Duration::from_millis(50);
/// Rows of the transcript written to the normal screen on exit, unless
/// `BRUH_FULLSCREEN_SCROLLBACK` says otherwise (a number, `all`, or `0`).
const EXIT_ROWS: usize = 2_000;

impl Screen {
    /// Quitting an embedded conversation stops or suspends its turn.
    pub async fn run_embedded(
        self,
        start: link::Start,
        root: link::Root,
        opts: Options,
    ) -> Result<FinalSession> {
        run(self, start, root, opts, true).await
    }

    /// Quitting an attached conversation stops its turn if connected.
    pub async fn run_attached(
        self,
        start: link::Start,
        root: link::Root,
        opts: Options,
    ) -> Result<()> {
        run(self, start, root, opts, false).await.map(|_| ())
    }
}

/// What the running dictation reports, or never without one.
async fn next_dictation(
    dictation: &mut Option<bruh_tui::dictation::Dictating>,
) -> Option<bruh_tui::dictation::News> {
    match dictation {
        Some(dictation) => dictation.next().await,
        None => std::future::pending().await,
    }
}

async fn next_news(root: &mut Option<link::Root>) -> Option<link::News> {
    match root {
        Some(root) => root.news.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_connection(
    watch: &mut Option<tokio::sync::watch::Receiver<link::ConnectionState>>,
) -> Option<link::ConnectionState> {
    let Some(watch) = watch else {
        return std::future::pending().await;
    };
    watch.changed().await.ok()?;
    Some(watch.borrow_and_update().clone())
}

async fn next_change(watch: &mut Option<tokio::sync::watch::Receiver<u64>>) -> Option<()> {
    match watch {
        Some(watch) => watch.changed().await.ok(),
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
    panel: &mut tokio::sync::watch::Receiver<Arc<pb::Panel>>,
    settings: &mut Option<Settings>,
) {
    // Queued news and earlier history belong to the old projection.
    if let Some(root) = root {
        while root.news.try_recv().is_ok() {}
    }
    // A replacement snapshot describes that session, not a new preference.
    *settings = Preferences::settings(&recovery.status);
    app.recover(&recovery, path);
    // The adapter publishes the replacement before enqueueing recovery and
    // holds later updates until applied. Read even an empty panel here.
    app.replace_panel(panel.borrow_and_update().clone());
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

type PendingCopy = BoxFuture<'static, clipboard::Outcome>;

fn start_copy(app: &mut App, text: String) -> PendingCopy {
    app.toast = None;
    Box::pin(clipboard::copy(text))
}

fn copy_finished(app: &mut App, outcome: clipboard::Outcome) {
    match outcome {
        clipboard::Outcome::Copied(message) => app.toast(message),
        clipboard::Outcome::Requested => app.say("copy requested (OSC 52)"),
        clipboard::Outcome::Failed(error) => app.command_error(format!("copy failed: {error}")),
    }
}

// The outer select won't poll a copy after quit or during browser takeover.
// Let the bounded helper finish before yielding the terminal.
async fn finish_copy(app: &mut App, pending: &mut Option<PendingCopy>) {
    if let Some(copy) = pending.take() {
        copy_finished(app, copy.await);
    }
}

type PendingFork = BoxFuture<'static, Result<link::ForkOpening>>;
/// The providers' readiness, listed again for the one whose request failed.
type Readiness = (
    ProviderId,
    BoxFuture<'static, Result<pb::ListProvidersResponse>>,
);

async fn next_readiness(
    readiness: &mut Option<Readiness>,
) -> (ProviderId, Result<pb::ListProvidersResponse>) {
    match readiness {
        Some((provider, listing)) => (provider.clone(), listing.await),
        None => std::future::pending().await,
    }
}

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

struct Preferences {
    current: Option<Settings>,
    saves: selection::Saves,
}

impl Preferences {
    fn settings(status: &pb::AgentStatus) -> Option<Settings> {
        Some(Settings {
            provider: link::provider_id(status.provider.as_option()?),
            model: status.model.clone(),
            effort: (!status.effort.is_empty()).then(|| status.effort.clone()),
        })
    }

    fn news(
        &mut self,
        app: &mut App,
        news: link::News,
        selected: impl FnOnce() -> pb::InboxSnapshot,
    ) {
        if let link::News::Root(link::Change::Status(status)) = &news
            && let Some(settings) = Self::settings(status)
            && self.current.as_ref() != Some(&settings)
        {
            self.current = Some(settings.clone());
            self.saves.push(settings);
        }
        app.news(news, selected);
    }
}

/// The connection's handles the panels and `:` commands use.
struct Handles {
    inbox: std::sync::Arc<dyn link::Queue>,
    commands: std::sync::Arc<dyn link::CommandSource>,
    tasks: std::sync::Arc<dyn link::TaskView>,
    providers: Option<std::sync::Arc<dyn link::Providers>>,
    setup: Option<std::sync::Arc<dyn link::Setup>>,
    sessions: Option<std::sync::Arc<dyn link::Sessions>>,
    browser_profile: Option<std::sync::Arc<dyn bruh_tui::BrowserProfile>>,
    agents: Option<link::Agents>,
    mcp_runtime: Option<std::sync::Arc<bruh_tui::McpRuntime>>,
    mcp_control: Option<std::sync::Arc<dyn bruh_tui::McpControl>>,
    secrets: Option<std::sync::Arc<dyn bruh_tui::SecretControl>>,
}

impl Handles {
    /// A frame of what the host says now.
    fn paint(&self, terminal: &mut Term, app: &mut App) -> Result<()> {
        // Not heard, the host's agents are shown as they last were.
        if !app.connection.is_connected() {
            return paint(terminal, app);
        }
        app.beside = app::Beside {
            agents: self.agents.as_ref().map_or_else(Vec::new, |a| a.entries()),
            tasks: self.tasks.tally(),
            computer: self
                .agents
                .as_ref()
                .and_then(|agents| agents.entry("root"))
                .and_then(|root| root.execution.into_option()),
            inbox: self.inbox.snapshot(),
            plugins: self.commands.statuses(),
            commands: self.commands.names(),
        };
        paint(terminal, app)
    }

    /// Put pending secret requests to the human, as soon as no panel is open.
    fn ask_secrets(&self, app: &mut App) {
        use bruh_tui::overlays as o;
        if let Some(secrets) = &self.secrets
            && app.overlay.is_none()
            && !app.quit.requested
            && o::any_pending(&secrets.state())
        {
            app.open_overlay(Box::new(o::SecretRequests::open(
                secrets.clone(),
                o::ARMING,
            )));
        }
    }

    /// A request just failed: if its provider has a login, ask whether it
    /// needs one now.
    fn readiness(&self, provider: &ProviderId) -> Option<Readiness> {
        let providers = self.providers.as_ref()?;
        bruh_tui::supports_login(&providers.list(), provider)
            .then(|| (provider.clone(), providers.refresh()))
    }

    fn offer_sign_in(
        &self,
        app: &mut App,
        provider: ProviderId,
        list: Result<pb::ListProvidersResponse>,
    ) {
        use bruh_tui::overlays::{SignIn, needs_sign_in};
        match list {
            Ok(list) if app.status.provider == provider && needs_sign_in(&list, &provider) => {
                if app.overlay.is_some() {
                    // Once no panel is open.
                    app.sign_in_due = true;
                } else if let Some(providers) = &self.providers {
                    app.open_overlay(Box::new(SignIn::open(providers.clone(), provider)));
                }
            }
            Ok(_) => {}
            Err(error) => {
                let text = format!("could not check provider readiness: {error:#}");
                app.diagnostic(Severity::Warning, "login", text);
            }
        }
    }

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
                Some(store) => Box::new(o::Sessions::open(
                    store,
                    self.inbox.snapshot(),
                    app.name_saves.written(),
                )),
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
                    app.viewed().unwrap_or("root"),
                )),
                None => return app.message = Some("agents are unavailable in this session".into()),
            },
            Panel::Outputs => Box::new(o::Outputs::open(app.tool_calls())),
            Panel::Diagnostics => Box::new(o::Diagnostics::open(app.diagnostics.clone())),
            Panel::Secrets => match self.secrets.clone().and_then(o::Secrets::open) {
                Some(secrets) => Box::new(secrets),
                None => return app.message = Some("no password manager is configured".into()),
            },
            Panel::Setup => match (self.setup.clone(), self.providers.clone()) {
                (Some(host), Some(providers)) => Box::new(
                    bruh_tui::setup::Setup::open(host, providers, None)
                        .selecting(self.inbox.clone()),
                ),
                _ => return app.message = Some("this host sets up no providers".into()),
            },
            Panel::Help => Box::new(o::Help::open(commands::help(&app.beside.commands))),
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
            match bruh_tui::apply_browser_profile(control.as_ref(), &source) {
                Ok(message) => app.message = Some(message),
                Err(error) => app.command_error(format!("{error:#}")),
            }
        } else {
            match bruh_tui::overlays::BrowserProfiles::open(control.as_ref()) {
                Ok(panel) => app.open_overlay(Box::new(panel)),
                Err(error) => app.command_error(format!("{error:#}")),
            }
        }
        app.dirty = true;
    }

    /// A `:` command a plugin answers, as inline asks it.
    fn plugin(&self, app: &mut App, line: &str) {
        match self.commands.prepare(line) {
            Ok(Some(output)) => app.answered(&output.message.unwrap_or_default()),
            // The plugin is gone since the command was listed.
            Ok(None) => app.message = Some(format!("E492: Not an editor command: {line}")),
            Err(error) => {
                app.composer.paste(line);
                app.command_error(format!("{error:#}"));
            }
        }
    }

    /// A `:` command for the root's queue or the session.
    fn command(&self, app: &mut App, command: commands::Command, root: Option<&link::Root>) {
        use commands::Command;
        use link::ActionKind;
        let queue = |kind| self.inbox.push_action(link::action(kind));
        match command {
            Command::View(name) => app.view_agent(self.agents.as_ref(), &name),
            Command::Compact => {
                queue(ActionKind::Compact(true));
                app.message = Some("compacting…".into());
            }
            Command::Effort(level) => queue(ActionKind::Effort(level)),
            Command::GenerateName => queue(ActionKind::GenerateName(true)),
            Command::Cd(dir) => {
                let typed = dir.as_deref();
                match bruh_tui::kit::directory(typed, &app.look.places, app.previous_dir.as_deref())
                {
                    Some(dir) => queue(ActionKind::ChangeDirectory(dir.display().to_string())),
                    None if typed == Some("-") => {
                        app.command_error("E186: No previous directory".into());
                    }
                    None => app.command_error("cd: no home directory".into()),
                }
            }
            Command::Pwd => app.message = Some(app.status.cwd.clone()),
            Command::Name(name) => {
                let result = self
                    .inbox
                    .session_path()
                    .ok_or_else(|| anyhow::anyhow!("no session to name"))
                    .and_then(|path| app.name_saves.rename(path, &name, app.title.clone(), root));
                match result {
                    Ok(title) => {
                        app.title = title;
                        app.message = Some("saving session name…".into());
                    }
                    Err(error) => app.command_error(format!("{error:#}")),
                }
                app.dirty = true;
            }
            Command::Open(_)
            | Command::Find(_)
            | Command::Fork
            | Command::TogglePanel
            | Command::Browser
            | Command::BrowserProfile(_)
            | Command::Redraw
            | Command::Quit
            | Command::Say(_) => {}
        }
    }
}

type Term = Terminal<CrosstermBackend<std::io::Stdout>>;

/// Own the alternate screen from the first paint until the conversation closes.
pub struct Screen {
    terminal: Term,
    guard: term::Guard,
}

/// Paint before the conversation opens. The next frame reuses the same terminal
/// buffers, so only the newly available content needs painting.
pub fn early_frame(colours: Colours) -> Result<Screen> {
    let guard = term::Guard::enter(colours)?;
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
    Ok(Screen { terminal, guard })
}

/// Enter can reach the reader before the resize event. The card sees its own
/// dimensions; check the terminal that its last frame was drawn into.
fn terminal_event(
    app: &mut App,
    event: crossterm::event::Event,
    area: ratatui::layout::Rect,
    size: impl FnOnce() -> std::io::Result<(u16, u16)>,
) -> Action {
    if let Some(host) = &mut app.overlay
        && let crossterm::event::Event::Key(key) = &event
        && key.code == crossterm::event::KeyCode::Enter
        && size().ok() != Some((area.width, area.height))
    {
        host.panel.resized();
    }
    app.event(event)
}

/// One frame, synchronized: the terminal shows it whole or not yet.
fn paint(terminal: &mut Term, app: &mut App) -> Result<()> {
    queue_sync(terminal, true)?;
    terminal.draw(|frame| {
        app.draw(frame);
        theme::output().apply(frame.buffer_mut());
        app.encode_links(frame.buffer_mut());
    })?;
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
    screen: Screen,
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
        mut panel,
        connection,
        recoveries,
        earlier,
        ..
    } = start;
    let palette = opts.palette.borrow().clone();
    let mut preferences = Preferences {
        current: Some(Settings {
            provider: provider.clone(),
            model: model.clone(),
            effort: effort.clone(),
        }),
        saves: selection::Saves::new(opts.save_selection.take()),
    };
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
    app.name_saves = names::Saves::new(opts.sessions.clone());
    app.speech = opts.speech.clone();
    if let Some(shown) = opts.sessions.as_ref().and_then(|sessions| sessions.shown())
        && shown.path.as_deref().map(Path::new) == inbox.session_path().as_deref()
    {
        app.title = shown.name.filter(|name| !name.is_empty());
        app.title_revision = shown.revision;
    }
    app.setup_greeting = opts.greeting.clone();
    app.message = opts.greeting.take();
    app.load(&items, human_turns);
    app.replace_panel(panel.borrow_and_update().clone());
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
        setup: opts.setup.clone(),
        sessions: opts.sessions.clone(),
        browser_profile: opts.browser_profile.take(),
        agents: opts.agents.clone(),
        mcp_runtime: opts.mcp_runtime.clone(),
        mcp_control: opts.mcp_control.clone(),
        secrets: opts.secrets.clone(),
    };
    let mut agents_watch = opts.agents.as_ref().map(|agents| agents.subscribe());
    let mut plugins_watch = Some(handles.commands.subscribe());
    let mut tasks_watch = handles.tasks.subscribe_tally();
    let mut secrets_watch = opts.secrets.as_ref().map(|secrets| secrets.subscribe());
    // A panel that must be answered is open: keys are not the composer's.
    let mut asking = false;
    let mut recoveries = recoveries;
    let mut connection_watch = connection.as_ref().map(|connection| connection.subscribe());
    let offline = || {
        connection
            .as_ref()
            .is_some_and(|connection| !connection.state().is_connected())
    };
    let stop = |root: &Option<link::Root>, app: &App| {
        if !offline() {
            stop_root(root, app);
        }
    };
    let mut exit = opts.exit.take();
    let mut notices = opts.notices.take();
    let daemon = opts.daemon.clone();

    let Screen {
        mut terminal,
        mut guard,
    } = screen;
    let mut keys = guard.start_input()?;
    let mut title = bruh_tui::title::Title::new(std::io::stdout());
    let mut browser_graphics = BrowserGraphics::default();
    let mut root = Some(root);
    let mut pending_fork = None;
    let mut copying: Option<PendingCopy> = None;
    let mut readiness: Option<Readiness> = None;
    let mut suspended = false;
    let mut suspend_requested = false;

    if let Ok(size) = terminal.size() {
        app.resize(size.width);
    }
    if let Some(connection) = &connection {
        app.connection = connection.state();
    }
    handles.paint(&mut terminal, &mut app)?;
    app.live = true;
    let mut painted = Instant::now();
    let mut ticked = painted;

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
                &mut panel,
                &mut preferences.current,
            );
        }
        if app.exit_ready(offline()) {
            break;
        }
        title.set(app.title.as_deref())?;
        handles.ask_secrets(&mut app);
        if app.sign_in_due && app.overlay.is_none() && !app.quit.requested {
            app.sign_in_due = false;
            readiness = handles.readiness(&app.status.provider);
        }
        // Keys typed before a request was seen do not answer it, and keys
        // typed for one that is gone do not land in the composer.
        let (asks, must_answer) = app.overlay.as_mut().map_or((false, false), |host| {
            (host.panel.asks(), host.panel.must_answer())
        });
        if asks || (std::mem::replace(&mut asking, must_answer) && !must_answer) {
            handles.paint(&mut terminal, &mut app)?;
            painted = Instant::now();
            // A resize among them is taken up by the next frame.
            keys.drain();
            app.dirty = true;
        }
        let now = Instant::now();
        // By its own clock: streamed text paints more often than this.
        if app.ticking() && now >= ticked + TICK {
            app.frame = app.frame.wrapping_add(1);
            app.dirty = true;
            ticked = now;
        }
        if (app.toast_expired() || app.dirty || app.animating()) && now >= painted + FRAME {
            handles.paint(&mut terminal, &mut app)?;
            painted = Instant::now();
        }
        // A tick can reveal the installer after a resize. Discard input queued
        // before that disclosure, even when it wasn't the panel that woke us.
        if app.overlay.as_mut().is_some_and(|host| host.panel.asks()) {
            keys.drain();
            app.dirty = true;
        }
        inbox.frame_boundary();
        // When to wake with nothing else happening: never, when idle.
        let wake = if app.dirty || app.animating() {
            Some(painted + FRAME)
        } else if app.autoscroll != 0 {
            Some(painted + AUTOSCROLL)
        } else if app.ticking() {
            Some(ticked + TICK)
        } else if app.connection.counting_down() {
            Some(painted + bruh_tui::kit::COUNTDOWN)
        } else if let Some(dictating) = &app.dictation {
            // The listening clock's next second.
            Some(Instant::now() + dictating.tick())
        } else {
            app.toast_due()
        };
        let mut input = false;
        let mut action = Action::None;
        tokio::select! {
            event = keys.read_event() => match event {
                Some(Ok(event)) => {
                    input = true;
                    action = terminal_event(&mut app, event, terminal.get_frame().area(), crossterm::terminal::size);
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
                    preferences.news(&mut app, news, || inbox.snapshot());
                    // Everything already waiting goes into the same frame.
                    if let Some(root) = &mut root {
                        while !app.exit_ready(offline()) && let Ok(news) = root.news.try_recv() {
                            preferences.news(&mut app, news, || inbox.snapshot());
                        }
                    }
                }
                None => break,
            },
            Some(recovery) = next_recovery(&mut recoveries) => {
                apply_recovery(
                    &mut app,
                    &mut root,
                    &mut earlier,
                    recovery,
                    inbox.session_path().as_deref(),
                    &mut panel,
                    &mut preferences.current,
                );
            }
            Some(state) = next_connection(&mut connection_watch) => {
                // Also wakes a quit that was waiting for a turn end.
                app.connection_changed(state);
                if app.connection.is_connected() && let Some(agents) = &handles.agents {
                    app.refresh_view(agents);
                }
            }
            Some(()) = next_change(&mut agents_watch) => {
                if !offline() && let Some(agents) = &handles.agents {
                    app.refresh_view(agents);
                }
                app.dirty = true;
            }
            Some(()) = next_change(&mut plugins_watch) => app.dirty = true,
            Ok(()) = tasks_watch.changed() => app.dirty = true,
            // The next turn of the loop asks.
            Some(()) = next_change(&mut secrets_watch) => {}
            Ok(()) = panel.changed() => {
                app.replace_panel(panel.borrow_and_update().clone());
            }
            // Do not change composers beneath a dictation or a quit prompt.
            result = next_fork(&mut pending_fork),
                if !app.quit.requested
                    && !app.quit.prompt
                    && app.overlay.is_none()
                    && app.dictation.is_none() => {
                pending_fork = None;
                match result.and_then(|open| if app.switching { Ok(false) } else { open() }) {
                    Ok(true) => app.switching = true,
                    Ok(false) => app.message = Some("Fork saved. Ctrl-S to open it.".into()),
                    Err(error) => {
                        app.say(&format!("Fork: {error:#}"));
                        app.diagnostic(Severity::Error, "fork", format!("{error:#}"));
                    }
                }
                app.dirty = true;
            }
            (provider, list) = next_readiness(&mut readiness) => {
                readiness = None;
                handles.offer_sign_in(&mut app, provider, list);
            }
            Some(result) = preferences.saves.rx.recv() => {
                if let Err(error) = result {
                    let text = format!("selection not saved: {error}");
                    app.diagnostic(Severity::Error, "settings", text);
                }
            }
            Some(saved) = app.name_saves.rx.recv() => {
                app.name_saved(saved, inbox.session_path().as_deref());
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
            Some(notice) = next_notice(&mut notices) => {
                app.diagnostic(Severity::Warning, "runtime", notice);
            }
            step = overlay_changed(&mut app.overlay) => {
                action = app.overlay_step(step);
                let root = app.root_status();
                if let Some(host) = &mut app.overlay {
                    host.panel.root(&root);
                }
                app.dirty = true;
            }
            outcome = async { copying.as_mut().unwrap().await }, if copying.is_some() => {
                copying = None;
                copy_finished(&mut app, outcome);
            }
            Some(update) = task_news.recv() => app.task_update(update),
            news = next_dictation(&mut app.dictation) => {
                action = app.dictation_news(news);
            }
            _ = tokio::time::sleep_until(wake.unwrap_or(now).into()), if wake.is_some() => {
                app.autoscroll_tick();
                if app.dictation.is_some() || app.connection.counting_down() {
                    app.dirty = true;
                }
            }
        }
        match action {
            Action::None => {}
            Action::RetryConnection => {
                if let Some(connection) = connection.as_ref().filter(|_| offline()) {
                    connection.retry();
                    app.say("retrying the daemon now");
                }
            }
            Action::Submit(text) if offline() => {
                app.composer.paste(&text);
                if let Some(connection) = &connection {
                    connection.retry();
                }
                app.say("retrying the daemon · draft kept");
            }
            Action::Submit(text) if app.switching => {
                app.composer.paste(&text);
                app.message = Some("switching sessions…".into());
            }
            Action::Submit(text) if app.viewed().is_some() => {
                app.tell_viewed(handles.agents.as_ref(), &text);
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
                app.selected(inbox.select_session(generation, path));
            }
            Action::BrowserProfile(source) => handles.browser_profile(&mut app, source),
            Action::Browser => {
                finish_copy(&mut app, &mut copying).await;
                let Some(view) = opts.browser.clone().map(|view| view.pin()) else {
                    app.message = Some("this session has no browser to show".into());
                    continue;
                };
                if view.agents().is_empty() {
                    app.message = Some("this session has no browser to show".into());
                    continue;
                }
                browser_graphics.negotiate(&mut keys.reader).await;
                let mut departure = BrowserDeparture::Back;
                let shown = app.viewed().unwrap_or("root").to_owned();
                let result = browser_graphics.show(view.as_ref(), &shown, app.mouse, async || {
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
                                preferences.news(&mut app, news, || inbox.snapshot());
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
                            app.diagnostic(Severity::Warning, "runtime", notice);
                            BrowserWake::Redraw
                        }
                    };
                    Ok(wake)
                }).await;
                app.browser_returned(result, matches!(departure, BrowserDeparture::Back));
                match departure {
                    BrowserDeparture::Back => {}
                    BrowserDeparture::Recovery(recovery) => {
                        apply_recovery(
                            &mut app,
                            &mut root,
                            &mut earlier,
                            *recovery,
                            inbox.session_path().as_deref(),
                            &mut panel,
                            &mut preferences.current,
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
                app.replace_panel(panel.borrow_and_update().clone());
                // The modal wrote through its own terminal buffers. Restore
                // size and reset the conversation's buffers before painting.
                let size = terminal.size()?;
                app.resize(size.width);
                queue_sync(&mut terminal, true)?;
                terminal.clear()?;
                app.dirty = true;
            }
            Action::Stop => {
                if offline() {
                    app.say("disconnected · cannot stop");
                } else {
                    stop(&root, &app);
                }
            }
            Action::Quit => {
                let can_background = owned && !offline() && app.running_turn.is_some();
                let probe = match (&daemon, can_background) {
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
                copying = Some(start_copy(&mut app, text));
            }
            Action::Open(panel) => handles.open(&mut app, panel),
            Action::CycleEffort => {
                inbox.push_action(link::action(link::ActionKind::CycleEffort(true)));
            }
            Action::Plugin(line) => handles.plugin(&mut app, &line),
            Action::Command(command) => handles.command(&mut app, command, root.as_ref()),
            Action::Redraw => {
                let size = terminal.size()?;
                terminal.resize(size.into())?;
                app.dirty = true;
            }
            Action::ToggleMouse => {
                app.mouse = !app.mouse;
                guard.mouse(app.mouse);
                app.selection = None;
            }
        }
        if input && app.dirty {
            // A key or a click is drawn at once, not at the next frame.
            handles.paint(&mut terminal, &mut app)?;
            painted = Instant::now();
        }
    }

    finish_copy(&mut app, &mut copying).await;
    app.view_root();
    drop(pending_fork);
    let name_saves = std::mem::replace(&mut app.name_saves, names::Saves::new(None));
    let (name_errors, selection_errors) =
        tokio::join!(name_saves.finish(), preferences.saves.finish());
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
    guard.report_later();
    drop(guard);
    let errors = name_errors
        .into_iter()
        .map(|error| format!("session name not saved: {error}"))
        .chain(
            selection_errors
                .into_iter()
                .map(|error| format!("selection not saved: {error}")),
        );
    write_scrollback(&mut app, columns, errors);
    term::report_panics();
    Ok(final_session)
}

/// Stop the running turn; idle, cancel what the host does meanwhile.
fn stop_root(root: &Option<link::Root>, app: &App) {
    if let Some(root) = root {
        match app.running_turn {
            Some(turn) => root.stop(turn),
            None => root.cancel_maintenance(),
        }
    }
}

/// The transcript's last rows to the normal screen, where they join native
/// scrollback as the inline terminal's do, and a line saying what happened.
fn write_scrollback(app: &mut App, columns: u16, errors: impl IntoIterator<Item = String>) {
    let rows = match std::env::var("BRUH_FULLSCREEN_SCROLLBACK").ok().as_deref() {
        Some("all") => usize::MAX,
        Some(n) => n.parse().unwrap_or(EXIT_ROWS),
        None => EXIT_ROWS,
    };
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    if rows > 0 && !app.blocks.is_empty() {
        app.panel_open = false;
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
            if row.line.links.is_empty() {
                let _ = term::write_row(&mut out, row.bar, &row.line);
            } else if let Ok(bytes) =
                bruh_tui::kit::encode_row(adapted(&row.line), columns.saturating_sub(2))
            {
                let _ = term::write_gutter(&mut out, row.bar);
                let _ = out.write_all(&bytes);
                let _ = writeln!(out);
            }
        }
    }
    for error in errors {
        let line = ratatui::text::Line::raw(error);
        let _ = term::write_row(&mut out, None, &line);
    }
    // The resume hint follows from the caller; the run's numbers are the
    // footers' and the status bar's.
    let _ = writeln!(out);
    let _ = out.flush();
}

/// A row's colours for this terminal, for writers that encode it themselves.
fn adapted(row: &bruh_tui::kit::OutputRow) -> bruh_tui::kit::OutputRow {
    let output = theme::output();
    let mut row = row.clone();
    row.line.style = output.style(row.line.style);
    for span in &mut row.line.spans {
        span.style = output.style(span.style);
    }
    row
}

#[cfg(test)]
mod tests;
