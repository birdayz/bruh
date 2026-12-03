//! Idle naming is preemptible maintenance, never a conversational turn.

use super::{Ended, News, Root, start_owned};
use crate::action::{Action, Outcome};
use crate::event::{Event, EventTx};
use crate::inbox::Inbox;
use crate::item::{Item, Role, Usage};
use crate::provider::{Provider, ProviderId, Request, Response};
use crate::session::{AuxiliaryOutcome, Loaded, Meta, SessionRecord, SessionWriter};
use crate::session_store::{AutoNameState, SessionInfo, SessionPage, SessionQuery, SessionStore};
use crate::state::Phase;
use crate::stop::{StopDecision, StopPolicy, StopProposal, StopSnapshot};
use crate::tool::{Registry, ToolCtx};
use crate::{Agent, InterceptorCx, PluginRecord};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

const PATH: &str = "/driver-automatic-names/session.jsonl";
const PRIVATE_DELTA: &str = "PRIVATE_AUTOMATIC_TITLE_DELTA";

fn meta() -> Meta {
    Meta {
        provider: ProviderId::default_instance("driver-automatic-names"),
        model: "title-model".into(),
        cwd: "/driver-automatic-names".into(),
    }
}

fn title_usage() -> Usage {
    Usage {
        input: 17,
        output: 3,
        ..Default::default()
    }
}

#[derive(Default)]
struct Stored {
    records: Vec<SessionRecord>,
    name: Option<String>,
    revision: u64,
    attempted: u64,
    pinned: bool,
    claims: usize,
    saves: usize,
    reject_auxiliary: bool,
    auxiliary_write_attempts: usize,
}

#[derive(Default)]
struct MemoryStore {
    stored: Arc<Mutex<Stored>>,
    reads: AtomicUsize,
    read_changed: Notify,
    save_gate: Mutex<Option<Arc<SaveGate>>>,
}

impl MemoryStore {
    fn state(stored: &Stored) -> AutoNameState {
        AutoNameState {
            name: stored.name.clone(),
            revision: stored.revision,
            attempted_through_human_turn: stored.attempted,
        }
    }

    fn info(path: &Path, stored: &Stored) -> SessionInfo {
        SessionInfo {
            path: path.into(),
            name: stored.name.clone(),
            revision: stored.revision,
            meta: meta(),
            activity: 0,
        }
    }

    fn records(&self) -> Vec<SessionRecord> {
        self.stored.lock().unwrap().records.clone()
    }
}

struct MemoryWriter {
    path: PathBuf,
    stored: Arc<Mutex<Stored>>,
}

impl SessionWriter for MemoryWriter {
    fn path(&self) -> &Path {
        &self.path
    }

    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        let mut stored = self.stored.lock().unwrap();
        if records
            .iter()
            .any(|record| matches!(record, SessionRecord::Auxiliary(_)))
        {
            stored.auxiliary_write_attempts += 1;
            anyhow::ensure!(
                !stored.reject_auxiliary,
                "deliberately rejected auxiliary commit"
            );
        }
        stored.records.extend_from_slice(records);
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

impl SessionStore for MemoryStore {
    fn create(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        panic!("idle maintenance must not create a journal")
    }

    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(MemoryWriter {
            path: path.into(),
            stored: self.stored.clone(),
        }))
    }

    fn load(&self, _: &Path) -> Result<Loaded> {
        let records = self.records();
        let mut items = Vec::new();
        let mut usage = Vec::new();
        let mut auxiliary = Vec::new();
        for record in &records {
            match record {
                SessionRecord::Item(item) => items.push(item.clone()),
                SessionRecord::Compacted(replacement) => items = replacement.clone(),
                SessionRecord::Usage(sample) | SessionRecord::AuxiliaryUsage(sample) => {
                    usage.push(sample.usage);
                }
                SessionRecord::Auxiliary(call) => auxiliary.push(call.clone()),
                _ => {}
            }
        }
        Ok(Loaded {
            meta: meta(),
            records,
            items,
            usage,
            auxiliary,
        })
    }

    fn list(&self, _: &SessionQuery) -> Result<SessionPage> {
        panic!("idle maintenance must not list sessions")
    }

    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        Ok(Self::info(path, &self.stored.lock().unwrap()))
    }

    fn automatic_name_state(&self, _: &Path) -> Result<Option<AutoNameState>> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        self.read_changed.notify_one();
        let stored = self.stored.lock().unwrap();
        Ok((!stored.pinned).then(|| Self::state(&stored)))
    }

    fn claim_automatic_name(
        &self,
        _: &Path,
        expected_revision: u64,
        through_human_turn: u64,
    ) -> Result<Option<AutoNameState>> {
        let mut stored = self.stored.lock().unwrap();
        if stored.pinned
            || stored.revision != expected_revision
            || stored.attempted >= through_human_turn
        {
            return Ok(None);
        }
        stored.attempted = through_human_turn;
        stored.claims += 1;
        Ok(Some(Self::state(&stored)))
    }

    fn save_automatic_name(
        &self,
        path: &Path,
        expected_revision: u64,
        through_human_turn: u64,
        name: &str,
    ) -> Result<Option<SessionInfo>> {
        let gate = self.save_gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.wait();
        }
        let mut stored = self.stored.lock().unwrap();
        stored.saves += 1;
        if stored.pinned
            || stored.revision != expected_revision
            || stored.attempted != through_human_turn
        {
            return Ok(None);
        }
        let name = crate::session_store::validate_name(name)?;
        if stored.name.as_deref() != Some(name) {
            stored.name = Some(name.into());
            stored.revision += 1;
        }
        Ok(Some(Self::info(path, &stored)))
    }

    fn context_measurement_start(&self, _: &Path) -> Result<usize> {
        Ok(0)
    }

    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        let mut stored = self.stored.lock().unwrap();
        anyhow::ensure!(stored.revision == revision, "stale manual rename");
        stored.name = name
            .map(crate::session_store::validate_name)
            .transpose()?
            .map(String::from);
        stored.revision += 1;
        stored.pinned = true;
        Ok(Self::info(path, &stored))
    }

    fn reconcile(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// The stream has no timer or automatic release: only its owner can finish it.
#[derive(Default)]
struct TitleGate {
    entered: Notify,
    release: Notify,
    dropped: Notify,
    drops: AtomicUsize,
    completed: AtomicBool,
}

struct TitleDrop(Arc<TitleGate>);

impl Drop for TitleDrop {
    fn drop(&mut self) {
        self.0.drops.fetch_add(1, Ordering::SeqCst);
        self.0.dropped.notify_one();
    }
}

/// Hold metadata persistence after a measured response, not the provider itself.
#[derive(Default)]
struct SaveGate {
    entered: Notify,
    open: Mutex<bool>,
    changed: Condvar,
}

impl SaveGate {
    fn wait(&self) {
        self.entered.notify_one();
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.changed.wait(open).unwrap();
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

struct ReleaseSave(Arc<SaveGate>);

impl Drop for ReleaseSave {
    fn drop(&mut self) {
        self.0.release();
    }
}

enum Title {
    Held(Arc<TitleGate>),
    Ready,
}

#[derive(Debug, PartialEq, Eq)]
enum Dispatch {
    Main { auxiliary_before: usize },
    Title,
}

struct FakeProvider {
    titles: Mutex<VecDeque<Title>>,
    seen: Mutex<Vec<Dispatch>>,
    store: Arc<MemoryStore>,
}

#[async_trait]
impl Provider for FakeProvider {
    fn name(&self) -> &str {
        "driver-automatic-names"
    }

    fn default_model(&self) -> &str {
        "title-model"
    }

    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        // The automatic-name prompt marker is fixture routing, not authority.
        let naming = matches!(request.items.last(), Some(Item::Message {
            role: Role::User, text, ..
        }) if text.starts_with("[automatic session title]"));
        if !naming {
            let auxiliary_before = self
                .store
                .records()
                .iter()
                .filter(|record| matches!(record, SessionRecord::Auxiliary(_)))
                .count();
            self.seen
                .lock()
                .unwrap()
                .push(Dispatch::Main { auxiliary_before });
            let _ = tx.send(Event::TextDelta("Main response.".into()));
            return Ok(Response {
                items: vec![Item::assistant("Main response.")],
                usage: Usage {
                    input: 2,
                    output: 1,
                    ..Default::default()
                },
                ttft: None,
            });
        }
        self.seen.lock().unwrap().push(Dispatch::Title);
        let title = self.titles.lock().unwrap().pop_front();
        let _ = tx.send(Event::TextDelta(PRIVATE_DELTA.into()));
        let _ = tx.send(Event::ReasoningDelta(PRIVATE_DELTA.into()));
        let name = match title {
            Some(Title::Held(gate)) => {
                let _drop = TitleDrop(gate.clone());
                gate.entered.notify_one();
                gate.release.notified().await;
                gate.completed.store(true, Ordering::SeqCst);
                "{\"name\":\"Driver maintenance\"}"
            }
            Some(Title::Ready) => "{\"name\":\"Driver maintenance\"}",
            None => "{\"name\":null}",
        };
        Ok(Response {
            items: vec![Item::assistant(name)],
            usage: title_usage(),
            ttft: None,
        })
    }
}

struct CountStops(Arc<AtomicUsize>);

#[async_trait]
impl StopPolicy for CountStops {
    fn enabled(&self, _: &[SessionRecord]) -> Result<bool> {
        Ok(true)
    }

    async fn check(&mut self, _: StopSnapshot, _: &mut dyn InterceptorCx) -> Result<StopProposal> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(StopProposal {
            records: Vec::new(),
            decision: StopDecision::Finish,
            message: "main turn finished".into(),
        })
    }

    fn pause(&self, _: &[SessionRecord], _: &str) -> Result<Vec<PluginRecord>> {
        Ok(Vec::new())
    }
}

struct Fixture {
    agent: Agent,
    provider: Arc<FakeProvider>,
    store: Arc<MemoryStore>,
    stops: Arc<AtomicUsize>,
}

fn fixture(title: Title, records: Vec<SessionRecord>) -> Fixture {
    let store = Arc::new(MemoryStore::default());
    store.stored.lock().unwrap().records = records.clone();
    attach(store, title, records)
}

fn attach(store: Arc<MemoryStore>, title: Title, records: Vec<SessionRecord>) -> Fixture {
    let provider = Arc::new(FakeProvider {
        titles: Mutex::new(VecDeque::from([title])),
        seen: Mutex::new(Vec::new()),
        store: store.clone(),
    });
    let stops = Arc::new(AtomicUsize::new(0));
    let count = stops.clone();
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: "/driver-automatic-names".into(),
        },
    )
    .with_plugin("maintenance-stop", |host| {
        host.stop_policy(CountStops(count))
    })
    .unwrap()
    .with_session(store.open(Path::new(PATH)).unwrap())
    .with_automatic_names(true);
    agent.set_session_store(Some(store.clone()));
    agent.resume(records).unwrap();
    Fixture {
        agent,
        provider,
        store,
        stops,
    }
}

async fn observed<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the expected driver boundary was not reached")
}

async fn next(root: &mut Root) -> News {
    observed(root.news.recv())
        .await
        .expect("the driver closed its news channel")
}

async fn turn(root: &mut Root) -> (Vec<Event>, Ended) {
    assert!(matches!(next(root).await, News::Started(_)));
    let mut events = Vec::new();
    loop {
        match next(root).await {
            News::Event(event) => events.push(event),
            News::Ended(ended) => {
                assert!(ended.error.is_none(), "{:?}", ended.error);
                assert!(ended.interrupted.is_none());
                assert_eq!(ended.phase, Phase::Idle);
                return (events, ended);
            }
            News::Started(_) => panic!("a second turn started before the first ended"),
            News::Switch(_) => {},
        }
    }
}

fn drain(news: &mut mpsc::UnboundedReceiver<News>) -> Vec<News> {
    let mut out = Vec::new();
    while let Ok(news) = news.try_recv() {
        out.push(news);
    }
    out
}

fn assert_maintenance_only(news: &[News]) {
    for news in news {
        let News::Event(event) = news else {
            panic!("idle naming opened or ended a turn: {news:?}");
        };
        assert!(
            !matches!(
                event,
                Event::TextDelta(_)
                    | Event::ReasoningDelta(_)
                    | Event::Item(_)
                    | Event::Phase(_)
                    | Event::TurnEnd
                    | Event::StopEvaluated { .. }
                    | Event::ActionStarted(_)
                    | Event::ActionFinished { .. }
                    | Event::ToolStart { .. }
                    | Event::ToolEnd { .. }
            ),
            "idle naming leaked conversational output: {event:?}"
        );
    }
}

fn assert_cancelled(store: &MemoryStore) {
    let records = store.records();
    let call = records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Auxiliary(call) => Some(call),
            _ => None,
        })
        .expect("dropping idle work must flush its auxiliary diagnostic");
    assert_eq!(call.purpose, "session_name");
    assert!(
        matches!(&call.outcome, AuxiliaryOutcome::Failed { error }
        if error.contains("cancelled before completion")),
        "{call:?}"
    );
}

// Executor checkpoints, not clock sleeps: unrelated watch/notify wakes must not
// turn the same input revision into another maintenance attempt.
async fn checkpoint() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

async fn shutdown(mut root: Root, driver: JoinHandle<Agent>) -> (Agent, Vec<News>) {
    let mut news = std::mem::replace(&mut root.news, mpsc::unbounded_channel().1);
    drop(root);
    let agent = observed(driver).await.expect("driver task panicked");
    (agent, drain(&mut news))
}

struct Running {
    root: Root,
    driver: JoinHandle<Agent>,
    inbox: Inbox,
    provider: Arc<FakeProvider>,
    store: Arc<MemoryStore>,
    stops: Arc<AtomicUsize>,
    gate: Arc<TitleGate>,
}

async fn held() -> Running {
    let gate = Arc::new(TitleGate::default());
    let Fixture {
        agent,
        provider,
        store,
        stops,
    } = fixture(Title::Held(gate.clone()), Vec::new());
    let inbox = agent.inbox();
    inbox.push_user("Verify driver maintenance cancellation");
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    turn(&mut root).await;
    observed(gate.entered.notified()).await;
    assert_maintenance_only(&drain(&mut root.news));
    Running {
        root,
        driver,
        inbox,
        provider,
        store,
        stops,
        gate,
    }
}

#[tokio::test]
async fn completed_name_is_only_metadata_news_not_a_turn_phase_or_stop_cycle() {
    let fixture = fixture(Title::Ready, Vec::new());
    let inbox = fixture.agent.inbox();
    let generation = inbox.generation();
    inbox.push_user("Verify driver maintenance cancellation");
    let (mut root, run) = start_owned(fixture.agent);
    let driver = tokio::spawn(run);
    turn(&mut root).await;
    let mut maintenance = Vec::new();
    loop {
        let news = next(&mut root).await;
        let named = matches!(&news, News::Event(Event::SessionNameChanged {
            path, generation: actual, revision: 1, name,
        }) if path == Path::new(PATH) && *actual == generation
            && name.as_deref() == Some("Driver maintenance"));
        maintenance.push(news);
        if named {
            break;
        }
    }
    assert_maintenance_only(&maintenance);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    let reads = fixture.store.reads.load(Ordering::SeqCst);
    for _ in 0..3 {
        inbox.wake_observers();
        root.cancel_maintenance();
        checkpoint().await;
    }
    assert_eq!(fixture.store.reads.load(Ordering::SeqCst), reads);
    assert_eq!(fixture.provider.seen.lock().unwrap().len(), 2);
    assert_eq!(fixture.store.stored.lock().unwrap().claims, 1);
    assert_maintenance_only(&drain(&mut root.news));
    let (agent, news) = shutdown(root, driver).await;
    assert_maintenance_only(&news);
    assert_eq!(agent.phase(), Phase::Idle);
    assert_eq!(agent.items().len(), 2);
    assert_eq!(agent.cost().input(), 19);
    assert_eq!(agent.cost().output, 4);
    assert!(
        !serde_json::to_string(agent.items())
            .unwrap()
            .contains(PRIVATE_DELTA)
    );
}

async fn input_preempts_title(make_title_ready: bool) {
    let mut running = held().await;
    if make_title_ready {
        // Both branches are ready before the driver is polled again. Input must
        // win; it must not accept a title result or metadata save first.
        running.gate.release.notify_one();
    }
    running.inbox.push_user("New human input has priority");
    let (events, ended) = turn(&mut running.root).await;
    assert_eq!(ended.cost.input(), 4);
    assert_eq!(running.gate.drops.load(Ordering::SeqCst), 1);
    assert!(!running.gate.completed.load(Ordering::SeqCst));
    assert_cancelled(&running.store);
    assert_eq!(running.stops.load(Ordering::SeqCst), 2);
    assert_eq!(
        &running.provider.seen.lock().unwrap()[..3],
        [
            Dispatch::Main {
                auxiliary_before: 0
            },
            Dispatch::Title,
            Dispatch::Main {
                auxiliary_before: 1
            },
        ],
        "the cancelled diagnostic must be durable before dispatching new input"
    );
    assert!(!events.iter().any(|event| matches!(event,
        Event::TextDelta(text) | Event::ReasoningDelta(text) if text.contains(PRIVATE_DELTA)
    )));
    let (agent, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);
    assert_eq!(agent.items().len(), 4);
    assert!(!running.gate.completed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn indefinitely_held_title_does_not_delay_new_human_request_or_ended_news() {
    input_preempts_title(false).await;
}

#[tokio::test]
async fn new_input_wins_over_a_simultaneously_ready_title_response() {
    input_preempts_title(true).await;
}

#[tokio::test]
async fn pending_input_is_dispatched_before_any_due_title_request() {
    let fixture = fixture(
        Title::Ready,
        vec![
            SessionRecord::Item(Item::user("Already completed human input")),
            SessionRecord::Item(Item::assistant("Already completed response")),
        ],
    );
    let inbox = fixture.agent.inbox();
    inbox.push_user("Pending at driver startup");
    let (mut root, run) = start_owned(fixture.agent);
    let driver = tokio::spawn(run);
    turn(&mut root).await;
    assert_eq!(
        fixture.provider.seen.lock().unwrap().first(),
        Some(&Dispatch::Main {
            auxiliary_before: 0
        })
    );
    let (agent, news) = shutdown(root, driver).await;
    assert_maintenance_only(&news);
    assert_eq!(agent.items().len(), 4);
}

#[tokio::test]
async fn queued_manual_name_action_cancels_idle_title_before_pinning_metadata() {
    let mut running = held().await;
    let id = running
        .inbox
        .push_action(Action::Name(Some("Manual title".into())));
    let (events, _) = turn(&mut running.root).await;
    assert!(events.iter().any(|event| matches!(event,
        Event::ActionFinished { action, result: Ok(Outcome::Name(name)), .. }
            if action.id == id && name.as_deref() == Some("Manual title")
    )));
    assert_cancelled(&running.store);
    assert_eq!(running.gate.drops.load(Ordering::SeqCst), 1);
    assert!(!running.gate.completed.load(Ordering::SeqCst));
    assert_eq!(running.provider.seen.lock().unwrap().len(), 2);
    assert_eq!(running.stops.load(Ordering::SeqCst), 1);
    {
        let stored = running.store.stored.lock().unwrap();
        assert!(stored.pinned);
        assert_eq!(stored.name.as_deref(), Some("Manual title"));
        assert_eq!(stored.saves, 0);
    }
    let (_, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);
}

#[derive(Clone, Copy)]
enum Cancel {
    Root,
    Stopper,
    PreviousTurn,
}

async fn cancel_idle(cancel: Cancel) {
    let mut running = held().await;
    match cancel {
        Cancel::Root => running.root.cancel_maintenance(),
        Cancel::Stopper => running.root.stopper().cancel_maintenance(),
        Cancel::PreviousTurn => running.root.stop(1),
    }
    observed(running.gate.dropped.notified()).await;
    assert_cancelled(&running.store);
    assert_eq!(running.stops.load(Ordering::SeqCst), 1);
    assert_maintenance_only(&drain(&mut running.root.news));
    let reads = running.store.reads.load(Ordering::SeqCst);
    for _ in 0..3 {
        running.inbox.wake_observers();
        running.root.cancel_maintenance();
        checkpoint().await;
    }
    assert_eq!(running.store.reads.load(Ordering::SeqCst), reads);
    assert_eq!(running.provider.seen.lock().unwrap().len(), 2);
    let (_, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);
}

#[tokio::test]
async fn root_maintenance_cancel_does_not_emit_ended_or_retry_unchanged_input() {
    cancel_idle(Cancel::Root).await;
}

#[tokio::test]
async fn cloned_stopper_can_cancel_idle_work_without_a_turn_id() {
    cancel_idle(Cancel::Stopper).await;
}

#[tokio::test]
async fn stopping_the_finished_turn_cancels_idle_work_without_another_ended() {
    cancel_idle(Cancel::PreviousTurn).await;
}

#[tokio::test]
async fn shutdown_cancels_an_indefinitely_held_title_and_returns_its_diagnostic() {
    let running = held().await;
    let (agent, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);
    assert_cancelled(&running.store);
    assert_eq!(running.gate.drops.load(Ordering::SeqCst), 1);
    assert!(!running.gate.completed.load(Ordering::SeqCst));
    assert_eq!(agent.phase(), Phase::Idle);
    assert_eq!(agent.items().len(), 2);
    assert_eq!(agent.cost().input(), 2);
    assert!(
        !agent
            .records()
            .iter()
            .any(|record| matches!(record, SessionRecord::AuxiliaryUsage(_)))
    );
}

#[tokio::test]
async fn shutdown_preserves_already_measured_auxiliary_usage_while_metadata_is_held() {
    let fixture = fixture(Title::Ready, Vec::new());
    let gate = Arc::new(SaveGate::default());
    let release = ReleaseSave(gate.clone());
    *fixture.store.save_gate.lock().unwrap() = Some(gate.clone());
    fixture
        .agent
        .inbox()
        .push_user("Measure the auxiliary request before shutdown");
    let (mut root, run) = start_owned(fixture.agent);
    let driver = tokio::spawn(run);
    turn(&mut root).await;
    observed(gate.entered.notified()).await;
    let (agent, news) = shutdown(root, driver).await;
    assert_maintenance_only(&news);
    assert!(
        !news
            .iter()
            .any(|news| matches!(news, News::Event(Event::SessionNameChanged { .. })))
    );
    assert_eq!(
        news.iter()
            .filter(|news| matches!(news,
                News::Event(Event::AuxiliaryUsage { usage, .. }) if *usage == title_usage()
            ))
            .count(),
        1
    );
    let records = agent.records();
    assert!(records.iter().any(|record| matches!(record,
        SessionRecord::Auxiliary(call) if call.purpose == "session_name"
            && matches!(call.outcome, AuxiliaryOutcome::Completed { usage, .. } if usage == title_usage())
    )));
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record,
                SessionRecord::AuxiliaryUsage(sample) if sample.usage == title_usage()
            ))
            .count(),
        1
    );
    assert_eq!(agent.cost().input(), 19);
    assert_eq!(agent.cost().output, 4);
    assert_eq!(agent.phase(), Phase::Idle);
    assert_eq!(agent.items().len(), 2);
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    drop(release);
}

#[tokio::test]
async fn ten_second_deadline_cancels_title_without_a_turn_or_reopening_retry() {
    let mut running = held().await;
    // Pause only after the provider is entered: eligibility uses spawn_blocking,
    // which is real work and must not race Tokio's automatic virtual-time jump.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    observed(running.gate.dropped.notified()).await;
    assert_cancelled(&running.store);
    assert!(!running.gate.completed.load(Ordering::SeqCst));
    assert_maintenance_only(&drain(&mut running.root.news));
    tokio::time::advance(Duration::from_secs(60)).await;
    running.inbox.wake_observers();
    checkpoint().await;
    assert_eq!(running.provider.seen.lock().unwrap().len(), 2);
    assert_eq!(running.store.stored.lock().unwrap().claims, 1);
    let (agent, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);

    // Reopening respects the durable attempt cursor, even though there is still
    // no saved name. No conversational input means no provider request at all.
    tokio::time::resume();
    let records = agent.records().to_vec();
    drop(agent);
    let reopened = attach(running.store.clone(), Title::Ready, records);
    let reads = running.store.reads.load(Ordering::SeqCst);
    let (root, run) = start_owned(reopened.agent);
    let driver = tokio::spawn(run);
    observed(async {
        loop {
            let changed = running.store.read_changed.notified();
            if running.store.reads.load(Ordering::SeqCst) > reads {
                break;
            }
            changed.await;
        }
    })
    .await;
    checkpoint().await;
    let (_, news) = shutdown(root, driver).await;
    assert_maintenance_only(&news);
    assert_eq!(running.provider.seen.lock().unwrap().len(), 2);
    assert!(reopened.provider.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stale_stop_does_not_cancel_maintenance_after_newly_admitted_input() {
    let mut running = held().await;
    let next_title = Arc::new(TitleGate::default());
    running
        .provider
        .titles
        .lock()
        .unwrap()
        .push_back(Title::Held(next_title.clone()));
    running.root.stop(1);
    observed(running.gate.dropped.notified()).await;
    assert_cancelled(&running.store);
    running
        .inbox
        .push_user("A new input earns a new naming attempt");
    turn(&mut running.root).await;
    observed(next_title.entered.notified()).await;
    assert_eq!(next_title.drops.load(Ordering::SeqCst), 0);
    assert_eq!(running.store.stored.lock().unwrap().claims, 2);
    assert_eq!(running.stops.load(Ordering::SeqCst), 2);
    assert_maintenance_only(&drain(&mut running.root.news));
    let (_, news) = shutdown(running.root, running.driver).await;
    assert_maintenance_only(&news);
    assert_eq!(next_title.drops.load(Ordering::SeqCst), 1);
    assert!(!next_title.completed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn rejected_auxiliary_commit_parks_before_new_input_or_actions_can_start() {
    let fixture = fixture(Title::Ready, Vec::new());
    fixture.store.stored.lock().unwrap().reject_auxiliary = true;
    let inbox = fixture.agent.inbox();
    inbox.push_user("Complete the conversational turn before maintenance fails");
    let (mut root, run) = start_owned(fixture.agent);
    let driver = tokio::spawn(run);
    turn(&mut root).await;
    let mut maintenance = Vec::new();
    loop {
        let news = next(&mut root).await;
        let terminal = matches!(&news, News::Event(Event::Error(error))
            if error.contains("close and reopen")
                && error.contains("Pending input has not been retried"));
        maintenance.push(news);
        if terminal {
            break;
        }
    }
    assert_maintenance_only(&maintenance);
    super::assert_messaging_revoked(&inbox);
    assert!(maintenance.iter().any(|news| matches!(news,
        News::Event(Event::Notice { message, .. })
            if message.contains("deliberately rejected auxiliary commit")
    )));
    inbox.push_user("Keep this human input queued");
    let action = inbox.push_action(Action::InspectName);
    for _ in 0..3 {
        inbox.wake_observers();
        root.stop(1);
        checkpoint().await;
    }
    assert_maintenance_only(&drain(&mut root.news));
    assert_eq!(inbox.pending_users(), ["Keep this human input queued"]);
    assert_eq!(inbox.snapshot().actions.len(), 1);
    assert_eq!(inbox.snapshot().actions[0].id, action);
    assert_eq!(
        fixture.provider.seen.lock().unwrap().as_slice(),
        [
            Dispatch::Main {
                auxiliary_before: 0
            },
            Dispatch::Title,
        ]
    );
    assert_eq!(fixture.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture
            .store
            .stored
            .lock()
            .unwrap()
            .auxiliary_write_attempts,
        1
    );
    assert_eq!(fixture.store.stored.lock().unwrap().saves, 0);
    let (agent, news) = shutdown(root, driver).await;
    assert_maintenance_only(&news);
    assert!(agent.ensure_ready_for_input().is_err());
    assert_eq!(
        agent.inbox().pending_users(),
        ["Keep this human input queued"]
    );
    assert_eq!(agent.inbox().snapshot().actions[0].id, action);
    assert_eq!(agent.items().len(), 2);
}
