use super::*;
use crate::tests::{Script, fake, scripted};
use bruh_core::Item;
use bruh_core::provider::Provider;
use std::sync::atomic::Ordering;
use tokio::sync::{Semaphore, mpsc};

type Mock = bruh_core::mock::Mock;

fn mock() -> Arc<Mock> {
    Arc::new(Mock::new(serde_json::from_str(r#"{"steps":[]}"#).unwrap()))
}

/// One of the host's conversations as a live view reaches it: its queue,
/// and its root's other side, whose news the test writes and which sees the
/// terminal's stops.
struct Conversation {
    queue: Arc<fake::Queue>,
    news: Script,
}

/// What a live view is given to show a conversation with `items` settled.
fn conversation(
    provider: &Arc<Mock>,
    items: &[Item],
    path: Option<&Path>,
) -> (link::Start, link::Root, Conversation) {
    let queue = Arc::new(fake::Queue::with(path, None));
    let start = crate::tests::link_start(
        items,
        provider.id(),
        provider.default_model(),
        queue.clone(),
    );
    let (root, news) = scripted();
    (start, root, Conversation { queue, news })
}

/// The host's side of a fork: the source's committed history captured when
/// asked, opened as a conversation of its own, handed to the test.
struct Factory {
    provider: Arc<Mock>,
    /// The source's committed history, when a fork is asked for.
    committed: Vec<Item>,
    gate: Option<Arc<Semaphore>>,
    begun: mpsc::UnboundedSender<()>,
    opened: mpsc::UnboundedSender<Conversation>,
    /// Counts forks whose construction ended, finished or dropped.
    ended: Arc<std::sync::atomic::AtomicUsize>,
}

/// Counts its drop: a fork's construction ended, whichever way.
struct Ended(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for Ended {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn options(provider: Arc<Mock>) -> Options {
    let mut options = crate::tests::ui(false).opts;
    let mut registry = bruh_core::provider::Providers::new();
    registry.register(provider);
    options.providers = crate::tests::LocalProviders::of(&registry);
    options
}

impl ForkFactory for Factory {
    fn fork(&self) -> BoxFuture<'static, Result<Opened>> {
        // Captured when asked, before any setup, as `ForkConversation` does.
        let committed = self.committed.clone();
        let provider = self.provider.clone();
        let gate = self.gate.clone();
        let begun = self.begun.clone();
        let opened = self.opened.clone();
        let ended = Ended(self.ended.clone());
        Box::pin(async move {
            let _ended = ended;
            begun.send(()).unwrap();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            let (start, root, fork) = conversation(&provider, &committed, None);
            opened.send(fork).unwrap();
            Ok(Opened {
                start,
                root,
                options: options(provider),
            })
        })
    }
}

struct Fixture {
    ui: Ui,
    source: Conversation,
    forks: Arc<Factory>,
    began: mpsc::UnboundedReceiver<()>,
    opened: mpsc::UnboundedReceiver<Conversation>,
}

/// A terminal on an empty conversation that forks with `committed` history,
/// once `gate` (if any) lets the fork's construction finish.
async fn fixture(committed: Vec<Item>, gate: Option<Arc<Semaphore>>) -> Fixture {
    let provider = mock();
    let (begun, began) = mpsc::unbounded_channel();
    let (opened_tx, opened) = mpsc::unbounded_channel();
    let forks = Arc::new(Factory {
        provider: provider.clone(),
        committed,
        gate,
        begun,
        opened: opened_tx,
        ended: Arc::default(),
    });
    let (start, root, source) = conversation(&provider, &[], None);
    let mut opts = options(provider);
    opts.forks = Some(forks.clone());
    let mut ui = Ui::new(start, opts, 80).await.unwrap();
    ui.live = Some(Box::new(Host::default()));
    ui.root = Some(root);
    Fixture {
        ui,
        source,
        forks,
        began,
        opened,
    }
}

/// The host took `text` from `conversation`'s queue and runs turn `turn`
/// on it: the provider is answering, and streamed "finished ".
fn started(conversation: &mut Conversation, turn: u64, text: &str) {
    assert_eq!(conversation.queue.take(), [text]);
    conversation.news.send(link::News::Started(turn));
    conversation.news.event(Event::Item(Item::user(text)));
    conversation
        .news
        .event(Event::Phase(bruh_core::state::Phase::AwaitingProvider));
    conversation
        .news
        .event(Event::TextDelta("finished ".into()));
}

/// The provider let `text`'s answer finish, and its turn ended.
fn finished(conversation: &mut Conversation, text: &str) {
    conversation.news.event(Event::TextDelta(text.into()));
    conversation
        .news
        .event(Event::Item(Item::assistant(format!("finished {text}"))));
    conversation
        .news
        .event(Event::Phase(bruh_core::state::Phase::Idle));
    conversation.news.send(crate::tests::ended_news(
        None,
        None,
        bruh_core::state::Phase::Idle,
        Default::default(),
    ));
}

async fn receive<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn selected_until(ui: &mut Ui, predicate: impl Fn(&Ui) -> bool) {
    while !predicate(ui) {
        let news = tokio::time::timeout(Duration::from_secs(5), next_news(&mut ui.root))
            .await
            .unwrap()
            .unwrap();
        ui.root_news(news, 80).unwrap();
    }
}

async fn adopt_fork(ui: &mut Ui) {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), next(&mut ui.live, 80))
            .await
            .unwrap()
        {
            News::Background(result) => result.unwrap(),
            News::Fork(result) => {
                ui.fork_ready(*result, 80).await.unwrap();
                return;
            }
        }
    }
}

fn transcript(ui: &mut Ui) -> String {
    ui.transcript
        .render(80)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn fork_responds_before_borrowed_source_is_released_and_views_keep_drafts_and_output() {
    let Fixture {
        mut ui,
        mut source,
        forks: _forks,
        began: _began,
        mut opened,
    } = fixture(vec![Item::user("source")], None).await;
    ui.submit("source".into(), 80).unwrap();
    started(&mut source, 1, "source");
    selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
    ui.input.insert_str("source unsent draft");
    ui.fork();
    adopt_fork(&mut ui).await;
    let mut branch = receive(&mut opened).await;
    assert_eq!(ui.live_id, 1);
    assert!(ui.input.is_empty());
    assert!(!ui.context_known);
    assert!(
        ui.inbox.is_empty(),
        "fork must not automatically continue the copied question"
    );
    assert!(!transcript(&mut ui).contains("finished "));
    assert!(branch.queue.pending().is_empty());
    ui.input.insert_str("branch draft");
    ui.submit("branch".into(), 80).unwrap();
    assert!(
        source.queue.pending().is_empty(),
        "the branch's message reached the source"
    );
    started(&mut branch, 1, "branch");
    selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
    finished(&mut branch, "branch");
    selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
    assert!(transcript(&mut ui).contains("finished branch"));
    assert!(
        ui.live.as_ref().unwrap().views[0].running_turn.is_some(),
        "source was stopped by forking"
    );
    assert_eq!(*source.news.remote.stop.borrow(), 0);
    finished(&mut source, "source");
    while ui.live.as_ref().unwrap().views[0].running_turn.is_some() {
        tokio::time::timeout(Duration::from_secs(5), background(&mut ui.live, 80))
            .await
            .unwrap()
            .unwrap();
    }
    ui.select_live(0);
    assert_eq!(ui.live_id, 0);
    assert_eq!(ui.input.text(), "source unsent draft");
    let shown = transcript(&mut ui);
    assert!(shown.contains("finished source"));
    assert!(!shown.contains("finished branch"));
    ui.select_live(0);
    assert_eq!(ui.input.text(), "branch draft");
    ui.shutdown_live().await;
    assert!(source.news.remote.dropped.has_changed().is_err());
    assert!(branch.news.remote.dropped.has_changed().is_err());
    assert!(source.queue.pending().is_empty());
}

#[tokio::test]
async fn stopping_selected_fork_does_not_stop_source_and_quit_joins_both() {
    let Fixture {
        mut ui,
        mut source,
        forks: _forks,
        began: _began,
        mut opened,
    } = fixture(vec![Item::user("source")], None).await;
    ui.submit("source".into(), 80).unwrap();
    started(&mut source, 1, "source");
    selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
    ui.fork();
    adopt_fork(&mut ui).await;
    let mut branch = receive(&mut opened).await;
    ui.submit("branch".into(), 80).unwrap();
    started(&mut branch, 1, "branch");
    selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
    ui.stop_turn();
    assert_eq!(*branch.news.remote.stop.borrow(), 1);
    branch.news.send(crate::tests::ended_news(
        None,
        Some(Vec::new()),
        bruh_core::state::Phase::Idle,
        Default::default(),
    ));
    selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
    assert!(ui.live.as_ref().unwrap().views[0].running_turn.is_some());
    assert_eq!(*source.news.remote.stop.borrow(), 0);
    assert!(!transcript(&mut ui).contains("finished source"));
    // Quit must also stop the still-running source, and let go of both.
    ui.stop_all();
    assert_eq!(*source.news.remote.stop.borrow(), 1);
    tokio::time::timeout(Duration::from_secs(5), ui.shutdown_live())
        .await
        .unwrap();
    assert!(source.news.remote.dropped.has_changed().is_err());
    assert!(branch.news.remote.dropped.has_changed().is_err());
}

#[tokio::test]
async fn quit_cancels_pending_factory_and_preserves_the_source() {
    let Fixture {
        mut ui,
        source,
        forks,
        mut began,
        mut opened,
    } = fixture(Vec::new(), Some(Arc::new(Semaphore::new(0)))).await;
    ui.fork();
    receive(&mut began).await;
    ui.fork();
    assert_eq!(
        ui.message.as_deref(),
        Some("a fork is already initializing")
    );
    ui.shutdown_live().await;
    assert_eq!(
        forks.ended.load(Ordering::SeqCst),
        1,
        "quitting abandons the fork being made"
    );
    assert!(opened.try_recv().is_err(), "the abandoned fork was opened");
    assert!(source.queue.pending().is_empty());
    assert_eq!(*source.news.remote.stop.borrow(), 0);
}

#[tokio::test]
async fn source_can_finish_during_setup_without_moving_the_captured_cutoff() {
    let gate = Arc::new(Semaphore::new(0));
    let Fixture {
        mut ui,
        mut source,
        forks: _forks,
        mut began,
        opened: _opened,
    } = fixture(vec![Item::user("source")], Some(gate.clone())).await;
    ui.submit("source".into(), 80).unwrap();
    started(&mut source, 1, "source");
    selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
    ui.fork();
    receive(&mut began).await;
    finished(&mut source, "source");
    selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
    assert!(transcript(&mut ui).contains("finished source"));
    assert!(ui.live.as_ref().unwrap().pending.is_some());
    gate.add_permits(1);
    adopt_fork(&mut ui).await;
    assert!(!transcript(&mut ui).contains("finished source"));
    assert_eq!(ui.live_id, 1);
    ui.shutdown_live().await;
}

#[tokio::test]
async fn saved_picker_focuses_other_live_roots_but_current_journal_still_resumes() {
    let directory = tempfile::tempdir().unwrap();
    let provider = mock();
    let source_path = directory.path().join("source.jsonl");
    let branch_path = directory.path().join("branch.jsonl");
    let (start, _, _) = conversation(&provider, &[], Some(&source_path));
    let mut ui = Ui::new(start, options(provider.clone()), 80).await.unwrap();
    let (start, _, _) = conversation(&provider, &[], Some(&branch_path));
    let mut other = Ui::new(start, options(provider), 80).await.unwrap();
    let (root, mut source_events) = scripted();
    ui.root = Some(root);
    other.live_id = 1;
    let mut host = Host::default();
    host.views.push(other);
    ui.live = Some(Box::new(host));
    assert!(
        !ui.focus_live_path(&source_path),
        "same-session selection is the connection's to reload"
    );
    assert_eq!(ui.live_id, 0);
    assert!(ui.focus_live_path(&branch_path));
    assert_eq!(ui.live_id, 1);
    assert!(!ui.focus_live_path(&branch_path));
    // Name maintenance has no Started/Ended envelope and belongs to its own
    // background projection, not whichever root happens to be on screen.
    let generation = ui.live.as_ref().unwrap().views[0].inbox.generation();
    source_events.event(Event::SessionNameChanged {
        path: source_path.clone(),
        generation,
        revision: 1,
        name: Some("Background source name".into()),
    });
    while ui.live.as_ref().unwrap().views[0].session_name.is_none() {
        tokio::time::timeout(Duration::from_secs(5), background(&mut ui.live, 80))
            .await
            .unwrap()
            .unwrap();
    }
    assert!(ui.session_name.is_none());
    assert!(ui.focus_live_path(&source_path));
    assert_eq!(ui.live_id, 0);
    assert_eq!(ui.session_name.as_deref(), Some("Background source name"));
    assert_eq!(ui.session_name_revision, 1);
    ui.shutdown_live().await;
}

#[test]
fn fork_and_live_are_frontend_commands_not_queued_resume_actions() {
    assert!(matches!(Ui::command(":fork"), Action::Fork));
    assert!(matches!(Ui::command(":live"), Action::Live));
    assert!(matches!(
        Ui::command(":fork unsent thought"),
        Action::Message(_)
    ));
}

#[tokio::test]
async fn terminal_eof_and_error_suspend_selected_and_background_roots() {
    for error in [false, true] {
        let mut ui = crate::tests::ui(false);
        let (root, selected) = link::Root::elsewhere();
        let selected_suspended = root.suspender();
        ui.root = Some(root);
        ui.running_turn = Some(17);
        let mut background = crate::tests::ui(false);
        let (root, other) = link::Root::elsewhere();
        let other_suspended = root.suspender();
        background.root = Some(root);
        background.running_turn = Some(23);
        let mut host = Host::default();
        host.views.push(background);
        ui.live = Some(Box::new(host));
        let (mut keys, keyboard) = Keys::scripted();
        if error {
            keyboard
                .send(Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "terminal closed",
                )))
                .unwrap();
        }
        drop(keyboard);
        let mut screen = crate::tests::Recorder::new(100);
        tokio::time::timeout(
            Duration::from_secs(2),
            ui.interact(&mut screen, &mut keys, RootLocation::Embedded),
        )
        .await
        .unwrap()
        .unwrap();
        // The human did not ask to stop: the turns are suspended for the next
        // executor, not stopped (RFC 0035).
        assert_eq!(*selected.stop.borrow(), 0);
        assert_eq!(*other.stop.borrow(), 0);
        assert!(selected_suspended.load(Ordering::SeqCst));
        assert!(other_suspended.load(Ordering::SeqCst));
        assert!(ui.final_session().suspended);
        ui.shutdown_live().await;
        assert!(selected.dropped.has_changed().is_err());
        assert!(other.dropped.has_changed().is_err());
    }
}
