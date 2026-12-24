//! Live roots beside the one shown: forks the terminal made, each a
//! conversation of the host it is attached to, shown through its own
//! `Watch` (RFC 0037). Navigation never replaces an agent's session.

use super::*;
use futures_util::future::{BoxFuture, select_all};

#[cfg(test)]
mod tests;

/// A conversation opened for a live view: what the terminal needs to show it
/// and the root that drives it, its loop on the host.
pub struct Opened {
    pub start: link::Start,
    pub root: bruh_core::driver::Root,
    pub options: Options,
}

/// Forks the conversation a view shows. Each view's options carry the one
/// bound to its own conversation.
pub trait ForkFactory: Send + Sync {
    /// Fork the conversation now (its host captures the committed history
    /// at once, `ForkConversation`) and open the fork for a view of its own.
    fn fork(&self) -> BoxFuture<'static, Result<Opened>>;
}

#[derive(Default)]
pub(super) struct Host {
    views: Vec<Ui>,
    pending: Option<tokio::task::JoinHandle<Result<Opened>>>,
    next_id: u64,
    next_view: usize,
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
            // The host captures the cutoff when it is asked, before any
            // setup: pending input and live deltas never enter the fork.
            host.pending = Some(tokio::spawn(factory.fork()));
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
    pub(super) async fn fork_ready(&mut self, result: Result<Opened>, width: usize) -> Result<()> {
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                self.message = Some(format!("fork failed: {error:#}"));
                self.diagnostic(Severity::Error, "fork", format!("{error:#}"));
                return Ok(());
            }
        };
        self.adopt(opened, width).await
    }

    async fn adopt(&mut self, opened: Opened, width: usize) -> Result<()> {
        let Opened {
            start,
            root,
            options,
        } = opened;
        let mut ui = match Self::new(start, options, width).await {
            Ok(ui) => ui,
            Err(error) => {
                // Dropping the root lets go of the fork; its host keeps it.
                self.message = Some(format!("fork view failed: {error:#}"));
                return Ok(());
            }
        };
        ui.root = Some(root);
        ui.context_known = false;
        let mut host = self.live.take().expect("live host");
        host.next_id += 1;
        ui.live_id = host.next_id;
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

    /// The saved-session picker's choice. A journal another live view shows
    /// is focused; anything else is the connection's to open, switch to or
    /// reload ([`link::Queue::select_session`]).
    pub(super) fn select_saved_session(
        &mut self,
        generation: u64,
        selected: bruh_core::session_store::SessionInfo,
    ) {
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
        match self.inbox.select_session(generation, selected.path) {
            link::Selected::Changed => {
                self.message =
                    Some("session changed while the panel was open; reopen it to select".into());
            }
            link::Selected::Done => {}
            link::Selected::Said(message) => self.message = Some(message),
        }
        self.dirty = true;
    }

    /// Saved-session navigation must not open a journal another live view
    /// already shows; selecting that identity simply focuses its view.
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

    /// Let go of every live view: their conversations are the host's, which
    /// its owner closes (an embedded host) or keeps (a daemon).
    pub(super) async fn shutdown_live(&mut self) {
        self.root.take();
        let Some(mut host) = self.live.take() else {
            return;
        };
        if let Some(pending) = host.pending.take() {
            pending.abort();
            // Gone before the terminal is: its connection lets go of the fork.
            let _ = pending.await;
        }
        for ui in &mut host.views {
            ui.root.take();
            ui.metadata.cancel();
        }
        futures_util::future::join_all(host.views.iter_mut().map(|ui| async move {
            let names = std::mem::replace(&mut ui.name_saves, names::Saves::new(None));
            let _ = names.finish().await;
            let selections =
                std::mem::replace(&mut ui.selection_saves, selection::Saves::new(None));
            let _ = selections.finish().await;
        }))
        .await;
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
    Fork(Box<Result<Opened>>),
}

pub(super) async fn next(host: &mut Option<Box<Host>>, width: usize) -> News {
    let Some(host) = host else {
        return std::future::pending().await;
    };
    tokio::select! {
        result = background_views(&mut host.views, &mut host.next_view, width) => News::Background(result),
        result = async {
            match &mut host.pending {
                Some(pending) => pending.await.map_err(anyhow::Error::from).and_then(|result| result),
                None => std::future::pending().await,
            }
        } => {
            host.pending.take();
            News::Fork(Box::new(result))
        }
    }
}

/// Drain every nonselected projection without touching the terminal or selected
/// inbox. Round robin prevents a hot streamed root starving another view.
pub(super) async fn background(host: &mut Option<Box<Host>>, width: usize) -> Result<()> {
    let Some(host) = host else {
        return std::future::pending().await;
    };
    background_views(&mut host.views, &mut host.next_view, width).await
}

async fn background_views(views: &mut [Ui], next_view: &mut usize, width: usize) -> Result<()> {
    if views.is_empty() {
        return std::future::pending().await;
    }
    let count = views.len();
    let mut waits: Vec<Pin<Box<dyn Future<Output = Result<()>> + '_>>> = views
        .iter_mut()
        .map(|ui| Box::pin(background_view(ui, width)) as _)
        .collect();
    waits.rotate_left(*next_view % count);
    let (result, _, _) = select_all(waits).await;
    *next_view = (*next_view + 1) % count;
    result
}

async fn background_view(ui: &mut Ui, width: usize) -> Result<()> {
    tokio::select! {
        // Its connection waits for a replacement snapshot to be taken, behind
        // the selector too.
        Some(recovery) = next_recovery(&mut ui.recoveries) => ui.recover(recovery, width),
        Some(news) = next_news(&mut ui.root) => ui.root_news(news, width),
        Some(ev) = ui.task_rx.recv(), if ui.task_news_ready() => ui.fold_task_news(ev, width),
        Some(loaded) = ui.metadata.rx.recv() => { ui.fold_metadata(loaded); Ok(()) }
        Some(saved) = ui.name_saves.rx.recv() => { ui.fold_name_saved(saved); Ok(()) }
        Some(result) = ui.selection_saves.rx.recv() => { ui.fold_selection_saved(result); Ok(()) }
        Some(message) = ui.opts.next_notice() => { ui.diagnostic(Severity::Warning, "runtime", message); Ok(()) }
        else => {
            std::future::pending::<()>().await;
            Ok(())
        }
    }
}
