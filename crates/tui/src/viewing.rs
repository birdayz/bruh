//! Another agent's conversation in the main view, chosen with Enter in the
//! agents panel and left with Esc or `:root`. What is typed there goes to
//! that agent's queue, as the prompt's input goes to the root's.
//!
//! Entirely the frontend's business. The agent runs as it would anyway; its
//! journal or cached remote transcript is read as it grows and drawn through
//! the same item renderers as the root's. The root keeps running too: its
//! output still lands in its own ledger, only not on screen, and returning
//! rebuilds scrollback from that ledger, as a resize does.

use std::path::PathBuf;
use std::sync::Arc;

use ratatui::text::{Line, Span};

use crate::{Ui, frame, transcript, view};

pub(crate) struct Viewing {
    pub name: String,
    generation: u64,
    source: Source,
    /// Items already drawn, retained to detect replaced history prefixes.
    items: Arc<Vec<bruh_core::Item>>,
    pub transcript: transcript::Transcript,
    conversation: view::Conversation,
    pub tools: view::ToolTranscript,
    pub pending: frame::Pending,
}

enum Source {
    Journal { path: PathBuf, size: u64 },
    Remote { revision: Option<u64> },
}

pub(crate) enum JournalEvent {
    Loaded {
        generation: u64,
        size: u64,
        items: Arc<Vec<bruh_core::Item>>,
        reset: bool,
        start: usize,
    },
    Unchanged {
        generation: u64,
    },
}

pub(crate) struct JournalLoader {
    pub rx: tokio::sync::mpsc::UnboundedReceiver<JournalEvent>,
    tx: tokio::sync::mpsc::UnboundedSender<JournalEvent>,
    next_generation: u64,
    in_flight: bool,
    rescan: bool,
}

impl Default for JournalLoader {
    fn default() -> Self {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            rx,
            tx,
            next_generation: 1,
            in_flight: false,
            rescan: false,
        }
    }
}

impl Ui {
    /// Show `name`'s conversation instead of the root's.
    pub(crate) fn view_agent(&mut self, name: &str) {
        if name == bruh_agents::ROOT {
            self.view_root();
            return;
        }
        let Some(agents) = &self.opts.agents else {
            self.message = Some("agents are unavailable in this session".into());
            return;
        };
        let Some(entry) = agents.entry(name) else {
            self.message = Some(format!("no agent called `{name}`"));
            return;
        };
        let is_journal;
        let source = if agents.transcript(name).is_some() {
            is_journal = false;
            Source::Remote { revision: None }
        } else {
            let Some(path) = entry.journal.clone() else {
                self.message = Some(format!("{name} keeps no journal to show"));
                return;
            };
            if self.opts.sessions.is_none() {
                self.message = Some("session storage is disabled".into());
                return;
            }
            is_journal = true;
            Source::Journal { path, size: 0 }
        };
        let generation = self.journal_loads.next_generation;
        self.journal_loads.next_generation = generation.wrapping_add(1).max(1);
        self.journal_loads.rescan = false;
        self.viewing = Some(Viewing {
            name: name.to_string(),
            generation,
            source,
            items: Arc::new(Vec::new()),
            transcript: transcript::Transcript::default(),
            conversation: view::Conversation::of(name),
            tools: view::ToolTranscript::new(self.places.clone()),
            pending: frame::Pending::default(),
        });
        self.view_heading(&entry);
        if is_journal {
            self.schedule_journal_load();
        } else {
            // The width only lays out rows the rebuild below discards; the ledger
            // it replays is laid out again at the terminal's.
            self.refresh_view(80);
        }
        self.rebuild_requested = true;
    }

    /// Back to the root's conversation, as it stands now.
    pub(crate) fn view_root(&mut self) {
        if self.viewing.take().is_some() {
            self.journal_loads.rescan = false;
            self.rebuild_requested = true;
        }
    }

    /// Schedule a non-blocking background journal check/load if viewing a local
    /// journal-backed agent. At most one load runs at a time; concurrent
    /// notifications coalesce into a single rescan when it finishes.
    pub(crate) fn schedule_journal_load(&mut self) {
        let Some(viewing) = &self.viewing else {
            return;
        };
        let Source::Journal { path, size } = &viewing.source else {
            return;
        };
        let Some(store) = self.opts.sessions.clone() else {
            return;
        };
        if self.journal_loads.in_flight {
            self.journal_loads.rescan = true;
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        self.journal_loads.in_flight = true;
        let generation = viewing.generation;
        let path = path.clone();
        let prev_size = *size;
        let prev_items = viewing.items.clone();
        let tx = self.journal_loads.tx.clone();
        handle.spawn_blocking(move || {
            let next_size = std::fs::metadata(&path).map_or(0, |m| m.len());
            if next_size == prev_size {
                let _ = tx.send(JournalEvent::Unchanged { generation });
                return;
            }
            let Ok(loaded) = store.load(&path) else {
                // Mid-write, perhaps; the next change reads it again.
                let _ = tx.send(JournalEvent::Unchanged { generation });
                return;
            };
            let reset = !loaded.items.starts_with(&prev_items);
            let start = if reset { 0 } else { prev_items.len() };
            let _ = tx.send(JournalEvent::Loaded {
                generation,
                size: next_size,
                items: Arc::new(loaded.items),
                reset,
                start,
            });
        });
    }

    /// Apply a completed background journal load, returning whether the viewed
    /// transcript changed.
    pub(crate) fn fold_journal_load(&mut self, event: JournalEvent, width: usize) -> bool {
        self.journal_loads.in_flight = false;
        let rescan = std::mem::take(&mut self.journal_loads.rescan);
        let event_gen = match &event {
            JournalEvent::Loaded { generation, .. } | JournalEvent::Unchanged { generation } => {
                *generation
            }
        };
        let Some(viewing) = &self.viewing else {
            return false;
        };
        if event_gen != viewing.generation {
            if rescan {
                self.schedule_journal_load();
            }
            return false;
        }
        let changed = match event {
            JournalEvent::Unchanged { .. } => false,
            JournalEvent::Loaded {
                size,
                items,
                reset,
                start,
                ..
            } => {
                let name = viewing.name.clone();
                let Some(entry) = self.opts.agents.as_ref().and_then(|a| a.entry(&name)) else {
                    self.view_root();
                    self.message = Some(format!("{name} is gone; back to root"));
                    return true;
                };
                let path = match &self.viewing.as_ref().expect("checked above").source {
                    Source::Journal { path, .. } => path.clone(),
                    Source::Remote { .. } => return false,
                };
                let viewing = self.viewing.as_mut().expect("checked above");
                viewing.source = Source::Journal { path, size };
                self.apply_view_items(width, &entry, items, reset, start);
                true
            }
        };
        if rescan {
            self.schedule_journal_load();
        }
        changed
    }

    /// Apply any new remote transcript snapshot when viewing a remote agent
    /// (called on view open, agent-table notifications, and recovery — off the
    /// draw path). Journal-backed views are loaded off the draw path via
    /// `schedule_journal_load` and `fold_journal_load`.
    pub(crate) fn refresh_view(&mut self, width: usize) {
        let Some(viewing) = &self.viewing else {
            return;
        };
        let name = viewing.name.clone();
        let Some(entry) = self.opts.agents.as_ref().and_then(|a| a.entry(&name)) else {
            self.view_root();
            self.message = Some(format!("{name} is gone; back to root"));
            return;
        };
        let (items, revision) = match &viewing.source {
            Source::Remote { revision } => {
                let Some(cached) = self.opts.agents.as_ref().and_then(|a| a.transcript(&name))
                else {
                    return;
                };
                if *revision == Some(cached.revision) {
                    return;
                }
                (cached.items, cached.revision)
            }
            Source::Journal { .. } => return,
        };
        let reset = !items.starts_with(&viewing.items);
        let start = if reset { 0 } else { viewing.items.len() };
        let viewing = self.viewing.as_mut().expect("checked above");
        viewing.source = Source::Remote {
            revision: Some(revision),
        };
        self.apply_view_items(width, &entry, Arc::new(items), reset, start);
    }

    fn apply_view_items(
        &mut self,
        width: usize,
        entry: &bruh_agents::Entry,
        items: Arc<Vec<bruh_core::Item>>,
        reset: bool,
        start: usize,
    ) {
        let viewing = self.viewing.as_mut().expect("caller checks viewing");
        let name = viewing.name.clone();
        if reset {
            // Compacted or replaced: even an equal-length prefix can change.
            viewing.items = Arc::new(Vec::new());
            viewing.transcript = transcript::Transcript::default();
            viewing.conversation = view::Conversation::of(&name);
            viewing.tools = view::ToolTranscript::new(self.places.clone());
            viewing.pending = frame::Pending::default();
            self.rebuild_requested = true;
            self.view_heading(entry);
        }
        let viewing = self.viewing.as_mut().expect("caller checks viewing");
        viewing.items = Arc::clone(&items);
        self.with_view(|ui| {
            for item in &items[start..] {
                if matches!(
                    item,
                    bruh_core::Item::ToolCall { .. } | bruh_core::Item::ToolResult { .. }
                ) {
                    ui.conversation.break_section();
                    let lines = ui
                        .tool_transcript
                        .push(item, &ui.palette.borrow().markdown.syntax);
                    ui.emit_bruh(lines);
                } else {
                    ui.emit_item(width, item);
                }
            }
        });
    }

    /// The line a viewed conversation opens with: who, on what, where.
    fn view_heading(&mut self, entry: &bruh_agents::Entry) {
        let palette = self.palette.borrow().agents.clone();
        let line = Line::from(vec![
            Span::styled("agent    ", view::dim()),
            Span::styled(entry.name.clone(), palette.style(&entry.name)),
            Span::styled(
                format!(
                    " · {}/{} · {} · created by {}",
                    entry.provider,
                    entry.model,
                    view::pwd(&entry.cwd, self.places.home.as_deref()),
                    entry.parent
                ),
                view::dim(),
            ),
        ]);
        self.with_view(|ui| ui.emit(vec![line]));
    }

    /// Run `f` with the viewed agent's ledger, conversation, tools and pending
    /// rows in place of the root's, so the ordinary emit path draws into them.
    /// Synchronous, so no root event can land in between.
    fn with_view(&mut self, f: impl FnOnce(&mut Ui)) {
        let Some(mut viewing) = self.viewing.take() else {
            return;
        };
        self.swap_view(&mut viewing);
        f(self);
        self.swap_view(&mut viewing);
        self.viewing = Some(viewing);
    }

    fn swap_view(&mut self, viewing: &mut Viewing) {
        std::mem::swap(&mut self.transcript, &mut viewing.transcript);
        std::mem::swap(&mut self.conversation, &mut viewing.conversation);
        std::mem::swap(&mut self.tool_transcript, &mut viewing.tools);
        std::mem::swap(&mut self.pending, &mut viewing.pending);
    }

    /// What the human typed in the view, to the viewed agent's queue. It
    /// shows in the view once the agent's turn takes it.
    /// `block` is what the human did in that agent's browser. Whether the
    /// message was sent.
    pub(crate) fn tell_viewed(&mut self, line: &str, block: &str) -> bool {
        let Some(name) = self.viewing.as_ref().map(|v| v.name.clone()) else {
            return false;
        };
        let Some(agents) = &self.opts.agents else {
            return false;
        };
        let (message, sent) = match agents.tell(&name, &format!("{line}{block}")) {
            Ok(()) => (format!("sent to {name}"), true),
            Err(error) => {
                self.keep_draft(line);
                (format!("not sent, kept here: {error:#}"), false)
            }
        };
        self.message = Some(message);
        sent
    }

    /// The row above the prompt while another agent is shown.
    pub(crate) fn view_banner(&self, width: usize) -> Option<Line<'static>> {
        let viewing = self.viewing.as_ref()?;
        let palette = self.palette.borrow().agents.clone();
        let entry = self
            .opts
            .agents
            .as_ref()
            .and_then(|agents| agents.entry(&viewing.name));
        let root = match self.status.phase {
            bruh_core::state::Phase::Idle => "idle",
            _ => "working",
        };
        let mut spans = vec![
            Span::styled("⇄ viewing ", view::dim()),
            Span::styled(viewing.name.clone(), palette.style(&viewing.name)),
        ];
        if let Some(computer) = self.attached_computer(&viewing.name) {
            spans.push(Span::styled(
                format!(" {}", computer.badge()),
                computer.style(),
            ));
        }
        if let Some(entry) = entry {
            spans.push(Span::styled(" (", view::dim()));
            match &entry.state {
                bruh_agents::State::Running => {
                    spans.extend(crate::agents::live_step_spans(&entry, &self.places));
                    if let Some((_, since)) = &entry.step {
                        spans.push(Span::styled(
                            format!(" · {}", bruh_core::fmt::tool_duration(since.elapsed())),
                            view::dim(),
                        ));
                    }
                }
                bruh_agents::State::Paused(why) => {
                    spans.push(Span::styled(
                        format!("paused: {}", view::clip(why.trim(), 40)),
                        ratatui::style::Style::default().fg(ratatui::style::Color::Red),
                    ));
                }
                bruh_agents::State::Idle => {
                    if let Some(err) = &entry.last_error {
                        spans.push(Span::styled(
                            format!(
                                "failed: {}",
                                view::clip(err.lines().next().unwrap_or_default().trim(), 40)
                            ),
                            ratatui::style::Style::default().fg(ratatui::style::Color::Red),
                        ));
                    } else if entry.cost.context > 0 {
                        spans.push(Span::styled(
                            format!("idle · {} ctx", bruh_core::fmt::abbrev(entry.cost.context)),
                            view::dim(),
                        ));
                    } else {
                        spans.push(Span::styled("idle", view::dim()));
                    }
                }
            }
            spans.push(Span::styled(")", view::dim()));
        }
        spans.extend([
            Span::styled(" · you are typing to it · ", view::dim()),
            Span::styled(bruh_agents::ROOT, palette.style(bruh_agents::ROOT)),
            Span::styled(format!(" {root} · Esc returns"), view::dim()),
        ]);
        Some(view::clip_line(Line::from(spans), width))
    }

    /// The rows not yet in scrollback for whatever is on screen.
    pub(crate) fn shown_pending(&mut self) -> &mut frame::Pending {
        match &mut self.viewing {
            Some(viewing) => &mut viewing.pending,
            None => &mut self.pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use bruh_core::Item;
    use futures_util::future::BoxFuture;
    use tokio::sync::watch;

    use crate::link::{AgentTable, AgentTranscript};

    struct Table {
        entry: bruh_agents::Entry,
        cached: Mutex<Option<AgentTranscript>>,
        transcript_calls: std::sync::atomic::AtomicUsize,
        told: Mutex<Vec<(String, String)>>,
        changed: watch::Sender<u64>,
        computers: Mutex<Vec<(String, crate::computers::Attached)>>,
    }

    impl Table {
        fn new(ui: &Ui, journal: Option<PathBuf>, items: Option<Vec<Item>>) -> Self {
            let mut entry = ui.root_entry();
            entry.name = "worker".into();
            entry.parent = bruh_agents::ROOT.into();
            entry.journal = journal;
            Self {
                entry,
                cached: Mutex::new(items.map(|items| AgentTranscript { revision: 0, items })),
                transcript_calls: std::sync::atomic::AtomicUsize::new(0),
                told: Mutex::new(Vec::new()),
                changed: watch::channel(0).0,
                computers: Mutex::new(Vec::new()),
            }
        }

        fn replace(&self, items: Vec<Item>) {
            let mut cached = self.cached.lock().unwrap();
            let snapshot = cached.as_mut().unwrap();
            snapshot.revision += 1;
            snapshot.items = items;
            self.changed.send_modify(|revision| *revision += 1);
        }
    }

    impl AgentTable for Table {
        fn entries(&self) -> Vec<bruh_agents::Entry> {
            vec![self.entry.clone()]
        }
        fn transcript(&self, name: &str) -> Option<AgentTranscript> {
            self.transcript_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (name == self.entry.name)
                .then(|| self.cached.lock().unwrap().clone())
                .flatten()
        }
        fn deleted(&self) -> Vec<bruh_agents::Spec> {
            Vec::new()
        }
        fn computer(&self, name: &str) -> Option<crate::computers::Attached> {
            let computers = self.computers.lock().unwrap();
            computers
                .iter()
                .find(|(agent, _)| agent == name)
                .map(|(_, computer)| computer.clone())
        }
        fn delivery(&self, _name: &str) -> Option<bruh_core::delivery::Snapshot> {
            None
        }
        fn subscribe(&self) -> watch::Receiver<u64> {
            self.changed.subscribe()
        }
        fn stop(&self, _name: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn delete(&self, _name: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn tell(&self, name: &str, text: &str) -> anyhow::Result<()> {
            self.told.lock().unwrap().push((name.into(), text.into()));
            Ok(())
        }
        fn human_input(&self) {}
        fn shutdown(&self, _grace: Duration) -> BoxFuture<'static, ()> {
            Box::pin(async {})
        }
    }

    fn shown(ui: &mut Ui) -> String {
        ui.viewing
            .as_mut()
            .unwrap()
            .transcript
            .render(100)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn cached_child_views_need_neither_local_journals_nor_session_storage() {
        for journal in [
            None,
            Some(PathBuf::from("/nonexistent/remote/worker.jsonl")),
        ] {
            let mut ui = crate::tests::ui(false);
            ui.opts.agents = Some(Arc::new(Table::new(
                &ui,
                journal,
                Some(vec![
                    Item::user("child question"),
                    Item::assistant("child reply"),
                ]),
            )));
            assert!(ui.opts.sessions.is_none());
            ui.view_agent("worker");
            let text = shown(&mut ui);
            assert!(text.contains("agent    worker"), "{text}");
            assert!(text.contains("child question"), "{text}");
            assert!(text.contains("child reply"), "{text}");
            let entries = ui.viewing.as_ref().unwrap().transcript.len();
            ui.refresh_view(100);
            assert_eq!(ui.viewing.as_ref().unwrap().transcript.len(), entries);
        }
    }

    #[test]
    fn cached_child_views_append_but_rebuild_when_an_existing_item_changes() {
        let mut ui = crate::tests::ui(false);
        let first = Item::user("first question");
        let old = Item::assistant("superseded child reply");
        let table = Arc::new(Table::new(
            &ui,
            None,
            Some(vec![first.clone(), old.clone()]),
        ));
        ui.opts.agents = Some(table.clone());
        ui.view_agent("worker");
        ui.rebuild_requested = false;
        let appended = Item::user("second question");
        table.replace(vec![first.clone(), old, appended.clone()]);
        ui.refresh_view(100);
        assert!(
            !ui.rebuild_requested,
            "an append needs no native-history reset"
        );
        let text = shown(&mut ui);
        assert_eq!(text.matches("first question").count(), 1, "{text}");
        assert_eq!(text.matches("second question").count(), 1, "{text}");

        table.replace(vec![
            first.clone(),
            Item::assistant("revised child reply"),
            appended,
        ]);
        ui.refresh_view(100);
        assert!(
            ui.rebuild_requested,
            "equal-length replacement is not an append"
        );
        let text = shown(&mut ui);
        assert!(!text.contains("superseded"), "{text}");
        assert!(text.contains("revised child reply"), "{text}");
        assert_eq!(text.matches("agent    worker").count(), 1, "{text}");

        table.replace(vec![first]);
        ui.refresh_view(100);
        let text = shown(&mut ui);
        assert!(!text.contains("revised"), "{text}");
        assert!(!text.contains("second question"), "{text}");
    }

    #[test]
    fn full_tool_outputs_follow_the_viewed_child_and_replaced_history() {
        let result = |text: &str| Item::ToolResult {
            id: "call".into(),
            output: text.into(),
            is_error: false,
            presentation: None,
            output_kind: Default::default(),
            metadata: Default::default(),
            synthetic: None,
            elapsed: None,
            images: Vec::new(),
        };
        let mut ui = crate::tests::ui(false);
        ui.emit_history(80, &[result("root output")], 1, None);
        let table = Arc::new(Table::new(&ui, None, Some(vec![result("child output")])));
        ui.opts.agents = Some(table.clone());
        ui.view_agent("worker");
        assert_eq!(ui.viewed_outputs().len(), 1);
        assert_eq!(ui.viewed_outputs()[0].text, "child output");
        table.replace(vec![result("replacement child output")]);
        ui.refresh_view(80);
        assert_eq!(ui.viewed_outputs().len(), 1);
        assert_eq!(ui.viewed_outputs()[0].text, "replacement child output");
        ui.view_root();
        assert_eq!(ui.viewed_outputs().len(), 1);
        assert_eq!(ui.viewed_outputs()[0].text, "root output");
    }

    #[test]
    fn root_recovery_preserves_the_selected_child_and_human_draft() {
        let mut ui = crate::tests::ui(false);
        ui.emit_item(100, &Item::user("obsolete root question"));
        ui.opts.agents = Some(Arc::new(Table::new(
            &ui,
            None,
            Some(vec![Item::assistant("child reply")]),
        )));
        ui.view_agent("worker");
        let child = shown(&mut ui);
        ui.input.insert_str("draft to the child");
        ui.input.left();
        let cursor = ui.input.cursor();
        ui.recover(
            crate::tests::recovery(vec![Item::user("replacement root question")]),
            100,
        )
        .unwrap();
        assert_eq!(ui.viewing.as_ref().unwrap().name, "worker");
        assert_eq!(shown(&mut ui), child);
        assert_eq!(ui.input.text(), "draft to the child");
        assert_eq!(ui.input.cursor(), cursor);
        ui.view_root();
        let root = ui
            .transcript
            .render(100)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(root.contains("replacement root question"), "{root}");
        assert!(!root.contains("obsolete"), "{root}");
    }

    #[test]
    fn a_session_switch_returns_to_root_even_if_the_target_has_the_same_child_name() {
        let mut ui = crate::tests::ui(false);
        ui.opts.agents = Some(Arc::new(Table::new(
            &ui,
            None,
            Some(vec![Item::assistant("old sessions child reply")]),
        )));
        ui.view_agent("worker");
        assert!(ui.viewing.is_some());
        ui.input.insert_str("draft for the old session");
        let mut next = crate::tests::recovery(vec![Item::user("new root question")]);
        next.switch_from = Some("/remote/old.jsonl".into());
        ui.recover(next, 100).unwrap();
        assert!(ui.viewing.is_none());
        assert!(ui.input.is_empty());
        let root = ui
            .transcript
            .render(100)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(root.contains("new root question"), "{root}");
        assert!(!root.contains("old sessions child reply"), "{root}");
    }

    #[tokio::test]
    async fn session_switch_recovery_precedes_already_pending_enter_escape_and_quit() {
        use crate::{Input, KeyCode, KeyEvent, KeyModifiers, RootLocation, TermEvent};
        use bruh_core::session::Meta;
        use bruh_core::session_store::SessionStore;

        for key in [
            KeyEvent::from(KeyCode::Enter),
            KeyEvent::from(KeyCode::Esc),
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = bruh_session_store::LocalStore::new(dir.path()).unwrap();
            let old_path = dir.path().join("old.jsonl");
            let target_path = dir.path().join("target.jsonl");
            let provider =
                bruh_core::mock::Mock::new(serde_json::from_str(r#"{"steps":[]}"#).unwrap());
            let writer = store
                .create(
                    &target_path,
                    &Meta {
                        provider: bruh_core::provider::ProviderId::default_instance("mock"),
                        model: "mock-1".into(),
                        cwd: dir.path().display().to_string(),
                    },
                )
                .unwrap();
            let target = bruh_core::Agent::new(
                Arc::new(provider),
                bruh_core::Registry::new(),
                bruh_core::ToolCtx {
                    cwd: dir.path().to_path_buf(),
                },
            )
            .with_session(writer);
            let target_inbox = target.inbox();
            let mut ui = crate::tests::ui(false);
            let table = Arc::new(Table::new(&ui, None, Some(Vec::new())));
            ui.opts.agents = Some(table.clone());
            ui.view_agent("worker");
            ui.input.insert_str("old child draft");
            ui.running_turn = Some(91);
            let mut target_input = Input::new();
            if key.code != KeyCode::Char('d') {
                target_input.insert_str("target root draft");
            }
            ui.session_inputs.insert(target_path, target_input);
            // The adapter has already committed the target route, but the
            // UI still shows the previous session until it applies recovery.
            ui.inbox = Arc::new(target_inbox.clone());
            let (root, remote) = bruh_core::driver::Root::elsewhere();
            ui.root = Some(root);
            let (recoveries, rx) = tokio::sync::mpsc::unbounded_channel();
            ui.recoveries = Some(rx);
            let (applied, acknowledged) = tokio::sync::oneshot::channel();
            let mut acknowledged = Some(acknowledged);
            let (mut keys, key_tx) = crate::Keys::scripted_checked(move || {
                if let Some(mut acknowledged) = acknowledged.take() {
                    assert_eq!(
                        acknowledged.try_recv(),
                        Ok(()),
                        "recovery must precede even constructing a competing key wait"
                    );
                }
            });
            let mut next = crate::tests::recovery(vec![Item::user("target question")]);
            next.switch_from = Some(old_path.clone());
            next.running_turn = Some(142);
            next.applied = Some(applied);
            // Both are ready before the real interaction loop is first polled.
            recoveries.send(next).unwrap();
            key_tx.send(Ok(TermEvent::Key(key))).unwrap();
            drop(key_tx);
            let mut screen = crate::tests::Recorder::new(100);
            tokio::time::timeout(
                Duration::from_secs(2),
                ui.interact(&mut screen, &mut keys, RootLocation::Attached),
            )
            .await
            .unwrap()
            .unwrap();

            assert!(ui.viewing.is_none(), "target must open at its root");
            assert!(
                table.told.lock().unwrap().is_empty(),
                "key reached the old child"
            );
            assert_eq!(ui.session_inputs[&old_path].text(), "old child draft");
            if key.code == KeyCode::Enter {
                assert!(matches!(target_inbox.pending().as_slice(),
                    [bruh_core::inbox::PendingInput::Message(text)] if text == "target root draft"));
                assert!(ui.input.is_empty());
                assert_eq!(*remote.stop.borrow(), 0);
            } else {
                assert!(target_inbox.is_empty());
                assert_eq!(*remote.stop.borrow(), 142, "stop must name the target turn");
                assert_eq!(
                    ui.input.text(),
                    if key.code == KeyCode::Esc {
                        "target root draft"
                    } else {
                        ""
                    }
                );
                assert!(ui.quit_requested);
            }
        }
    }

    #[tokio::test]
    async fn local_child_views_follow_the_journal_off_the_draw_path_without_blocking_draw() {
        use bruh_core::session::{Loaded, Meta};
        use bruh_core::session_store::{SessionInfo, SessionPage, SessionQuery, SessionStore};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct OffDrawStore {
            inner: bruh_session_store::LocalStore,
            fail_on_main_thread: AtomicBool,
            main_thread: std::thread::ThreadId,
        }

        impl SessionStore for OffDrawStore {
            fn create(
                &self,
                path: &std::path::Path,
                meta: &Meta,
            ) -> anyhow::Result<Box<dyn bruh_core::session::SessionWriter>> {
                self.inner.create(path, meta)
            }
            fn open(
                &self,
                path: &std::path::Path,
            ) -> anyhow::Result<Box<dyn bruh_core::session::SessionWriter>> {
                self.inner.open(path)
            }
            fn load(&self, path: &std::path::Path) -> anyhow::Result<Loaded> {
                if self.fail_on_main_thread.load(Ordering::SeqCst)
                    && std::thread::current().id() == self.main_thread
                {
                    panic!("SessionStore::load called synchronously on the UI thread");
                }
                self.inner.load(path)
            }
            fn list(&self, query: &SessionQuery) -> anyhow::Result<SessionPage> {
                self.inner.list(query)
            }
            fn metadata(&self, path: &std::path::Path) -> anyhow::Result<SessionInfo> {
                self.inner.metadata(path)
            }
            fn rename(
                &self,
                path: &std::path::Path,
                expected_revision: u64,
                name: Option<&str>,
            ) -> anyhow::Result<SessionInfo> {
                self.inner.rename(path, expected_revision, name)
            }
            fn reconcile(&self) -> anyhow::Result<Vec<String>> {
                self.inner.reconcile()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(OffDrawStore {
            inner: bruh_session_store::LocalStore::new(dir.path()).unwrap(),
            fail_on_main_thread: AtomicBool::new(true),
            main_thread: std::thread::current().id(),
        });
        let path = dir.path().join("worker.jsonl");
        let mut writer = store
            .create(
                &path,
                &Meta {
                    provider: bruh_core::provider::ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    cwd: dir.path().display().to_string(),
                },
            )
            .unwrap();
        writer.append(&Item::user("journal question")).unwrap();
        let mut ui = crate::tests::ui(false);
        ui.opts.agents = Some(Arc::new(Table::new(&ui, Some(path), None)));
        ui.opts.sessions = Some(store);

        // view_agent schedules background load on spawn_blocking, never loading on UI thread.
        ui.view_agent("worker");
        // Calling refresh_view / draw must not touch SessionStore::load synchronously.
        ui.refresh_view(100);
        let initial = ui.journal_loads.rx.recv().await.unwrap();
        assert!(ui.fold_journal_load(initial, 100));
        assert!(shown(&mut ui).contains("journal question"));

        writer.append(&Item::assistant("journal answer")).unwrap();
        // refresh_view alone does not parse on the draw path.
        ui.refresh_view(100);
        assert!(!shown(&mut ui).contains("journal answer"));

        ui.schedule_journal_load();
        let next = ui.journal_loads.rx.recv().await.unwrap();
        assert!(ui.fold_journal_load(next, 100));
        let text = shown(&mut ui);
        assert_eq!(text.matches("journal question").count(), 1, "{text}");
        assert!(text.contains("journal answer"), "{text}");
    }

    #[test]
    fn view_banner_surfaces_viewed_agents_live_step_pause_and_failure() {
        let mut ui = crate::tests::ui(false);
        let mut table = Table::new(&ui, None, Some(Vec::new()));
        table.entry.state = bruh_agents::State::Running;
        table.entry.step = Some((
            bruh_agents::LiveStep::Retry {
                attempt: 2,
                max_retries: 5,
                delay: Duration::from_secs(10),
                error: "503 upstream overloaded".into(),
            },
            std::time::Instant::now(),
        ));
        ui.opts.agents = Some(Arc::new(table));
        ui.view_agent("worker");
        let banner = ui.view_banner(200).unwrap().to_string();
        assert!(
            banner.contains("retry 2/5 in 10s · 503 upstream overloaded"),
            "{banner}"
        );
        assert!(banner.contains("root idle"), "{banner}");
    }

    /// The computer catalog, in process.
    struct Catalog(Vec<crate::computers::Entry>);
    impl crate::computers::Control for Catalog {
        fn entries(&self) -> Vec<crate::computers::Entry> {
            self.0.clone()
        }
        fn set_active(
            &self,
            _: String,
            _: bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
        {
            Box::pin(async { Ok(()) })
        }
    }

    fn computer(id: &str, agents: &[&str], active: bool) -> crate::computers::Entry {
        crate::computers::Entry {
            id: id.into(),
            endpoint: format!("sandbox_host {id}"),
            cwd: "/workspace".into(),
            active,
            connecting: false,
            capabilities: String::new(),
            agents: agents.iter().map(|agent| agent.to_string()).collect(),
            error: None,
        }
    }

    #[test]
    fn the_agent_on_screen_names_its_computer_in_process() {
        let mut ui = crate::tests::ui(false);
        ui.opts.agents = Some(Arc::new(Table::new(&ui, None, Some(Vec::new()))));
        ui.opts.computers = Some(Arc::new(Catalog(vec![
            computer("local", &["root"], true),
            computer("devbox", &["worker"], true),
        ])));
        // The root runs here: the session's directory, and no computer.
        let status = ui.status_line(160).to_string();
        assert!(
            status.contains(&ui.pwd) && !status.contains('⌁'),
            "{status}"
        );
        ui.view_agent("worker");
        let banner = ui.view_banner(200).unwrap().to_string();
        assert!(banner.starts_with("⇄ viewing worker ⌁devbox ("), "{banner}");

        ui.view_root();
        ui.opts.computers = Some(Arc::new(Catalog(vec![
            computer("local", &[], true),
            computer("devbox", &["root", "worker"], false),
        ])));
        let status = ui.status_line(160).to_string();
        assert!(status.contains("⌁devbox disconnected"), "{status}");
        assert!(!status.contains(&ui.pwd), "{status}");
    }

    #[test]
    fn an_attached_terminal_names_the_computer_its_connection_reports() {
        let mut ui = crate::tests::ui(false);
        let table = Table::new(&ui, None, Some(Vec::new()));
        table.computers.lock().unwrap().push((
            bruh_agents::ROOT.into(),
            crate::computers::Attached {
                id: "devbox".into(),
                endpoint: "sandbox_host devbox".into(),
                cwd: "/workspace".into(),
                connection: crate::computers::Connection::Connected,
            },
        ));
        ui.opts.agents = Some(Arc::new(table));
        ui.session_name = Some("sandbox work".into());
        let status = ui.status_line(160).to_string();
        assert!(
            status.contains("sandbox work · ⌁devbox:/workspace"),
            "{status}"
        );
        ui.view_agent("worker");
        let banner = ui.view_banner(200).unwrap().to_string();
        assert!(banner.starts_with("⇄ viewing worker ("), "{banner}");
    }

    #[test]
    fn remote_child_views_do_not_diff_or_read_transcript_on_the_draw_path() {
        use std::sync::atomic::Ordering;

        let mut ui = crate::tests::ui(false);
        let table = Arc::new(Table::new(
            &ui,
            None,
            Some(vec![Item::user("initial remote question")]),
        ));
        ui.opts.agents = Some(table.clone());
        ui.view_agent("worker");

        let mut rec = crate::tests::Recorder::new(100);
        ui.refit(&mut rec).unwrap();
        assert!(rec.text().contains("initial remote question"));

        // Reset call counter after initial view_agent load, then update the remote
        // cache without firing an agent_news / refresh_view step.
        table.transcript_calls.store(0, Ordering::SeqCst);
        table.replace(vec![
            Item::user("initial remote question"),
            Item::assistant("later remote reply"),
        ]);

        // Drawing must not query AgentTable::transcript or diff cached items.
        ui.draw_now(&mut rec).unwrap();
        assert_eq!(table.transcript_calls.load(Ordering::SeqCst), 0);
        assert!(!rec.text().contains("later remote reply"));

        // Off-draw refresh folds the new items so the next draw renders them.
        ui.refresh_view(100);
        assert_eq!(table.transcript_calls.load(Ordering::SeqCst), 1);
        ui.draw_now(&mut rec).unwrap();
        assert!(rec.text().contains("later remote reply"));
    }

    #[tokio::test]
    async fn remote_child_views_update_on_agent_news_off_the_draw_path() {
        use crate::{KeyCode, KeyEvent, KeyModifiers, RootLocation, TermEvent};

        let mut ui = crate::tests::ui(false);
        let table = Arc::new(Table::new(
            &ui,
            None,
            Some(vec![Item::user("remote question")]),
        ));
        ui.opts.agents = Some(table.clone());
        ui.view_agent("worker");

        let (mut keys, key_tx) = crate::Keys::scripted();
        let mut rec = crate::tests::Recorder::new(100);
        let driver = async move {
            tokio::task::yield_now().await;
            table.replace(vec![
                Item::user("remote question"),
                Item::assistant("agent news reply"),
            ]);
            tokio::time::sleep(Duration::from_millis(20)).await;
            key_tx
                .send(Ok(TermEvent::Key(KeyEvent::new(
                    KeyCode::Char('d'),
                    KeyModifiers::CONTROL,
                ))))
                .unwrap();
        };

        let (res, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                ui.interact(&mut rec, &mut keys, RootLocation::Attached),
                driver
            )
        })
        .await
        .unwrap();
        res.unwrap();
        assert!(rec.text().contains("agent news reply"), "{}", rec.text());
    }
}
