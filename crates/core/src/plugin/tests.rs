use super::*;
use crate::event::{self, EventTx};
use crate::provider::{Provider, ProviderId, Request, Response};
use crate::session::{PostCommitError, SessionWriter};
use crate::{Agent, Usage};
use anyhow::Context as _;
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

mod diagnostics;

struct Context {
    owner: String,
    values: Vec<String>,
}
impl SessionPlugin for Context {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        assert_eq!(cx.log().last(), Some(record));
        assert_eq!(cx.position(), cx.log().len());
        if let SessionRecord::Plugin(record) = record
            && record.plugin == self.owner
        {
            self.values
                .push(record.payload.as_str().context("expected text")?.into());
        }
        if !self.values.is_empty() {
            cx.set_user_context([(String::from("same-key"), self.values.join("\n"))])?;
        }
        Ok(())
    }
}
fn install(host: &mut PluginHost) -> Result<()> {
    let owner = host.namespace().to_owned();
    host.on_record(move || Context {
        owner: owner.clone(),
        values: Vec::new(),
    })
}
fn fact(owner: &str, text: &str) -> SessionRecord {
    SessionRecord::Plugin(PluginRecord::new(owner, 1, serde_json::json!(text)))
}

#[tokio::test]
async fn owned_tool_forks_keep_fact_ownership_and_immediate_policy() {
    /// Counts its calls, and keeps the names of the agents it was forked for.
    struct Facts(AtomicUsize, Arc<std::sync::Mutex<Vec<String>>>);
    #[async_trait]
    impl Tool for Facts {
        fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
            self.1.lock().unwrap().push(agent.to_string());
            Some(Arc::new(Self(AtomicUsize::new(0), self.1.clone())))
        }
        async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
            let mut done = Done::ok(self.0.fetch_add(1, Ordering::SeqCst).to_string());
            done.records
                .push(PluginRecord::new("fixture", 1, serde_json::json!("value")));
            ToolOut::Done(done)
        }
    }
    let ctx = ToolCtx { cwd: "/tmp".into() };
    for immediate in [false, true] {
        let forked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tool = OwnedTool {
            owner: "fixture".into(),
            inner: Arc::new(Facts(AtomicUsize::new(0), forked.clone())),
            immediate,
            reject_machine_arg: false,
        };
        let child = tool
            .fork_for_agent("child")
            .expect("owned tool forwards forks");
        assert_eq!(*forked.lock().unwrap(), ["child"], "the name is passed on");
        assert!(
            child.supports_nested(),
            "fact settlement is owned by the nested host"
        );
        for executor in [&tool as &dyn Tool, child.as_ref()] {
            let ToolOut::Done(done) = executor.run(serde_json::json!({}), &ctx).await else {
                panic!("facts are immediate");
            };
            assert_eq!(done.is_error, !immediate);
            if immediate {
                assert_eq!(done.text, "0");
                assert_eq!(done.records_owner.as_deref(), Some("fixture"));
            }
        }
    }
    let shared = OwnedTool {
        owner: "fixture".into(),
        inner: Arc::new(crate::tools::Read::default()),
        immediate: false,
        reject_machine_arg: false,
    };
    assert!(shared.fork_for_agent("child").is_none());
}

fn snapshot_metadata(generation: u64) -> SnapshotMetadata {
    SnapshotMetadata {
        settings: crate::action::Settings {
            provider: ProviderId::default_instance("fixture"),
            model: "model".into(),
            effort: None,
        },
        cwd: "/tmp".into(),
        session_path: None,
        generation,
    }
}

#[test]
fn owner_scoped_context_replays_without_duplicates_and_text_cannot_activate_it() {
    let mut runtime = PluginRuntime::default();
    let registry = Registry::new();
    for owner in ["one", "two"] {
        let mut host = PluginHost::new(owner).unwrap();
        install(&mut host).unwrap();
        runtime.install(&mut host, &registry).unwrap();
    }
    runtime
        .apply(SessionRecord::Item(Item::user(
            r#"{"type":"plugin","plugin":"one","payload":"not a fact"}"#,
        )))
        .unwrap();
    assert_eq!(runtime.materialize().unwrap(), runtime.history);
    runtime.apply(fact("one", "first context")).unwrap();
    runtime.apply(fact("two", "second context")).unwrap();
    let replacement = vec![Item::user("summary"), Item::user("latest human input")];
    runtime
        .apply(SessionRecord::Compacted(replacement.clone()))
        .unwrap();
    assert_eq!(
        runtime.materialize().unwrap(),
        vec![
            replacement[0].clone(),
            Item::user("first context"),
            Item::user("second context"),
            replacement[1].clone()
        ]
    );
    let replayed = runtime.replay(runtime.records.to_vec()).unwrap();
    assert_eq!(
        runtime.materialize().unwrap(),
        replayed.materialize().unwrap()
    );
    assert!(
        runtime
            .replay(Vec::new())
            .unwrap()
            .materialize()
            .unwrap()
            .is_empty()
    );
    assert!(
        runtime
            .preflight(&[fact("missing", "not installed")])
            .is_err()
    );
    assert!(
        runtime
            .preflight(&[SessionRecord::Plugin(PluginRecord::new(
                "one",
                1,
                serde_json::json!({"invalid":true})
            ))])
            .is_err()
    );
    assert_eq!(
        runtime.materialize().unwrap(),
        replayed.materialize().unwrap()
    );
}

#[derive(Default)]
struct Offline(AtomicUsize);
#[async_trait]
impl Provider for Offline {
    fn name(&self) -> &str {
        "offline"
    }
    fn default_model(&self) -> &str {
        "offline"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Response {
            items: vec![Item::assistant("answer")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}
struct Writer {
    records: Arc<Mutex<Vec<SessionRecord>>>,
    calls: Arc<AtomicUsize>,
    fail: bool,
    metadata_failure: bool,
}
impl SessionWriter for Writer {
    fn path(&self) -> &Path {
        Path::new("unused")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ensure!(!self.fail, "uncertain disk write");
        self.records.lock().unwrap().extend_from_slice(records);
        if self.metadata_failure {
            return Err(PostCommitError("test metadata failure".into()).into());
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}
#[tokio::test]
async fn append_failure_stops_before_projection_or_model_and_is_not_retried() {
    let provider = Arc::new(Offline::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let writer = Writer {
        records: Arc::new(Mutex::new(Vec::new())),
        calls: calls.clone(),
        fail: true,
        metadata_failure: false,
    };
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(writer));
    let (tx, _) = event::channel();
    assert!(agent.run("first", &tx).await.is_err());
    assert!(agent.items().is_empty());
    assert!(agent.records().is_empty());
    assert!(agent.run("second", &tx).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn post_commit_metadata_failure_does_not_lose_or_duplicate_the_committed_facts() {
    let records = Arc::new(Mutex::new(Vec::new()));
    let writer = Writer {
        records: records.clone(),
        calls: Arc::new(AtomicUsize::new(0)),
        fail: false,
        metadata_failure: true,
    };
    let mut agent = Agent::new(
        Arc::new(Offline::default()),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(writer));
    let (tx, _) = event::channel();
    agent.run("first", &tx).await.unwrap();
    assert_eq!(agent.records(), records.lock().unwrap().as_slice());
    assert_eq!(
        agent.items(),
        &[Item::user("first"), Item::assistant("answer")]
    );
    assert_eq!(agent.cost().steps, 1);
}

#[tokio::test]
async fn a_committed_callback_failure_poisoning_is_not_an_ordinary_tool_retry() {
    struct Bad;
    impl SessionPlugin for Bad {
        fn on_record(&mut self, _: &SessionRecord, _: &mut SessionCx<'_>) -> Result<()> {
            bail!("projection failed")
        }
    }
    let provider = Arc::new(Offline::default());
    let records = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let writer = Writer {
        records: records.clone(),
        calls: calls.clone(),
        fail: false,
        metadata_failure: false,
    };
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("bad", |host| host.on_record(|| Bad))
    .unwrap()
    .with_session(Box::new(writer));
    let (tx, _) = event::channel();
    assert!(agent.run("first", &tx).await.is_err());
    // The input and the fact that its turn started, in one batch.
    assert_eq!(records.lock().unwrap().len(), 2);
    assert!(agent.context_items().is_err());
    assert!(agent.run("second", &tx).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.0.load(Ordering::SeqCst), 0);
}

#[test]
fn auxiliary_accounting_replays_without_replacing_the_main_context_measurement() {
    let mut agent = Agent::new(
        Arc::new(Offline::default()),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    agent
        .resume(vec![
            SessionRecord::Usage(
                Usage {
                    input: 100,
                    ..Usage::default()
                }
                .into(),
            ),
            SessionRecord::AuxiliaryUsage(
                Usage {
                    input: 1000,
                    ..Usage::default()
                }
                .into(),
            ),
        ])
        .unwrap();
    assert_eq!(agent.cost().steps, 2);
    assert_eq!(agent.cost().context, 100);
}

#[tokio::test]
async fn every_middleware_leaf_sees_generated_context_and_accounts_its_own_usage() {
    use crate::interceptor::{InterceptorCx, ModelCall, ModelNext};
    struct Retry;
    #[async_trait]
    impl ModelInterceptor for Retry {
        async fn intercept(
            &mut self,
            mut call: ModelCall,
            next: &mut dyn ModelNext,
            _: &mut dyn InterceptorCx,
        ) -> Result<Response> {
            let first = ModelCall {
                provider: call.provider.clone(),
                model: call.model.clone(),
                model_info: call.model_info,
                effort: call.effort.clone(),
                system: call.system.clone(),
                history: call.history.clone(),
                tools: call.tools.clone(),
            };
            next.run(first).await?;
            call.history = vec![Item::user("checkpoint"), Item::user("latest human input")];
            next.run(call).await
        }
    }
    #[derive(Default)]
    struct Checking(Mutex<Vec<Vec<Item>>>);
    #[async_trait]
    impl Provider for Checking {
        fn name(&self) -> &str {
            "offline"
        }
        fn default_model(&self) -> &str {
            "offline"
        }
        async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
            let mut requests = self.0.lock().unwrap();
            requests.push(request.items.to_vec());
            Ok(Response {
                items: vec![Item::assistant("answer")],
                usage: Usage {
                    input: 10 * requests.len() as u64,
                    output: 1,
                    ..Default::default()
                },
                ttft: None,
            })
        }
    }
    let provider = Arc::new(Checking::default());
    let mut agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("context", install)
    .unwrap()
    .with_plugin("retry", |host| {
        host.model_interceptor(Retry);
        Ok(())
    })
    .unwrap();
    agent
        .resume(vec![
            SessionRecord::Item(Item::user("old")),
            SessionRecord::Item(Item::assistant("old answer")),
            fact("context", "retained instructions"),
        ])
        .unwrap();
    let (tx, mut rx) = event::channel();
    agent.run("latest human input", &tx).await.unwrap();
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in &*requests {
        assert_eq!(
            request
                .iter()
                .filter(|item| **item == Item::user("retained instructions"))
                .count(),
            1
        );
        assert_eq!(request.last(), Some(&Item::user("latest human input")));
    }
    assert_eq!(
        requests[1],
        [
            Item::user("checkpoint"),
            Item::user("retained instructions"),
            Item::user("latest human input")
        ]
    );
    assert_eq!(agent.cost().steps, 2);
    assert_eq!(agent.cost().context, 20);
    assert_eq!(agent.cost().output, 2);
    assert!(
        agent
            .records()
            .iter()
            .position(|r| matches!(r, SessionRecord::Usage(_)))
            .unwrap()
            < agent
                .records()
                .iter()
                .position(|r| matches!(r, SessionRecord::Compacted(_)))
                .unwrap()
    );
    let mut samples = 0;
    while let Ok(event) = rx.try_recv() {
        samples += usize::from(matches!(event, crate::Event::Usage { .. }));
    }
    assert_eq!(samples, 2);
    let raw = agent.records().to_vec();
    let context = agent.context_items().unwrap();
    agent.resume(raw).unwrap();
    assert_eq!(agent.context_items().unwrap(), context);
    assert_eq!(agent.cost().steps, 2);
    assert_eq!(agent.cost().context, 20);
}

#[tokio::test]
async fn middleware_rejecting_a_completed_answer_does_not_erase_measured_work() {
    struct Reject;
    #[async_trait]
    impl ModelInterceptor for Reject {
        async fn intercept(
            &mut self,
            call: crate::interceptor::ModelCall,
            next: &mut dyn crate::interceptor::ModelNext,
            _: &mut dyn crate::interceptor::InterceptorCx,
        ) -> Result<Response> {
            next.run(call).await?;
            bail!("response rejected by middleware")
        }
    }
    let mut agent = Agent::new(
        Arc::new(Offline::default()),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("reject", |host| {
        host.model_interceptor(Reject);
        Ok(())
    })
    .unwrap();
    let (tx, _) = event::channel();
    assert!(
        agent
            .run("question", &tx)
            .await
            .unwrap_err()
            .to_string()
            .contains("response rejected")
    );
    assert_eq!(agent.cost().steps, 1);
    assert_eq!(agent.items(), [Item::user("question")]);
    assert_eq!(
        agent
            .records()
            .iter()
            .filter(|r| matches!(r, SessionRecord::Usage(_)))
            .count(),
        1
    );
}

#[test]
fn status_projection_is_published_only_on_acceptance_and_clears_on_session_switch() {
    struct Badge;
    impl SessionPlugin for Badge {
        fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
            if let SessionRecord::Plugin(record) = record {
                let text = record.payload.as_str().unwrap();
                cx.set_status((text != "clear").then(|| PluginStatus {
                    label: "fixture".into(),
                    description: text.into(),
                    state: PluginStatusState::Working,
                }))?;
            }
            Ok(())
        }
    }
    let mut runtime = PluginRuntime::default();
    let mut host = PluginHost::new("badge").unwrap();
    host.on_record(|| Badge).unwrap();
    runtime.install(&mut host, &Registry::new()).unwrap();
    let commands = runtime.commands.clone();
    runtime.apply(fact("badge", "accepted")).unwrap();
    assert!(
        commands.statuses().is_empty(),
        "unpublished callback output leaked"
    );
    runtime.publish(None);
    let accepted = commands.statuses();
    assert_eq!(accepted[0].description, "accepted");
    runtime.preflight(&[fact("badge", "preview")]).unwrap();
    assert_eq!(commands.statuses(), accepted, "admission preflight leaked");
    runtime.apply(fact("badge", "clear")).unwrap();
    runtime.publish(None);
    assert!(commands.statuses().is_empty());
    let replayed = runtime.replay(vec![fact("badge", "saved")]).unwrap();
    assert!(commands.statuses().is_empty(), "uninstalled replay leaked");
    replayed.publish(Some(snapshot_metadata(1)));
    assert_eq!(commands.statuses()[0].description, "saved");
    replayed
        .replay(Vec::new())
        .unwrap()
        .publish(Some(snapshot_metadata(2)));
    assert!(
        commands.statuses().is_empty(),
        "prior session status leaked"
    );
}

/// What one handler saw: the log length and, where it looked, the history.
type Seen = Arc<Mutex<Vec<(usize, Option<Vec<Item>>)>>>;

struct Witness {
    every: usize,
    seen: Seen,
}
impl SessionPlugin for Witness {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        assert_eq!(cx.log().last(), Some(record));
        let history = cx
            .position()
            .is_multiple_of(self.every)
            .then(|| cx.history().to_vec());
        self.seen.lock().unwrap().push((cx.position(), history));
        Ok(())
    }
}

fn witnessed(every: usize) -> (PluginRuntime, Seen) {
    let seen = Seen::default();
    let mut runtime = PluginRuntime::default();
    let mut host = PluginHost::new("witness").unwrap();
    let shared = seen.clone();
    host.on_record(move || Witness {
        every,
        seen: shared.clone(),
    })
    .unwrap();
    runtime.install(&mut host, &Registry::new()).unwrap();
    (runtime, seen)
}

fn witnessed_log() -> Vec<SessionRecord> {
    let mut log = Vec::new();
    for turn in 0..4 {
        log.push(SessionRecord::Item(Item::user(format!("ask {turn}"))));
        log.push(SessionRecord::Usage(Usage::default().into()));
        log.push(SessionRecord::Item(Item::assistant(format!(
            "answer {turn}"
        ))));
        log.push(fact("witness", "noted"));
        if turn % 2 == 1 {
            log.push(SessionRecord::Compacted(vec![
                Item::user(format!("summary {turn}")),
                Item::user(format!("ask {turn}")),
            ]));
        }
    }
    log
}

#[test]
fn replay_shows_each_record_the_history_and_log_that_applying_it_did() {
    // Every record, and only some: replay builds history only when asked, and
    // must build the same one from wherever it last stopped.
    for every in [1, 3, 7] {
        let (mut live, seen) = witnessed(every);
        for record in witnessed_log() {
            live.apply(record).unwrap();
        }
        let applied = std::mem::take(&mut *seen.lock().unwrap());
        let replayed = live.replay(witnessed_log()).unwrap();
        assert_eq!(*seen.lock().unwrap(), applied, "every {every}");
        assert_eq!(replayed.history, live.history);
        assert_eq!(replayed.records, live.records);
        assert_eq!(replayed.materialize().unwrap(), live.materialize().unwrap());
    }
}

#[test]
fn published_logs_are_shared_until_the_runtime_appends_and_then_extended() {
    let (mut runtime, _) = witnessed(1);
    let commands = runtime.commands.clone();
    let published = || commands.session.read().unwrap().log.clone();
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    runtime.publish(None);
    assert!(
        Arc::ptr_eq(&published(), &runtime.records),
        "copied on publication"
    );

    let held = published();
    runtime
        .apply(SessionRecord::Item(Item::user("two")))
        .unwrap();
    assert_eq!(held.len(), 1, "an append changed a published log");
    assert_eq!(published().len(), 1, "an append was published early");
    runtime.publish(None);
    assert_eq!(*published(), *runtime.records);
    assert_eq!(held.len(), 1);

    let replayed = runtime.replay(runtime.records.to_vec()).unwrap();
    replayed.publish(Some(snapshot_metadata(1)));
    assert!(Arc::ptr_eq(&published(), &replayed.records));
}

#[test]
fn preflight_leaves_the_committed_log_as_it_was_whether_or_not_it_admits() {
    let (mut runtime, _) = witnessed(1);
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    runtime.publish(None);
    let published = runtime.commands.session.read().unwrap().log.clone();
    let before = runtime.records.to_vec();
    runtime.preflight(&[fact("witness", "proposed")]).unwrap();
    assert_eq!(*runtime.records, before);
    assert!(runtime.preflight(&[fact("missing", "proposed")]).is_err());
    assert_eq!(*runtime.records, before);
    assert_eq!(*published, before, "preflight changed a published log");
    runtime.ensure_ready().unwrap();
}

#[test]
fn retained_capture_publishes_the_prepared_arc_without_copying_under_the_lock() {
    let (mut runtime, _) = witnessed(1);
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    runtime.publish(Some(snapshot_metadata(0)));
    let handle = runtime.commands.snapshots();
    let captured = handle.capture().unwrap();
    assert!(Arc::ptr_eq(&captured.records, &runtime.records));
    runtime
        .apply(SessionRecord::Item(Item::user("two")))
        .unwrap();
    runtime.publish(None);
    let after = handle.capture().unwrap();
    assert!(
        Arc::ptr_eq(&after.records, &runtime.records),
        "publication copied a retained log"
    );
    assert_eq!(captured.record_count(), 1);
    assert_eq!(after.record_count(), 2);
    assert_eq!(after.publication, captured.publication + 1);
    assert_eq!(after.incarnation, captured.incarnation);
}

#[test]
fn unretained_publications_extend_the_second_log_without_a_whole_log_copy() {
    let (mut runtime, _) = witnessed(1);
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    owned(&mut runtime.records).reserve(16);
    runtime.publish(Some(snapshot_metadata(0)));
    let published = Arc::as_ptr(&runtime.commands.session.read().unwrap().log);
    for text in ["two", "three", "four"] {
        runtime
            .apply(SessionRecord::Item(Item::user(text)))
            .unwrap();
        runtime.publish(None);
        let session = runtime.commands.session.read().unwrap();
        assert_eq!(
            Arc::as_ptr(&session.log),
            published,
            "publication replaced an unretained log with capacity"
        );
        assert!(!Arc::ptr_eq(&session.log, &runtime.records));
        assert_eq!(session.log, runtime.records);
    }
}

#[test]
fn a_publication_without_capacity_shares_the_prepared_log_instead_of_reallocating() {
    let (mut runtime, _) = witnessed(1);
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    runtime.publish(Some(snapshot_metadata(0)));
    runtime.commands.session.write().unwrap().log = Arc::new(runtime.records.to_vec());
    runtime
        .apply(SessionRecord::Item(Item::user("two")))
        .unwrap();
    runtime.publish(None);
    let captured = runtime.commands.snapshots().capture().unwrap();
    assert!(Arc::ptr_eq(&captured.records, &runtime.records));
}

#[test]
fn admission_preview_does_not_advance_a_capture() {
    let (mut runtime, _) = witnessed(1);
    runtime
        .apply(SessionRecord::Item(Item::user("one")))
        .unwrap();
    runtime.publish(Some(snapshot_metadata(0)));
    let handle = runtime.commands.snapshots();
    let captured = handle.capture().unwrap();
    runtime.preflight(&[fact("witness", "preview")]).unwrap();
    assert!(runtime.preflight(&[fact("missing", "rejected")]).is_err());
    let after = handle.capture().unwrap();
    assert!(Arc::ptr_eq(&captured.records, &after.records));
    assert_eq!(after.publication, captured.publication);
    assert_eq!(after.record_count(), 1);
}

#[test]
fn a_command_is_recognized_without_running_it() {
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    let mut runtime = PluginRuntime::default();
    let mut host = PluginHost::new("probe").unwrap();
    host.command("ping", move |_: &str, _: &[SessionRecord]| {
        counted.fetch_add(1, Ordering::SeqCst);
        Ok(CommandOutput::default())
    })
    .unwrap();
    runtime.install(&mut host, &Registry::new()).unwrap();
    let commands = runtime.commands.clone();
    assert!(commands.is_command(":ping"));
    assert!(commands.is_command(":ping  with arguments"));
    assert!(commands.is_command(": ping"), "as prepare reads it");
    for message in ["ping", ":pong", ":ping\nand more", "", ":"] {
        assert!(!commands.is_command(message), "{message:?}");
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0, "recognizing ran it");
    assert!(commands.prepare(":ping").unwrap().is_some());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

/// Renders each fact at `width` bytes, as a release that rewords its context does.
struct Reworded {
    width: usize,
    facts: BTreeSet<String>,
}
impl SessionPlugin for Reworded {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        if let SessionRecord::Plugin(record) = record {
            let key = record.payload.as_str().context("expected text")?;
            if let Some(key) = key.strip_prefix('-') {
                self.facts.remove(key);
            } else {
                self.facts.insert(key.into());
            }
        }
        cx.set_user_context(
            self.facts
                .iter()
                .map(|key| (key.clone(), "x".repeat(self.width))),
        )
    }
}

#[test]
fn a_saved_session_over_the_context_budget_reopens_and_can_only_shrink() {
    let runtime = |width| {
        let mut runtime = PluginRuntime::default();
        let mut host = PluginHost::new("reworded").unwrap();
        host.on_record(move || Reworded {
            width,
            facts: BTreeSet::new(),
        })
        .unwrap();
        runtime.install(&mut host, &Registry::new()).unwrap();
        runtime
    };
    let half = MAX_CONTEXT_BYTES / 2;
    let mut saved = runtime(half);
    for name in ["one", "two"] {
        saved.apply(fact("reworded", name)).unwrap();
    }
    let records = saved.records.to_vec();

    let mut resumed = runtime(half + 1).replay(records).unwrap();
    let grow = [fact("reworded", "three")];
    let error = resumed.preflight(&grow).unwrap_err();
    assert!(error.to_string().contains("context exceeds"));
    resumed
        .preflight(&[SessionRecord::Compacted(vec![Item::user("summary")])])
        .unwrap();
    resumed
        .apply(SessionRecord::Compacted(vec![Item::user("summary")]))
        .unwrap();
    resumed.apply(fact("reworded", "-one")).unwrap();
    assert_eq!(resumed.contexts.len(), 1);
}
