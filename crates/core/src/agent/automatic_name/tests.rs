use super::Agent;
use crate::event::{Event, EventRx, EventTx};
use crate::item::{Item, MessageOrigin, Role, Usage};
use crate::provider::{OutputOptions, Provider, ProviderId, Request, Response, ResponseFailure};
use crate::session::{AuxiliaryOutcome, Loaded, Meta, SessionRecord, SessionWriter};
use crate::session_store::{AutoNameState, SessionInfo, SessionPage, SessionQuery, SessionStore};
use crate::tool::{Async, Concurrency, Registry, Tool, ToolCtx, ToolDef, ToolOut};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const PATH: &str = "/automatic-name-tests/session.jsonl";

fn meta() -> Meta {
    Meta {
        provider: ProviderId::default_instance("automatic-name-script"),
        model: "name-model".into(),
        cwd: "/automatic-name-tests".into(),
    }
}

fn turn(text: &str) -> Vec<SessionRecord> {
    vec![
        SessionRecord::Item(Item::user(text)),
        SessionRecord::Item(Item::assistant("Completed.")),
    ]
}

fn naming_usage() -> Usage {
    Usage {
        input: 17,
        cached_input: 5,
        output: 3,
        ..Usage::default()
    }
}

#[derive(Default)]
struct Stored {
    name: Option<String>,
    revision: u64,
    attempted: u64,
    pinned: bool,
    records: Vec<SessionRecord>,
    claims: usize,
    saves: usize,
    creates: usize,
}

/// Metadata CAS and logical records only: no codec, filesystem or database.
#[derive(Clone)]
struct MemoryStore {
    stored: Arc<Mutex<Stored>>,
    supported: bool,
    context_start: usize,
}

impl MemoryStore {
    fn new(records: Vec<SessionRecord>) -> Arc<Self> {
        Arc::new(Self {
            stored: Arc::new(Mutex::new(Stored {
                records,
                ..Stored::default()
            })),
            supported: true,
            context_start: 0,
        })
    }

    fn info(&self, path: &Path, stored: &Stored) -> SessionInfo {
        SessionInfo {
            path: path.into(),
            name: stored.name.clone(),
            meta: meta(),
            activity: 0,
            revision: stored.revision,
        }
    }

    fn state(stored: &Stored) -> AutoNameState {
        AutoNameState {
            name: stored.name.clone(),
            revision: stored.revision,
            attempted_through_human_turn: stored.attempted,
        }
    }

    fn records(&self) -> Vec<SessionRecord> {
        self.stored.lock().unwrap().records.clone()
    }
}

struct MemoryWriter {
    store: MemoryStore,
    path: PathBuf,
}

impl SessionWriter for MemoryWriter {
    fn path(&self) -> &Path {
        &self.path
    }

    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.store
            .stored
            .lock()
            .unwrap()
            .records
            .extend_from_slice(records);
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

impl SessionStore for MemoryStore {
    fn create(&self, path: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.stored.lock().unwrap().creates += 1;
        self.open(path)
    }

    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(MemoryWriter {
            store: self.clone(),
            path: path.into(),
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
                    usage.push(sample.usage)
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
        unimplemented!("automatic maintenance never lists sessions")
    }

    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        Ok(self.info(path, &self.stored.lock().unwrap()))
    }

    fn automatic_name_state(&self, _: &Path) -> Result<Option<AutoNameState>> {
        let stored = self.stored.lock().unwrap();
        Ok((self.supported && !stored.pinned).then(|| Self::state(&stored)))
    }

    fn claim_automatic_name(
        &self,
        _: &Path,
        expected_revision: u64,
        through_human_turn: u64,
    ) -> Result<Option<AutoNameState>> {
        let mut stored = self.stored.lock().unwrap();
        if !self.supported
            || stored.pinned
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
        let mut stored = self.stored.lock().unwrap();
        stored.saves += 1;
        if !self.supported
            || stored.pinned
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
        Ok(Some(self.info(path, &stored)))
    }

    fn context_measurement_start(&self, _: &Path) -> Result<usize> {
        Ok(self.context_start)
    }

    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        let mut stored = self.stored.lock().unwrap();
        anyhow::ensure!(stored.revision == revision, "stale manual revision");
        stored.name = name
            .map(crate::session_store::validate_name)
            .transpose()?
            .map(String::from);
        stored.revision += 1;
        stored.pinned = true;
        Ok(self.info(path, &stored))
    }

    fn reconcile(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
struct CallGate {
    entered: Notify,
    release: Notify,
}

enum Reply {
    Items(Vec<Item>),
    Failure,
}

struct Step {
    reply: Reply,
    gate: Option<Arc<CallGate>>,
}

impl Step {
    fn text(text: &str) -> Self {
        Self {
            reply: Reply::Items(vec![Item::assistant(text)]),
            gate: None,
        }
    }

    fn held(text: &str, gate: Arc<CallGate>) -> Self {
        Self {
            gate: Some(gate),
            ..Self::text(text)
        }
    }
}

#[derive(Clone)]
struct Seen {
    items: Vec<Item>,
    model: String,
    effort: Option<String>,
    system: String,
    tools: Vec<(String, String, serde_json::Value)>,
    output: OutputOptions,
    conversation_id: Option<String>,
}

struct Script {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<Seen>>,
    main_requests: AtomicUsize,
    /// Advertised effort levels; none unless a test sets them.
    efforts: Mutex<Vec<String>>,
}

impl Script {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            main_requests: AtomicUsize::new(0),
            efforts: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

#[async_trait]
impl Provider for Script {
    fn name(&self) -> &str {
        "automatic-name-script"
    }

    fn default_model(&self) -> &str {
        "name-model"
    }

    async fn effort_options(&self, _model: &str) -> crate::provider::EffortOptions {
        crate::provider::EffortOptions {
            levels: self.efforts.lock().unwrap().clone(),
            default: None,
        }
    }

    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        let is_name = matches!(
            request.items.last(),
            Some(Item::Message { role: Role::User, text, .. })
                if text.starts_with(super::AUTOMATIC_NAME_PROMPT_PREFIX)
                    || text.starts_with(super::NAME_PROMPT)
        );
        if !is_name {
            self.main_requests.fetch_add(1, Ordering::SeqCst);
            return Ok(Response {
                items: vec![Item::assistant("Main conversation response.")],
                usage: Usage::default(),
                ttft: None,
            });
        }
        self.seen.lock().unwrap().push(Seen {
            items: request.items.to_vec(),
            model: request.model.into(),
            effort: request.effort.map(String::from),
            system: request.system.into(),
            tools: request
                .tools
                .iter()
                .map(|tool| {
                    (
                        tool.name.clone(),
                        tool.description.clone(),
                        tool.parameters.clone(),
                    )
                })
                .collect(),
            output: request.output,
            conversation_id: request.conversation_id.map(String::from),
        });
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected automatic naming request");
        let _ = tx.send(Event::TextDelta("private name delta".into()));
        let _ = tx.send(Event::ReasoningDelta("private name reasoning".into()));
        if let Some(gate) = step.gate {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        match step.reply {
            Reply::Items(items) => Ok(Response {
                items,
                usage: naming_usage(),
                ttft: None,
            }),
            Reply::Failure => {
                Err(ResponseFailure::new("measured naming failure", naming_usage(), None).into())
            }
        }
    }
}

struct Trap(Arc<AtomicUsize>);

#[async_trait]
impl Tool for Trap {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOut::ok("must not run for naming")
    }
}

struct Fixture {
    agent: Agent,
    provider: Arc<Script>,
    store: Arc<MemoryStore>,
    tool_runs: Arc<AtomicUsize>,
}

fn attach(store: Arc<MemoryStore>, provider: Arc<Script>) -> Fixture {
    let tool_runs = Arc::new(AtomicUsize::new(0));
    let tools = Registry::new();
    tools
        .register(
            Arc::new(Trap(tool_runs.clone())),
            ToolDef {
                name: "trap".into(),
                description: "A tool that automatic names must never execute".into(),
                parameters: serde_json::json!({"type": "object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
                doc: None,
            },
        )
        .unwrap();
    let mut agent = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: "/automatic-name-tests".into(),
        },
    )
    .with_system("Preserve this cached system prefix.")
    .with_session(store.open(Path::new(PATH)).unwrap())
    .with_automatic_names(true);
    agent.set_session_store(Some(store.clone()));
    agent.resume(store.records()).unwrap();
    Fixture {
        agent,
        provider,
        store,
        tool_runs,
    }
}

fn fixture(records: Vec<SessionRecord>, steps: Vec<Step>) -> Fixture {
    attach(MemoryStore::new(records), Script::new(steps))
}

fn append(fixture: &mut Fixture, records: Vec<SessionRecord>) {
    let mut all = fixture.agent.records().to_vec();
    all.extend(records);
    fixture.store.stored.lock().unwrap().records = all.clone();
    fixture.agent.resume(all).unwrap();
}

fn drain(mut rx: EventRx) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

fn assert_no_conversation_events(events: &[Event]) {
    assert!(
        events.iter().all(|event| !matches!(
            event,
            Event::TextDelta(_)
                | Event::ReasoningDelta(_)
                | Event::Item(_)
                | Event::ToolStart { .. }
                | Event::ToolEnd { .. }
                | Event::Phase(_)
                | Event::TurnEnd
                | Event::ActionStarted(_)
                | Event::ActionFinished { .. }
        )),
        "automatic maintenance emitted conversation/action output: {events:?}"
    );
}

#[tokio::test]
async fn first_completed_human_turn_gets_a_name_from_a_bounded_excerpt() {
    let mut fixture = fixture(
        turn("Repair the cache eviction race"),
        vec![Step::text("{\"name\":\"Cache eviction race\"}")],
    );
    fixture.agent.set_effort(Some("high".into())).unwrap();
    let history = fixture.agent.items().to_vec();
    let (tx, rx) = crate::event::channel();

    fixture.agent.auto_name_if_due(&tx).await.unwrap();

    let info = fixture.store.metadata(Path::new(PATH)).unwrap();
    assert_eq!(info.name.as_deref(), Some("Cache eviction race"));
    assert_eq!(info.revision, 1);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
    assert_eq!(fixture.provider.requests(), 1);
    assert_eq!(fixture.agent.items(), history);
    assert_eq!(fixture.tool_runs.load(Ordering::SeqCst), 0);
    let seen = fixture.provider.seen.lock().unwrap();
    // One user message; not the conversation's system prompt or tools.
    let [
        Item::Message {
            role: Role::User,
            text,
            ..
        },
    ] = &seen[0].items[..]
    else {
        panic!("naming sent more than one message: {:?}", seen[0].items);
    };
    assert!(
        text.starts_with(super::AUTOMATIC_NAME_PROMPT_PREFIX),
        "{text}"
    );
    assert!(text.contains("Current automatic title: null."), "{text}");
    assert!(
        text.ends_with(
            "<conversation>\nHuman (message 1 of 1):\nRepair the cache eviction race\n\n\
             Assistant:\nCompleted.\n</conversation>"
        ),
        "{text}"
    );
    assert_eq!(seen[0].model, "name-model");
    assert_eq!(seen[0].effort.as_deref(), Some("high"));
    assert_eq!(seen[0].system, super::NAMING_SYSTEM);
    assert!(seen[0].tools.is_empty());
    assert_eq!(seen[0].output, OutputOptions::default());
    assert!(seen[0].conversation_id.is_some());
    drop(seen);
    let events = drain(rx);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event,
                Event::SessionNameChanged { path, generation, revision: 1, name }
                    if path == Path::new(PATH)
                        && *generation == fixture.agent.inbox().generation()
                        && name.as_deref() == Some("Cache eviction race")
            ))
            .count(),
        1
    );
    assert_no_conversation_events(&events);
}

#[tokio::test]
async fn a_null_greeting_defers_until_the_next_original_human_input() {
    let mut fixture = fixture(
        turn("Hello"),
        vec![
            Step::text("{\"name\":null}"),
            Step::text("{\"name\":\"SQLite writer leases\"}"),
        ],
    );
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 1);
    assert_eq!(fixture.store.metadata(Path::new(PATH)).unwrap().name, None);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
    assert_eq!(fixture.store.stored.lock().unwrap().revision, 0);

    append(
        &mut fixture,
        vec![
            SessionRecord::Item(Item::user_from(
                "background task completed",
                Some(MessageOrigin::Runtime),
            )),
            SessionRecord::Item(Item::user_from(
                "[reply from worker] useful result",
                Some(MessageOrigin::Agent),
            )),
            SessionRecord::Compacted(vec![
                Item::user_from("checkpoint", Some(MessageOrigin::Compaction)),
                Item::assistant("Checkpoint retained."),
            ]),
        ],
    );
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(
        fixture.provider.requests(),
        1,
        "nonhuman work retried naming"
    );
    append(&mut fixture, turn("Investigate SQLite writer leases"));
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 2);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 2);
    assert_eq!(
        fixture
            .store
            .metadata(Path::new(PATH))
            .unwrap()
            .name
            .as_deref(),
        Some("SQLite writer leases")
    );
}

#[tokio::test]
async fn an_existing_automatic_name_is_reassessed_only_after_three_more_human_turns() {
    let mut fixture = fixture(
        turn("Repair cache eviction"),
        vec![
            Step::text("{\"name\":\"Cache eviction\"}"),
            Step::text("{\"name\":\"Concurrent cache eviction\"}"),
            Step::text("{\"name\":null}"),
        ],
    );
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    for text in ["Reproduce the issue", "It involves concurrent readers"] {
        append(&mut fixture, turn(text));
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.provider.requests(), 1);
    }
    append(&mut fixture, turn("Implement a concurrent eviction fix"));
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 2);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 4);
    assert_eq!(
        fixture
            .store
            .metadata(Path::new(PATH))
            .unwrap()
            .name
            .as_deref(),
        Some("Concurrent cache eviction")
    );
    for text in [
        "Add stress tests",
        "Check the lock order",
        "Finish verification",
    ] {
        append(&mut fixture, turn(text));
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
    }
    assert_eq!(fixture.provider.requests(), 3);
    let stored = fixture.store.stored.lock().unwrap();
    assert_eq!(
        stored.attempted, 7,
        "null refinement did not advance cursor"
    );
    assert_eq!(
        stored.revision, 2,
        "null refinement changed public revision"
    );
}

#[tokio::test]
async fn attempted_cursor_survives_reopening_and_auxiliary_records_do_not_retry() {
    let mut fixture = fixture(turn("Hello"), vec![Step::text("{\"name\":null}")]);
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert!(
        fixture
            .agent
            .records()
            .iter()
            .any(|record| matches!(record, SessionRecord::Auxiliary(_)))
    );
    let store = fixture.store.clone();
    drop(fixture);
    let mut reopened = attach(store, Script::new(vec![]));
    reopened.agent.auto_name_if_due(&tx).await.unwrap();
    reopened.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(reopened.provider.requests(), 0);
    assert_eq!(reopened.store.stored.lock().unwrap().claims, 1);
}

#[tokio::test]
async fn automatic_names_default_off_and_can_be_enabled_explicitly() {
    let store = MemoryStore::new(turn("Fix the cache"));
    let provider = Script::new(vec![Step::text("{\"name\":\"Cache fix\"}")]);
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: "/automatic-name-tests".into(),
        },
    )
    .with_session(store.open(Path::new(PATH)).unwrap());
    agent.set_session_store(Some(store.clone()));
    agent.resume(store.records()).unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(provider.requests(), 0);
    assert_eq!(store.stored.lock().unwrap().claims, 0);
    agent.set_automatic_names(true);
    agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(provider.requests(), 1);
}

#[tokio::test]
async fn invalid_explicit_startup_effort_is_a_notice_before_any_claim_or_stream() {
    let mut fixture = fixture(turn("Fix the cache"), vec![]);
    fixture
        .agent
        .set_startup_effort("invalid".into(), true)
        .unwrap();
    let history = fixture.agent.items().to_vec();
    let (tx, rx) = crate::event::channel();

    fixture.agent.auto_name_if_due(&tx).await.unwrap();

    assert_eq!(fixture.provider.requests(), 0);
    assert_eq!(fixture.provider.main_requests.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.agent.items(), history);
    assert_eq!(fixture.agent.effort(), Some("invalid"));
    let stored = fixture.store.stored.lock().unwrap();
    assert_eq!(stored.claims, 0);
    assert_eq!(stored.attempted, 0);
    assert_eq!(stored.name, None);
    let events = drain(rx);
    assert!(events.iter().any(|event| matches!(event,
        Event::Notice { source, message }
            if source == "automatic_name"
                && message.contains("effort `invalid` is not available")
    )));
    assert_no_conversation_events(&events);
}

#[tokio::test]
async fn invalid_saved_startup_effort_falls_back_before_claiming_and_naming() {
    let mut fixture = fixture(
        turn("Fix the cache"),
        vec![Step::text("{\"name\":\"Cache fix\"}")],
    );
    fixture
        .agent
        .set_startup_effort("invalid".into(), false)
        .unwrap();
    let history = fixture.agent.items().to_vec();
    let (tx, rx) = crate::event::channel();

    fixture.agent.auto_name_if_due(&tx).await.unwrap();

    assert_eq!(fixture.provider.requests(), 1);
    assert_eq!(fixture.provider.main_requests.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.provider.seen.lock().unwrap()[0].effort, None);
    assert_eq!(fixture.agent.effort(), None);
    assert_eq!(fixture.agent.items(), history);
    let stored = fixture.store.stored.lock().unwrap();
    assert_eq!(stored.claims, 1);
    assert_eq!(stored.attempted, 1);
    assert_eq!(stored.name.as_deref(), Some("Cache fix"));
    let events = drain(rx);
    assert!(events.iter().any(|event| matches!(event,
        Event::Notice { source, message }
            if source == "startup"
                && message.contains("saved effort `invalid` is not available")
                && message.contains("using the model default")
    )));
    assert_no_conversation_events(&events);
}

#[tokio::test]
async fn unfinished_or_newly_queued_human_work_prevents_maintenance() {
    let (tx, _rx) = crate::event::channel();
    let mut unfinished = fixture(
        vec![SessionRecord::Item(Item::user("Not answered yet"))],
        vec![],
    );
    unfinished.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(unfinished.provider.requests(), 0);
    assert_eq!(unfinished.store.stored.lock().unwrap().claims, 0);

    let mut queued = fixture(turn("A completed task"), vec![]);
    queued.agent.inbox().push_user("New work takes priority");
    queued.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(queued.provider.requests(), 0);
    assert_eq!(queued.store.stored.lock().unwrap().claims, 0);
}

#[tokio::test]
async fn opted_out_sessionless_unsupported_and_empty_sessions_make_no_request() {
    let (tx, _rx) = crate::event::channel();
    for kind in [
        "opted-out",
        "sessionless",
        "unsupported",
        "empty",
        "no-store",
    ] {
        let mut store = MemoryStore::new(if kind == "empty" {
            vec![]
        } else {
            turn("Fix a real bug")
        });
        if kind == "unsupported" {
            Arc::get_mut(&mut store).unwrap().supported = false;
        }
        let mut fixture = attach(store, Script::new(vec![]));
        match kind {
            "opted-out" => fixture.agent.set_automatic_names(false),
            "sessionless" => {
                fixture.agent.take_session().unwrap();
            }
            "no-store" => fixture.agent.set_session_store(None),
            _ => {}
        }
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.provider.requests(), 0, "{kind}");
        assert_eq!(
            fixture.provider.main_requests.load(Ordering::SeqCst),
            0,
            "{kind}"
        );
        let stored = fixture.store.stored.lock().unwrap();
        assert_eq!(stored.claims, 0, "{kind}");
        assert_eq!(stored.creates, 0, "{kind}");
    }
}

#[tokio::test]
async fn empty_deferred_journals_are_never_created_by_automatic_maintenance() {
    let store = MemoryStore::new(vec![]);
    let provider = Script::new(vec![]);
    let mut fixture = attach(store.clone(), provider);
    let (writer, view) = crate::session_store::deferred(store.clone(), PATH.into(), meta());
    fixture.agent.take_session().unwrap();
    fixture.agent = fixture.agent.with_session(Box::new(writer));
    fixture.agent.set_session_store(Some(view));
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 0);
    assert_eq!(store.stored.lock().unwrap().creates, 0);
}

#[tokio::test]
async fn inherited_fork_human_inputs_are_excluded_from_the_attempt_cursor() {
    let inherited: Vec<_> = ["Source request", "Source follow-up", "Source finish"]
        .into_iter()
        .flat_map(turn)
        .collect();
    let mut store = MemoryStore::new(inherited.clone());
    Arc::get_mut(&mut store).unwrap().context_start = inherited.len();
    let provider = Script::new(vec![Step::text("{\"name\":\"Fork-only investigation\"}")]);
    let mut fixture = attach(store.clone(), provider.clone());
    fixture
        .agent
        .install_session(
            inherited.clone(),
            Some(store.open(Path::new(PATH)).unwrap()),
            provider,
            "name-model".into(),
            None,
            inherited.len(),
        )
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 0);
    append(&mut fixture, turn("Investigate the fork's new task"));
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 1);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
    // The excerpt still states the inherited task the fork continues.
    let seen = fixture.provider.seen.lock().unwrap();
    let Item::Message { text, .. } = &seen[0].items[0] else {
        panic!("naming request was not a message");
    };
    assert!(
        text.contains("Human (message 1 of 4):\nSource request"),
        "{text}"
    );
    assert!(
        text.contains("Human (message 4 of 4):\nInvestigate the fork's new task"),
        "{text}"
    );
}

#[tokio::test]
async fn naming_uses_the_least_advertised_effort() {
    let mut fixture = fixture(
        turn("Repair the cache eviction race"),
        vec![Step::text("{\"name\":\"Cache eviction race\"}")],
    );
    *fixture.provider.efforts.lock().unwrap() = vec!["low".into(), "high".into(), "max".into()];
    fixture.agent.set_effort(Some("max".into())).unwrap();
    let (tx, _rx) = crate::event::channel();
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(
        fixture.provider.seen.lock().unwrap()[0].effort.as_deref(),
        Some("low")
    );
    // The session's own effort is untouched.
    assert_eq!(fixture.agent.effort(), Some("max"));
}

#[tokio::test]
async fn malformed_or_tool_calling_names_are_nonfatal_and_never_execute_or_enter_history() {
    for items in [
        vec![Item::assistant("An unstructured title")],
        vec![Item::assistant("{}")],
        vec![Item::assistant("```json\n{\"name\":\"Fenced title\"}\n```")],
        vec![Item::assistant(
            serde_json::json!({"name": "猫".repeat(81)}).to_string(),
        )],
        vec![Item::assistant(r#"{"name":"cache\u0000fix"}"#)],
        vec![Item::assistant("{\"name\":\"x\",\"extra\":true}")],
        vec![Item::assistant("{\"name\":\"   \"}")],
        vec![Item::assistant("{\"name\":12}")],
        vec![Item::ToolCall {
            id: "unexpected-name-tool".into(),
            name: "trap".into(),
            args: "{}".into(),
            opaque: None,
        }],
    ] {
        let mut fixture = fixture(
            turn("Investigate the cache"),
            vec![Step {
                reply: Reply::Items(items),
                gate: None,
            }],
        );
        let history = fixture.agent.items().to_vec();
        let (tx, rx) = crate::event::channel();
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.agent.items(), history);
        assert_eq!(fixture.tool_runs.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.store.metadata(Path::new(PATH)).unwrap().name, None);
        assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
        assert_eq!(fixture.provider.requests(), 1);
        let events = drain(rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Notice { .. }))
        );
        assert_no_conversation_events(&events);
    }
}

#[tokio::test]
async fn late_results_cannot_replace_a_manual_rename_or_a_manual_clear() {
    for manual_name in [Some("My manually pinned name"), None] {
        let gate = Arc::new(CallGate::default());
        let mut fixture = fixture(
            turn("Repair the cache race"),
            vec![Step::held(
                "{\"name\":\"Late automatic name\"}",
                gate.clone(),
            )],
        );
        let history = fixture.agent.items().to_vec();
        let (tx, rx) = crate::event::channel();
        let mut naming = Box::pin(fixture.agent.auto_name_if_due(&tx));
        tokio::select! {
            _ = gate.entered.notified() => {},
            result = &mut naming => panic!("naming did not wait for provider: {result:?}"),
        }
        assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
        assert_eq!(fixture.store.stored.lock().unwrap().revision, 0);
        fixture
            .store
            .rename(Path::new(PATH), 0, manual_name)
            .unwrap();
        gate.release.notify_one();
        naming.await.unwrap();
        let info = fixture.store.metadata(Path::new(PATH)).unwrap();
        assert_eq!(info.name.as_deref(), manual_name);
        assert_eq!(info.revision, 1);
        assert_eq!(fixture.agent.items(), history);
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.provider.requests(), 1);
        let events = drain(rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::SessionNameChanged { .. }))
        );
        assert_no_conversation_events(&events);
    }
}

#[tokio::test]
async fn held_manual_generation_cannot_replace_a_later_manual_rename_or_clear() {
    for manual_name in [Some("New manual name"), None] {
        let gate = Arc::new(CallGate::default());
        let mut fixture = fixture(
            turn("Repair the cache race"),
            vec![Step::held(
                "{\"name\":\"Stale generated name\"}",
                gate.clone(),
            )],
        );
        let history = fixture.agent.items().to_vec();
        let (tx, rx) = crate::event::channel();
        let mut naming = Box::pin(fixture.agent.generate_name(&tx));
        tokio::select! {
            _ = gate.entered.notified() => {},
            result = &mut naming => panic!("manual generation did not wait for provider: {result:?}"),
        }
        fixture
            .store
            .rename(Path::new(PATH), 0, manual_name)
            .unwrap();
        gate.release.notify_one();
        let error = naming
            .await
            .expect_err("stale generated name overwrote the manual edit");
        assert!(
            format!("{error:#}").contains("stale manual revision"),
            "{error:#}"
        );
        let info = fixture.store.metadata(Path::new(PATH)).unwrap();
        assert_eq!(info.name.as_deref(), manual_name);
        assert_eq!(info.revision, 1);
        assert_eq!(fixture.agent.items(), history);
        assert_eq!(fixture.provider.requests(), 1);
        assert_eq!(fixture.provider.main_requests.load(Ordering::SeqCst), 0);
        let events = drain(rx);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Event::SessionNameChanged { .. }))
        );
        assert_no_conversation_events(&events);
    }
}

#[tokio::test]
async fn successful_and_measurably_failed_naming_keep_auxiliary_usage_and_diagnostics() {
    for reply in [
        Reply::Items(vec![Item::assistant("{\"name\":\"Cache fix\"}")]),
        Reply::Failure,
    ] {
        let succeeds = matches!(reply, Reply::Items(_));
        let mut records = turn("Fix the cache");
        records.push(SessionRecord::Usage(
            Usage {
                input: 101,
                output: 7,
                ..Usage::default()
            }
            .into(),
        ));
        let mut fixture = fixture(records, vec![Step { reply, gate: None }]);
        let history = fixture.agent.items().to_vec();
        let (tx, rx) = crate::event::channel();
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.agent.items(), history);
        assert_eq!(fixture.agent.cost().steps, 2);
        assert_eq!(fixture.agent.cost().input(), 101 + naming_usage().input);
        assert_eq!(fixture.agent.cost().output, 7 + naming_usage().output);
        assert_eq!(fixture.agent.last_input_tokens(), Some(101));
        let records = fixture.store.records();
        assert_eq!(records, fixture.agent.records());
        assert_eq!(records.iter().filter(|record| matches!(record, SessionRecord::AuxiliaryUsage(sample) if sample.usage == naming_usage())).count(), 1);
        let calls: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                SessionRecord::Auxiliary(call) => Some(call),
                _ => None,
            })
            .collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].purpose, "session_name");
        assert_eq!(calls[0].model, "name-model");
        // The diagnostic records the one-message naming request, not the history.
        assert_eq!(calls[0].request.items, 1);
        assert_eq!(
            matches!(calls[0].outcome, AuxiliaryOutcome::Completed { .. }),
            succeeds
        );
        let events = drain(rx);
        assert_eq!(events.iter().filter(|event| matches!(event, Event::AuxiliaryUsage { usage, .. } if *usage == naming_usage())).count(), 1);
        assert_no_conversation_events(&events);
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(
            fixture.provider.requests(),
            1,
            "failed call retried without a human turn"
        );
    }
}

#[tokio::test]
async fn cancellation_preserves_the_claim_and_auxiliary_diagnostic_without_a_new_turn() {
    let gate = Arc::new(CallGate::default());
    let mut fixture = fixture(
        turn("Fix the cache"),
        vec![Step::held("{\"name\":\"Never completed\"}", gate.clone())],
    );
    let history = fixture.agent.items().to_vec();
    let (tx, rx) = crate::event::channel();
    let mut naming = Box::pin(fixture.agent.auto_name_if_due(&tx));
    tokio::select! {
        _ = gate.entered.notified() => {},
        result = &mut naming => panic!("naming did not wait for provider: {result:?}"),
    }
    drop(naming);
    fixture.agent.interrupt("automatic name preempted").unwrap();
    assert_eq!(fixture.agent.items(), history);
    assert_eq!(fixture.store.stored.lock().unwrap().attempted, 1);
    assert_eq!(fixture.store.metadata(Path::new(PATH)).unwrap().name, None);
    assert!(fixture.store.records().iter().any(|record| matches!(
        record,
        SessionRecord::Auxiliary(call) if matches!(&call.outcome, AuxiliaryOutcome::Failed { error } if error.contains("cancel"))
    )));
    fixture.agent.auto_name_if_due(&tx).await.unwrap();
    assert_eq!(fixture.provider.requests(), 1);
    assert_no_conversation_events(&drain(rx));
}

/// The naming input does not grow with the session: a long conversation full of
/// tool traffic, long pastes and a compaction costs what a short one does, and
/// only the human's first and latest words reach the model.
#[tokio::test]
async fn naming_input_is_bounded_whatever_the_session_length() {
    fn session(turns: usize) -> Vec<SessionRecord> {
        let mut records = Vec::new();
        for n in 0..turns {
            if n == turns / 2 {
                // Compaction replaces the model's context, not the journal's
                // original human inputs.
                records.push(SessionRecord::Compacted(vec![Item::user_from(
                    "COMPACTION-SUMMARY".repeat(1_000),
                    Some(MessageOrigin::Compaction),
                )]));
            }
            records.push(SessionRecord::Item(Item::user(format!(
                "task-{n}-head {} task-{n}-tail",
                "pasted log line\n".repeat(2_000)
            ))));
            records.push(SessionRecord::Item(Item::assistant(format!(
                "preamble-{n} {}",
                "x".repeat(5_000)
            ))));
            records.push(SessionRecord::Item(Item::ToolCall {
                id: format!("call-{n}"),
                name: "bash".into(),
                args: "{}".into(),
                opaque: None,
            }));
            records.push(SessionRecord::Item(Item::ToolResult {
                id: format!("call-{n}"),
                output: format!("TOOL-OUTPUT {}", "y".repeat(50_000)),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            }));
            records.push(SessionRecord::Item(Item::Message {
                role: Role::User,
                text: format!("RUNTIME-NOTICE-{n}"),
                origin: Some(MessageOrigin::Runtime),
                opaque: None,
            }));
            records.push(SessionRecord::Item(Item::assistant(format!(
                "final-{n} {} final-{n}-end",
                "z".repeat(5_000)
            ))));
        }
        records
    }
    let mut sizes = Vec::new();
    for turns in [12, 120] {
        let mut fixture = fixture(session(turns), vec![Step::text("{\"name\":null}")]);
        let (tx, _rx) = crate::event::channel();
        fixture.agent.auto_name_if_due(&tx).await.unwrap();
        assert_eq!(fixture.provider.requests(), 1);
        let seen = fixture.provider.seen.lock().unwrap();
        let [Item::Message { text, .. }] = &seen[0].items[..] else {
            panic!("naming sent more than one item");
        };
        assert!(seen[0].tools.is_empty());
        assert_eq!(seen[0].system, super::NAMING_SYSTEM);
        // First and the three latest human messages, head and tail, in order.
        let last = turns - 1;
        let mut at = 0;
        for needle in [
            "Human (message 1 of".to_owned(),
            "task-0-head".into(),
            "task-0-tail".into(),
            "final-0-end".into(),
            format!("[{} human message(s) omitted]", turns - 4),
            format!("task-{}-head", last - 2),
            format!("task-{last}-head"),
            format!("task-{last}-tail"),
            format!("final-{last}-end"),
        ] {
            let found = text[at..]
                .find(&needle)
                .unwrap_or_else(|| panic!("{needle} missing or out of order"));
            at += found + needle.len();
        }
        for absent in [
            "task-1-head".to_owned(),
            format!("task-{}-head", last - 3),
            "TOOL-OUTPUT".into(),
            "RUNTIME-NOTICE".into(),
            "COMPACTION-SUMMARY".into(),
            "preamble-".into(),
        ] {
            assert!(
                !text.contains(&absent),
                "{absent} reached the naming request"
            );
        }
        sizes.push(text.chars().count());
    }
    // Only the message numbers gain digits.
    assert!(
        sizes[1] - sizes[0] < 20,
        "naming input grew with the session: {sizes:?}"
    );
    assert!(
        sizes[1] < 10_000 + 1_500,
        "naming input is not bounded: {sizes:?}"
    );
}

#[test]
fn excerpt_keeps_short_sessions_whole_and_has_nothing_without_human_input() {
    let records = |texts: &[&str]| -> Vec<SessionRecord> {
        texts.iter().flat_map(|text| turn(text)).collect()
    };
    assert_eq!(super::naming_excerpt(&[]), None);
    assert_eq!(
        super::naming_excerpt(&[SessionRecord::Item(Item::assistant("unprompted"))]),
        None
    );
    let four = super::naming_excerpt(&records(&["one", "two", "three", "four"])).unwrap();
    assert!(!four.contains("omitted"), "{four}");
    for n in ["one", "two", "three", "four"] {
        assert!(four.contains(&format!("\n{n}\n")), "{four}");
    }
    let five = super::naming_excerpt(&records(&["one", "two", "three", "four", "five"])).unwrap();
    assert!(five.contains("[1 human message(s) omitted]"), "{five}");
    assert!(!five.contains("\ntwo\n"), "{five}");
    // A human message without a reply yet has no assistant line.
    let open = super::naming_excerpt(&[SessionRecord::Item(Item::user("pending"))]).unwrap();
    assert_eq!(
        open,
        "<conversation>\nHuman (message 1 of 1):\npending\n</conversation>"
    );
}

#[test]
fn excerpt_pairs_each_human_input_with_the_last_reply_before_the_next() {
    let excerpt = super::naming_excerpt(&[
        SessionRecord::Item(Item::user("first task")),
        SessionRecord::Item(Item::assistant("preamble")),
        SessionRecord::Item(Item::assistant("   ")),
        SessionRecord::Item(Item::assistant("first final")),
        SessionRecord::Item(Item::user_from("agent note", Some(MessageOrigin::Agent))),
        SessionRecord::Item(Item::assistant("after the note")),
        SessionRecord::Item(Item::user("second task")),
    ])
    .unwrap();
    assert_eq!(
        excerpt,
        "<conversation>\nHuman (message 1 of 2):\nfirst task\n\nAssistant:\nafter the note\n\n\
         Human (message 2 of 2):\nsecond task\n</conversation>"
    );
}

#[test]
fn clipping_keeps_head_and_tail_by_characters() {
    assert_eq!(super::clip("  short  ", 10), "short");
    assert_eq!(super::clip("abcdefghi", 9), "abcdefghi");
    assert_eq!(super::clip("abcdefghij", 9), "abcdef […] hij");
    assert_eq!(super::clip("abcde fghij", 9), "abcde […] hij");
    let clipped = super::clip(&"調".repeat(3_000), 1_500);
    assert_eq!(clipped.chars().filter(|c| *c == '調').count(), 1_500);
    assert!(clipped.contains(" […] "));
}
