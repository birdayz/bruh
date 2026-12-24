//! Frontend-owned live roots. Navigation never replaces an agent's session.

use super::*;
use bruh_core::snapshot::SessionSnapshot;
use futures_util::future::{BoxFuture, select_all};

#[cfg(test)]
mod tests;

/// Application construction, not a clone of the source's tool registry or tree.
pub trait ForkFactory: Send + Sync {
    fn create(&self, snapshot: SessionSnapshot) -> BoxFuture<'static, Result<HostedSession>>;
    /// Open an existing saved journal as a fresh isolated session (for `sessions.switch`).
    fn open_saved(&self, _path: std::path::PathBuf) -> BoxFuture<'static, Result<HostedSession>> {
        Box::pin(async {
            Err(anyhow::anyhow!(
                "session switching is unavailable in this frontend"
            ))
        })
    }
}

/// Session-scoped application resources (MCP, config generations, compute, etc.).
/// Implementations must also revoke their authority on Drop, for cancellation or
/// an externally dropped frontend. Normal exit calls shutdown and awaits it.
pub trait SessionResources: Send {
    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()>;
}

pub struct HostedSession {
    pub agent: Agent,
    pub options: Options,
    pub resources: Box<dyn SessionResources>,
}

pub(super) struct Runner {
    driver: Option<tokio::task::JoinHandle<Agent>>,
    resources: Option<Box<dyn SessionResources>>,
    tasks: bruh_core::task::Tasks,
    agents: Option<link::Agents>,
}

async fn close_resources(resources: Box<dyn SessionResources>) {
    // Cancelling this future drops the resource guard and revokes its owners.
    let _ = tokio::time::timeout(bruh_core::process::GRACE, resources.shutdown()).await;
}

impl Runner {
    pub(super) fn new(
        driver: tokio::task::JoinHandle<Agent>,
        resources: Box<dyn SessionResources>,
        tasks: bruh_core::task::Tasks,
        agents: Option<link::Agents>,
    ) -> Self {
        Self {
            driver: Some(driver),
            resources: Some(resources),
            tasks,
            agents,
        }
    }

    async fn shutdown(mut self) {
        let grace = bruh_core::process::GRACE;
        // The agent the loop hands back stays alive until its operations have
        // had their graceful shutdown: dropping it cancels them outright, and
        // a suspended turn's background commands deserve their `SIGTERM` too.
        let mut agent = None;
        if let Some(driver) = self.driver.as_mut() {
            match tokio::time::timeout(grace, &mut *driver).await {
                Ok(Ok(returned)) => agent = Some(returned),
                Ok(Err(_)) => {}
                Err(_) => driver.abort(),
            }
        }
        // Keep the handle in self until the bounded wait has finished, so an
        // outer host deadline still aborts it through Drop rather than detaches.
        self.driver.take();
        let agents = async {
            if let Some(agents) = &self.agents {
                agents.shutdown(grace).await;
            }
        };
        tokio::join!(self.tasks.shutdown(grace), agents);
        drop(agent);
        if let Some(resources) = self.resources.take() {
            close_resources(resources).await;
        }
    }

    /// Observed teardown under ONE shared `timeout` deadline for `sessions.switch`.
    async fn shutdown_observed(
        mut self,
        timeout: Duration,
        kill_now: tokio::sync::watch::Receiver<bool>,
        progress: tokio::sync::mpsc::UnboundedSender<bruh_core::switching::SwitchProgress>,
        target_id: String,
        target_label: String,
    ) {
        let total_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        let send = |processes: usize, active_agents: usize, remaining: Duration| {
            let _ = progress.send(bruh_core::switching::SwitchProgress {
                phase: bruh_core::switching::SwitchPhase::Closing,
                target_id: target_id.clone(),
                target_label: target_label.clone(),
                remaining_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                total_ms,
                processes,
                active_agents,
                error: None,
            });
        };
        let root_scope = self.tasks.scope().clone();
        let local_agents = self
            .agents
            .as_ref()
            .and_then(|agents| agents.local())
            .cloned();
        if let Some(agents) = local_agents {
            agents
                .shutdown_observed(timeout, kill_now, Some(root_scope), send)
                .await;
        } else {
            bruh_core::process::terminate_scopes_observed(
                &[root_scope],
                timeout,
                kill_now,
                |processes, remaining| send(processes, 0, remaining),
            )
            .await;
        }
        let grace = bruh_core::process::GRACE;
        if let Some(driver) = self.driver.as_mut()
            && tokio::time::timeout(grace, &mut *driver).await.is_err()
        {
            driver.abort();
        }
        self.driver.take();
        self.tasks.finish_shutdown(grace).await;
        if let Some(resources) = self.resources.take() {
            close_resources(resources).await;
        }
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(driver) = self.driver.take() {
            driver.abort();
        }
    }
}

enum PreparedTarget {
    Fresh(Box<HostedSession>),
    ExistingLive(u64),
}

enum SwitchJob {
    Preparing {
        source_live_id: u64,
        req: bruh_core::switching::SwitchRequest,
        source_label: String,
        source_id: Option<String>,
        task: tokio::task::JoinHandle<Result<HostedSession>>,
    },
    Closing {
        source_live_id: u64,
        req: bruh_core::switching::SwitchRequest,
        source_label: String,
        source_id: Option<String>,
        prepared: PreparedTarget,
        kill_now: tokio::sync::watch::Sender<bool>,
        progress_rx: tokio::sync::mpsc::UnboundedReceiver<bruh_core::switching::SwitchProgress>,
        teardown: tokio::task::JoinHandle<()>,
    },
}

#[derive(Default)]
pub(super) struct Host {
    views: Vec<Ui>,
    runners: std::collections::BTreeMap<u64, Runner>,
    pending: Option<tokio::task::JoinHandle<Result<HostedSession>>>,
    switching: Option<SwitchJob>,
    next_id: u64,
    next_view: usize,
}

impl Host {
    pub(super) fn register_runner(&mut self, live_id: u64, runner: Runner) {
        self.runners.insert(live_id, runner);
    }

    pub(super) fn force_switch_teardown(&self) -> bool {
        if let Some(SwitchJob::Closing { kill_now, .. }) = &self.switching {
            let _ = kill_now.send(true);
            true
        } else {
            false
        }
    }
}

impl Host {
    pub(super) fn fork_status(&self) -> Option<&'static str> {
        self.pending
            .as_ref()
            .map(|_| "Fork initializing · source continues")
    }

    pub(super) fn activity(&self, selected: u64) -> Option<String> {
        (!self.views.is_empty()).then(|| {
            let working = self
                .views
                .iter()
                .filter(|ui| ui.running_turn.is_some())
                .count();
            format!(
                "live {} · {working} working in background · :live",
                selected + 1
            )
        })
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.abort();
        }
        if let Some(job) = self.switching.take() {
            match job {
                SwitchJob::Preparing { task, .. } => task.abort(),
                SwitchJob::Closing { teardown, .. } => teardown.abort(),
            }
        }
    }
}

impl Ui {
    pub(super) fn fork(&mut self) {
        let result = (|| -> Result<()> {
            anyhow::ensure!(
                self.viewing.is_none(),
                "fork the root view, not a child agent"
            );
            let host = self
                .live
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("live session host unavailable"))?;
            anyhow::ensure!(host.pending.is_none(), "a fork is already initializing");
            anyhow::ensure!(host.views.len() < 15, "live session limit reached (16)");
            let factory =
                self.opts.forks.clone().ok_or_else(|| {
                    anyhow::anyhow!("live forks are unavailable in this frontend")
                })?;
            // Capture now, before any setup await. Pending inbox input and live
            // deltas never enter the factory's immutable source publication.
            let snapshot = self
                .snapshots
                .as_ref()
                .and_then(|snapshots| snapshots())
                .ok_or_else(|| anyhow::anyhow!("no committed snapshot available"))?
                .capture()?;
            host.pending = Some(tokio::spawn(factory.create(snapshot)));
            Ok(())
        })();
        self.message = Some(match result {
            Ok(()) => {
                "Fork initializing; source continues. The fork opens with an empty composer.".into()
            }
            Err(error) => format!("{error:#}"),
        });
        self.dirty = true;
    }

    /// Called only in the main loop, never while a panel pins the selected
    /// view's generation. Construction itself keeps running behind panels.
    pub(super) async fn fork_ready(
        &mut self,
        result: Result<HostedSession>,
        width: usize,
    ) -> Result<()> {
        let session = match result {
            Ok(session) => session,
            Err(error) => {
                self.message = Some(format!("fork failed: {error:#}"));
                self.diagnostic(Severity::Error, "fork", format!("{error:#}"));
                return Ok(());
            }
        };
        self.adopt(session, width).await
    }

    async fn adopt(&mut self, mut session: HostedSession, width: usize) -> Result<()> {
        let agents = session.options.agents.clone();
        let tasks = session.agent.tasks().clone();
        let start = link::Start::local(
            &mut session.agent,
            session.options.sessions.clone(),
            session.options.providers.clone(),
        );
        let ui = Self::new(start, session.options, width).await;
        let mut ui = match ui {
            Ok(ui) => ui,
            Err(error) => {
                let grace = bruh_core::process::GRACE;
                tokio::join!(session.agent.tasks().shutdown(grace), async {
                    if let Some(agents) = agents {
                        agents.shutdown(grace).await;
                    }
                });
                close_resources(session.resources).await;
                self.message = Some(format!("fork view failed: {error:#}"));
                return Ok(());
            }
        };
        let (root, driver) = bruh_core::driver::start_owned(session.agent);
        ui.root = Some(root);
        ui.context_known = false;
        let mut host = self.live.take().expect("live host");
        host.next_id += 1;
        ui.live_id = host.next_id;
        host.runners.insert(
            ui.live_id,
            Runner {
                driver: Some(tokio::spawn(driver)),
                resources: Some(session.resources),
                tasks,
                agents: ui.opts.agents.clone(),
            },
        );
        ui.message = Some(
            "Fork ready · committed history only; source work continues · :live to switch".into(),
        );
        host.views.push(ui);
        self.live = Some(host);
        self.select_live(self.live.as_ref().unwrap().views.len() - 1);
        Ok(())
    }

    fn select_live(&mut self, index: usize) {
        let Some(mut host) = self.live.take() else {
            return;
        };
        if let Some(view) = host.views.get_mut(index) {
            std::mem::swap(self, view);
            self.rebuild_requested = true;
        }
        self.live = Some(host);
    }

    /// A hosted terminal opens saved journals via the same fresh composition
    /// and teardown path as a script switch. The panel's snapshot only names
    /// the destination; the factory re-opens it under the authoritative lease.
    pub(super) fn select_saved_session(
        &mut self,
        generation: u64,
        selected: bruh_core::session_store::SessionInfo,
    ) {
        use bruh_core::switching::{SwitchStops, SwitchTarget, same_file, session_handle};

        let current = self.inbox.snapshot();
        if current.generation != generation {
            self.message =
                Some("session changed while the panel was open; reopen it to select".into());
            self.dirty = true;
            return;
        }
        if self.focus_live_path(&selected.path) {
            return;
        }
        // Attached terminals delegate Resume to the daemon's fresh-open route.
        // Unhosted embeddings may still implement the legacy action themselves.
        let Some(inbox) = self.inbox.local().filter(|_| self.opts.forks.is_some()) else {
            self.queue_panel_selection(
                generation,
                bruh_core::action::Action::Resume(selected.path),
            );
            return;
        };
        if let Some(path) = current
            .session_path
            .filter(|path| same_file(path, &selected.path))
        {
            // Same-journal refresh keeps its own installation and writer. Use
            // the writer's path so an alias cannot request a second lease.
            self.queue_panel_selection(generation, bruh_core::action::Action::Resume(path));
            return;
        }
        let Some(host) = &self.live else {
            self.message = Some("live session host unavailable".into());
            self.dirty = true;
            return;
        };
        let agents = self.opts.agents.as_ref().and_then(|table| table.local());
        let processes = host
            .runners
            .get(&self.live_id)
            .map_or(0, |runner| runner.tasks.scope().group_count())
            + agents.map_or(0, bruh_agents::Agents::active_process_count);
        let stops = SwitchStops {
            processes,
            active_agents: agents.map_or(0, bruh_agents::Agents::active_count),
        };
        let target = SwitchTarget {
            id: session_handle(&selected.path),
            path: selected.path,
            name: selected.name,
            provider: selected.meta.provider,
            model: selected.meta.model,
            project: selected.meta.cwd,
        };
        self.message = Some(
            match inbox.queue_switch_for(generation, None, target, None, stops) {
                Ok(req) => format!("opening {} at the next idle boundary", req.target.label()),
                Err(error) => error,
            },
        );
        self.dirty = true;
    }

    /// Saved-session navigation must not resume a journal already owned by a
    /// different live root; selecting that identity simply focuses its view.
    fn focus_live_path(&mut self, path: &Path) -> bool {
        let index = self.live.as_ref().and_then(|host| {
            host.views.iter().position(|ui| {
                ui.inbox
                    .snapshot()
                    .session_path
                    .as_deref()
                    .is_some_and(|live| bruh_core::switching::same_file(live, path))
            })
        });
        if let Some(index) = index {
            self.select_live(index);
            true
        } else {
            false
        }
    }

    /// Whether any live root, selected or not, is running a turn.
    pub(super) fn any_turn_running(&self) -> bool {
        self.running_turn.is_some()
            || self
                .live
                .as_ref()
                .is_some_and(|host| host.views.iter().any(|ui| ui.running_turn.is_some()))
    }

    /// Whether a daemon would adopt a turn left running in its journal.
    pub(super) async fn background_possible(&self) -> bool {
        match &self.opts.daemon {
            Some(probe) => probe().await,
            None => false,
        }
    }

    /// End every live root's loop without stopping its turn: the journal
    /// keeps saying the turn is running, and the next executor continues it
    /// (RFC 0035). The way out for a host shutdown the human did not ask to
    /// be a stop.
    pub(super) fn suspend_all(&mut self) {
        self.suspend_requested = true;
        self.suspended |= self.any_turn_running();
        if let Some(root) = self.root.take() {
            root.suspend();
        }
        if let Some(host) = &mut self.live {
            for ui in &mut host.views {
                if let Some(root) = ui.root.take() {
                    root.suspend();
                }
            }
        }
    }

    pub(super) fn stop_all(&mut self) {
        self.stop_turn();
        if let Some(host) = &mut self.live {
            for ui in &mut host.views {
                ui.stop_turn();
            }
        }
    }

    pub(super) async fn shutdown_live(&mut self) {
        self.root.take();
        let Some(mut host) = self.live.take() else {
            return;
        };
        for ui in &mut host.views {
            ui.root.take();
            ui.metadata.cancel();
        }
        let pending = host.pending.take();
        let construction = async move {
            if let Some(mut pending) = pending {
                pending.abort();
                // A completed result still owns resources and must be closed,
                // not leaked merely because quit won the race with adoption.
                let grace = bruh_core::process::GRACE;
                if let Ok(Ok(Ok(session))) = tokio::time::timeout(grace, &mut pending).await {
                    tokio::join!(session.agent.tasks().shutdown(grace), async {
                        if let Some(agents) = &session.options.agents {
                            agents.shutdown(grace).await;
                        }
                    });
                    close_resources(session.resources).await;
                }
            }
        };
        let switch_cleanup = host.switching.take();
        let runners: Vec<Runner> = std::mem::take(&mut host.runners).into_values().collect();
        let switch_close = async move {
            if let Some(job) = switch_cleanup {
                let grace = bruh_core::process::GRACE;
                match job {
                    SwitchJob::Preparing { mut task, .. } => {
                        task.abort();
                        if let Ok(Ok(Ok(session))) = tokio::time::timeout(grace, &mut task).await {
                            tokio::join!(session.agent.tasks().shutdown(grace), async {
                                if let Some(agents) = &session.options.agents {
                                    agents.shutdown(grace).await;
                                }
                            });
                            close_resources(session.resources).await;
                        }
                    }
                    SwitchJob::Closing {
                        prepared,
                        kill_now,
                        mut teardown,
                        ..
                    } => {
                        let _ = kill_now.send(true);
                        let _ = tokio::time::timeout(grace, &mut teardown).await;
                        if let PreparedTarget::Fresh(session) = prepared {
                            tokio::join!(session.agent.tasks().shutdown(grace), async {
                                if let Some(agents) = &session.options.agents {
                                    agents.shutdown(grace).await;
                                }
                            });
                            close_resources(session.resources).await;
                        }
                    }
                }
            }
        };
        let saves = futures_util::future::join_all(host.views.iter_mut().map(|ui| async move {
            let names = std::mem::replace(&mut ui.name_saves, names::Saves::new(None));
            let _ = names.finish().await;
            let selections =
                std::mem::replace(&mut ui.selection_saves, selection::Saves::new(None));
            let _ = selections.finish().await;
        }));
        // One concurrent grace per phase, not a separate serial deadline for
        // each of the sixteen roots. run() also enforces the total deadline.
        tokio::join!(
            construction,
            switch_close,
            saves,
            futures_util::future::join_all(runners.into_iter().map(Runner::shutdown)),
        );
    }

    pub(super) async fn pick_live(
        &mut self,
        screen: &mut dyn Screen,
        keys: &mut Keys,
    ) -> Result<()> {
        let selected = {
            let width = screen.width().max(1);
            let _alt = AltScreen::enter(screen)?;
            let mut term = Terminal::with_options(
                CrosstermBackend::new(std::io::stdout()),
                TerminalOptions {
                    viewport: Viewport::Fullscreen,
                },
            )?;
            let mut cursor = 0usize;
            loop {
                let mut entries =
                    vec![(self.live_id, self.live_label(), self.running_turn.is_some())];
                if let Some(host) = &self.live {
                    entries.extend(
                        host.views
                            .iter()
                            .map(|ui| (ui.live_id, ui.live_label(), ui.running_turn.is_some())),
                    );
                }
                paint_panel(&mut term, |frame| {
                    let area = panel::shell(
                        frame,
                        "Live sessions",
                        "Independent roots · ● selected · saved catalog: :sessions",
                        panel::hints(&[
                            ("↑↓/jk", "move"),
                            ("Enter", "view"),
                            ("Esc/q/Ctrl-G", "close"),
                        ]),
                    );
                    let rows = entries
                        .iter()
                        .map(|(id, label, running)| {
                            vec![
                                Line::raw(format!(
                                    "{} {label}",
                                    if *id == self.live_id { "●" } else { " " }
                                )),
                                Line::styled(
                                    if *running { "working" } else { "idle" },
                                    panel::muted(),
                                ),
                            ]
                        })
                        .collect();
                    panel::table(
                        frame,
                        area,
                        &[("SESSION", area.width.saturating_sub(12)), ("STATE", 10)],
                        rows,
                        cursor,
                    );
                })?;
                let key = match self.panel_wake(keys, width).await? {
                    PanelWake::Turn => continue,
                    PanelWake::Terminal(Some(Ok(TermEvent::Key(key))))
                        if key.kind == KeyEventKind::Press =>
                    {
                        key
                    }
                    PanelWake::Terminal(Some(Ok(_))) => continue,
                    _ => break None,
                };
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => break None,
                    KeyCode::Char('c' | 'g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        break None;
                    }
                    KeyCode::Up | KeyCode::Char('k') => cursor = cursor.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        cursor = (cursor + 1).min(entries.len().saturating_sub(1))
                    }
                    KeyCode::Enter => break entries.get(cursor).map(|entry| entry.0),
                    _ => {}
                }
            }
        };
        if let Some(id) = selected
            && let Some(index) = self
                .live
                .as_ref()
                .and_then(|host| host.views.iter().position(|ui| ui.live_id == id))
        {
            self.select_live(index);
        }
        self.refit_with_keys(screen, keys).await
    }

    fn live_label(&self) -> String {
        self.session_name.clone().unwrap_or_else(|| {
            self.inbox.snapshot().session_path.map_or_else(
                || format!("Unsaved session {}", self.live_id + 1),
                |path| display_path(&path),
            )
        })
    }
}

pub(super) enum News {
    Background(Result<()>),
    BackgroundSwitch {
        live_id: u64,
        req: Box<bruh_core::switching::SwitchRequest>,
    },
    Fork(Box<Result<HostedSession>>),
    SwitchPrepared(Box<Result<HostedSession>>),
    SwitchProgress {
        source_live_id: u64,
        progress: bruh_core::switching::SwitchProgress,
    },
    SwitchClosed,
}

impl Ui {
    fn view_by_id_mut(&mut self, live_id: u64) -> Option<&mut Ui> {
        if self.live_id == live_id {
            Some(self)
        } else {
            self.live
                .as_mut()
                .and_then(|host| host.views.iter_mut().find(|ui| ui.live_id == live_id))
        }
    }

    /// Start Phase 1 of an in-process session switch (or Phase 2 immediately if
    /// the target journal is already hosted in another live view).
    pub(super) fn begin_switch(
        &mut self,
        source_live_id: u64,
        req: bruh_core::switching::SwitchRequest,
    ) {
        let Some((source_label, source_id, factory, existing_target)) = (|| {
            let host = self.live.as_ref()?;
            if host.switching.is_some() {
                return None;
            }
            let existing = if self.live_id != source_live_id
                && self
                    .inbox
                    .snapshot()
                    .session_path
                    .as_deref()
                    .is_some_and(|p| bruh_core::switching::same_file(p, &req.target.path))
            {
                Some(self.live_id)
            } else {
                host.views.iter().find_map(|ui| {
                    (ui.live_id != source_live_id
                        && ui
                            .inbox
                            .snapshot()
                            .session_path
                            .as_deref()
                            .is_some_and(|p| bruh_core::switching::same_file(p, &req.target.path)))
                    .then_some(ui.live_id)
                })
            };
            let source = if self.live_id == source_live_id {
                self as &Ui
            } else {
                host.views.iter().find(|ui| ui.live_id == source_live_id)?
            };
            let source_label = source.live_label();
            let source_id = source
                .inbox
                .snapshot()
                .session_path
                .as_deref()
                .map(bruh_core::switching::session_handle);
            let factory = source.opts.forks.clone();
            Some((source_label, source_id, factory, existing))
        })() else {
            if let Some(source) = self.view_by_id_mut(source_live_id) {
                if let Some(inbox) = source.inbox.local() {
                    inbox.unseal_switch();
                }
                source.message = Some("a session switch is already in progress".into());
            }
            return;
        };
        if let Some(target_live_id) = existing_target {
            self.start_switch_closing(
                source_live_id,
                req,
                source_label,
                source_id,
                PreparedTarget::ExistingLive(target_live_id),
            );
            return;
        }
        let Some(factory) = factory else {
            if let Some(source) = self.view_by_id_mut(source_live_id) {
                if let Some(inbox) = source.inbox.local() {
                    inbox.unseal_switch();
                }
                source.message = Some("session switching is unavailable in this frontend".into());
            }
            return;
        };
        let target_id = req.target.id.clone();
        let target_label = req.target.label();
        if let Some(source) = self.view_by_id_mut(source_live_id) {
            source.apply_switch_progress(Some(bruh_core::switching::SwitchProgress {
                phase: bruh_core::switching::SwitchPhase::Preparing,
                target_id,
                target_label,
                remaining_ms: u64::try_from(bruh_core::switching::TEARDOWN_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
                total_ms: u64::try_from(bruh_core::switching::TEARDOWN_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
                processes: req.stops.processes,
                active_agents: req.stops.active_agents,
                error: None,
            }));
        }
        let path = req.target.path.clone();
        let task = tokio::spawn(factory.open_saved(path));
        if let Some(host) = &mut self.live {
            host.switching = Some(SwitchJob::Preparing {
                source_live_id,
                req,
                source_label,
                source_id,
                task,
            });
        }
    }

    pub(super) fn switch_prepared(&mut self, result: Result<HostedSession>) {
        let Some(mut host) = self.live.take() else {
            return;
        };
        let Some(SwitchJob::Preparing {
            source_live_id,
            req,
            source_label,
            source_id,
            ..
        }) = host.switching.take()
        else {
            self.live = Some(host);
            return;
        };
        self.live = Some(host);
        match result {
            Ok(session) => {
                self.start_switch_closing(
                    source_live_id,
                    req,
                    source_label,
                    source_id,
                    PreparedTarget::Fresh(Box::new(session)),
                );
            }
            Err(error) => {
                let message = format!("switch to {} failed: {error:#}", req.target.label());
                if let Some(source) = self.view_by_id_mut(source_live_id) {
                    source.apply_switch_progress(None);
                    source.message = Some(message.clone());
                    source.diagnostic(Severity::Error, "switch", message.clone());
                    if let Some(inbox) = source.inbox.local() {
                        inbox.unseal_switch();
                    }
                }
            }
        }
    }

    fn start_switch_closing(
        &mut self,
        source_live_id: u64,
        req: bruh_core::switching::SwitchRequest,
        source_label: String,
        source_id: Option<String>,
        prepared: PreparedTarget,
    ) {
        if let Some(source) = self.view_by_id_mut(source_live_id) {
            // Stop the outgoing driver loop before tearing down its Runner.
            source.root.take();
            source.metadata.cancel();
            source.apply_switch_progress(Some(bruh_core::switching::SwitchProgress {
                phase: bruh_core::switching::SwitchPhase::Closing,
                target_id: req.target.id.clone(),
                target_label: req.target.label(),
                remaining_ms: u64::try_from(bruh_core::switching::TEARDOWN_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
                total_ms: u64::try_from(bruh_core::switching::TEARDOWN_TIMEOUT.as_millis())
                    .unwrap_or(u64::MAX),
                processes: req.stops.processes,
                active_agents: req.stops.active_agents,
                error: None,
            }));
        }
        let runner = self
            .live
            .as_mut()
            .and_then(|host| host.runners.remove(&source_live_id));
        let (kill_now, kill_rx) = tokio::sync::watch::channel(false);
        let (progress_tx, progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let target_id = req.target.id.clone();
        let target_label = req.target.label();
        let teardown = tokio::spawn(async move {
            if let Some(runner) = runner {
                runner
                    .shutdown_observed(
                        bruh_core::switching::TEARDOWN_TIMEOUT,
                        kill_rx,
                        progress_tx,
                        target_id,
                        target_label,
                    )
                    .await;
            }
        });
        if let Some(host) = &mut self.live {
            host.switching = Some(SwitchJob::Closing {
                source_live_id,
                req,
                source_label,
                source_id,
                prepared,
                kill_now,
                progress_rx,
                teardown,
            });
        }
    }

    pub(super) fn switch_progress(
        &mut self,
        source_live_id: u64,
        progress: bruh_core::switching::SwitchProgress,
    ) {
        if let Some(source) = self.view_by_id_mut(source_live_id) {
            source.apply_switch_progress(Some(progress));
        }
    }

    pub(super) async fn switch_closed(&mut self, width: usize) -> Result<()> {
        let Some(mut host) = self.live.take() else {
            return Ok(());
        };
        let Some(SwitchJob::Closing {
            source_live_id,
            req,
            source_label,
            source_id,
            prepared,
            ..
        }) = host.switching.take()
        else {
            self.live = Some(host);
            return Ok(());
        };
        let handoff_msg = req.handoff.as_deref().map(|text| {
            bruh_core::switching::format_handoff(&source_label, source_id.as_deref(), text)
        });
        let focused_was_source = self.live_id == source_live_id;
        match prepared {
            PreparedTarget::ExistingLive(target_live_id) => {
                if focused_was_source {
                    if let Some(idx) = host
                        .views
                        .iter()
                        .position(|ui| ui.live_id == target_live_id)
                    {
                        let mut target_ui = host.views.remove(idx);
                        if let Some(msg) = handoff_msg {
                            target_ui
                                .inbox
                                .push_plugin(bruh_core::plugin::PluginInput::handoff(msg));
                        }
                        target_ui.message = Some(format!("switched to {}", req.target.label()));
                        target_ui.rebuild_requested = true;
                        *self = target_ui;
                    }
                } else {
                    host.views.retain(|ui| ui.live_id != source_live_id);
                    if let Some(msg) = handoff_msg {
                        if self.live_id == target_live_id {
                            self.inbox
                                .push_plugin(bruh_core::plugin::PluginInput::handoff(msg));
                        } else if let Some(target_ui) =
                            host.views.iter().find(|ui| ui.live_id == target_live_id)
                        {
                            target_ui
                                .inbox
                                .push_plugin(bruh_core::plugin::PluginInput::handoff(msg));
                        }
                    }
                }
                self.live = Some(host);
                Ok(())
            }
            PreparedTarget::Fresh(mut session) => {
                let agents = session.options.agents.clone();
                let tasks = session.agent.tasks().clone();
                let start = link::Start::local(
                    &mut session.agent,
                    session.options.sessions.clone(),
                    session.options.providers.clone(),
                );
                let built = Self::new(start, session.options, width).await;
                let mut target_ui = match built {
                    Ok(ui) => ui,
                    Err(error) => {
                        let grace = bruh_core::process::GRACE;
                        tokio::join!(session.agent.tasks().shutdown(grace), async {
                            if let Some(agents) = agents {
                                agents.shutdown(grace).await;
                            }
                        });
                        close_resources(session.resources).await;
                        self.live = Some(host);
                        self.message = Some(format!("switch view failed: {error:#}"));
                        return Ok(());
                    }
                };
                let (root, driver) = bruh_core::driver::start_owned(session.agent);
                target_ui.root = Some(root);
                host.next_id += 1;
                target_ui.live_id = host.next_id;
                host.runners.insert(
                    target_ui.live_id,
                    Runner {
                        driver: Some(tokio::spawn(driver)),
                        resources: Some(session.resources),
                        tasks,
                        agents: target_ui.opts.agents.clone(),
                    },
                );
                if let Some(msg) = handoff_msg {
                    target_ui
                        .inbox
                        .push_plugin(bruh_core::plugin::PluginInput::handoff(msg));
                }
                target_ui.message = Some(format!("switched to {}", req.target.label()));
                if focused_was_source {
                    let carried_inputs = std::mem::take(&mut self.session_inputs);
                    let carried_draft = std::mem::take(&mut self.input);
                    target_ui.session_inputs = carried_inputs;
                    if !carried_draft.text().is_empty() {
                        target_ui.input = carried_draft;
                    }
                    target_ui.rebuild_requested = true;
                    *self = target_ui;
                } else if let Some(slot) = host
                    .views
                    .iter_mut()
                    .find(|ui| ui.live_id == source_live_id)
                {
                    *slot = target_ui;
                } else {
                    host.views.push(target_ui);
                }
                self.live = Some(host);
                Ok(())
            }
        }
    }
}

pub(super) async fn next(host: &mut Option<Box<Host>>, width: usize) -> News {
    let Some(host) = host else {
        return std::future::pending().await;
    };
    tokio::select! {
        bg = background_views(&mut host.views, &mut host.next_view, width) => match bg {
            BackgroundEvent::Done(result) => News::Background(result),
            BackgroundEvent::Switch { live_id, req } => News::BackgroundSwitch { live_id, req },
        },
        result = async {
            match &mut host.pending {
                Some(pending) => pending.await.map_err(anyhow::Error::from).and_then(|result| result),
                None => std::future::pending().await,
            }
        } => {
            host.pending.take();
            News::Fork(Box::new(result))
        }
        event = poll_switch(&mut host.switching) => event,
    }
}

async fn poll_switch(switching: &mut Option<SwitchJob>) -> News {
    match switching {
        Some(SwitchJob::Preparing { task, .. }) => {
            let result = task.await.map_err(anyhow::Error::from).and_then(|r| r);
            News::SwitchPrepared(Box::new(result))
        }
        Some(SwitchJob::Closing {
            source_live_id,
            progress_rx,
            teardown,
            ..
        }) => {
            let id = *source_live_id;
            tokio::select! {
                Some(progress) = progress_rx.recv() => News::SwitchProgress {
                    source_live_id: id,
                    progress,
                },
                _ = teardown => News::SwitchClosed,
            }
        }
        None => std::future::pending().await,
    }
}

enum BackgroundEvent {
    Done(Result<()>),
    Switch {
        live_id: u64,
        req: Box<bruh_core::switching::SwitchRequest>,
    },
}

/// Drain every nonselected projection without touching the terminal or selected
/// inbox. Round robin prevents a hot streamed root starving another view.
pub(super) async fn background(host: &mut Option<Box<Host>>, width: usize) -> Result<()> {
    let Some(host) = host else {
        return std::future::pending().await;
    };
    match background_views(&mut host.views, &mut host.next_view, width).await {
        BackgroundEvent::Done(result) => result,
        BackgroundEvent::Switch { .. } => Ok(()),
    }
}

async fn background_views(
    views: &mut [Ui],
    next_view: &mut usize,
    width: usize,
) -> BackgroundEvent {
    if views.is_empty() {
        return std::future::pending().await;
    }
    let count = views.len();
    let mut waits: Vec<Pin<Box<dyn Future<Output = BackgroundEvent> + '_>>> = views
        .iter_mut()
        .map(|ui| Box::pin(background_view(ui, width)) as _)
        .collect();
    waits.rotate_left(*next_view % count);
    let (result, _, _) = select_all(waits).await;
    *next_view = (*next_view + 1) % count;
    result
}

async fn background_view(ui: &mut Ui, width: usize) -> BackgroundEvent {
    let res = tokio::select! {
        Some(news) = next_news(&mut ui.root) => {
            if let bruh_core::driver::News::Switch(req) = news {
                return BackgroundEvent::Switch {
                    live_id: ui.live_id,
                    req: Box::new(req),
                };
            }
            ui.root_news(news, width)
        }
        Some(ev) = ui.task_rx.recv(), if ui.task_news_ready() => ui.fold_task_news(ev, width),
        Some(loaded) = ui.metadata.rx.recv() => { ui.fold_metadata(loaded); Ok(()) }
        Some(saved) = ui.name_saves.rx.recv() => { ui.fold_name_saved(saved); Ok(()) }
        Some(result) = ui.selection_saves.rx.recv() => { ui.fold_selection_saved(result); Ok(()) }
        Some(message) = ui.opts.next_notice() => { ui.diagnostic(Severity::Warning, "runtime", message); Ok(()) }
        else => {
            std::future::pending::<()>().await;
            Ok(())
        }
    };
    BackgroundEvent::Done(res)
}
