use super::*;
use crate::plugin::{PluginRecord, SessionCx, SessionPlugin};
use crate::snapshot::SessionSnapshot;
use futures_util::FutureExt;
use std::sync::Barrier;
use tokio::sync::Notify;

fn same_publication(left: &SessionSnapshot, right: &SessionSnapshot) {
    assert_eq!(left.records, right.records);
    assert_eq!(left.settings, right.settings);
    assert_eq!(left.cwd, right.cwd);
    assert_eq!(left.session_path, right.session_path);
    assert_eq!(left.generation, right.generation);
    assert_eq!(left.incarnation, right.incarnation);
    assert_eq!(left.publication, right.publication);
}

struct HeldProvider {
    script: Arc<Script>,
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl Provider for HeldProvider {
    fn name(&self) -> &str {
        "held"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let _ = tx.send(Event::TextDelta("unfinished answer".into()));
        let _ = tx.send(Event::ReasoningDelta("unfinished reasoning".into()));
        self.entered.notify_one();
        self.release.notified().await;
        self.script.stream(req, tx).await
    }
}

#[tokio::test]
async fn capture_during_generation_excludes_deltas_and_pending_input() {
    let provider = Arc::new(HeldProvider {
        script: Script::new(vec![
            vec![Item::assistant("finished")],
            vec![Item::assistant("next")],
        ]),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let mut source = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx { cwd: "/tmp".into() },
    );
    let handle = source.snapshots();
    let inbox = source.inbox();
    let initial = handle.capture().unwrap();
    assert_eq!(initial.record_count(), 0);
    assert_eq!(initial.session_path, None);
    let (tx, mut rx) = crate::event::channel();
    let mut run = Box::pin(source.run("accepted question", &tx));
    tokio::select! {
        _ = provider.entered.notified() => {},
        result = &mut run => panic!("source completed before release: {result:?}"),
    }
    let mut text_seen = false;
    let mut reasoning_seen = false;
    while !text_seen || !reasoning_seen {
        tokio::select! {
            event = rx.recv() => match event.unwrap() {
                Event::TextDelta(_) => text_seen = true,
                Event::ReasoningDelta(_) => reasoning_seen = true,
                _ => {},
            },
            result = &mut run => panic!("source completed before deltas: {result:?}"),
        }
    }
    inbox.push_user("still queued");
    inbox.push_action(Action::Effort(Some("high".into())));
    let captured = handle.capture().unwrap();
    assert_eq!(
        *captured.records,
        [
            SessionRecord::Durable(crate::durable::Fact::TurnStarted),
            SessionRecord::Item(Item::user("accepted question"))
        ]
    );
    assert_eq!(captured.settings.effort, None);
    assert!(captured.publication > initial.publication);
    // Cancelling is deliberately not needed for capture. Release both requests;
    // queued input becomes history only after the first response is accepted.
    provider.release.notify_one();
    tokio::select! {
        _ = provider.entered.notified() => {},
        result = &mut run => panic!("source completed before second release: {result:?}"),
    }
    provider.release.notify_one();
    run.await.unwrap();
    assert!(handle.capture().unwrap().records.len() > captured.records.len());
    assert_eq!(
        *captured.records,
        [
            SessionRecord::Durable(crate::durable::Fact::TurnStarted),
            SessionRecord::Item(Item::user("accepted question"))
        ]
    );
}

struct HeldTool(Arc<Notify>);

#[async_trait]
impl Tool for HeldTool {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        self.0.notified().await;
        ToolOut::ok("completed tool")
    }
}

#[tokio::test]
async fn capture_during_a_foreground_tool_keeps_the_unanswered_call() {
    let script = Script::new(vec![
        vec![call("held-call", "held-tool", "{}")],
        vec![Item::assistant("finished")],
    ]);
    let release = Arc::new(Notify::new());
    let tools = Registry::new();
    tools
        .register(
            Arc::new(HeldTool(release.clone())),
            ToolDef {
                name: "held-tool".into(),
                description: "held tool".into(),
                parameters: serde_json::json!({"type": "object", "properties": {}}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
                doc: None,
            },
        )
        .unwrap();
    let mut source = Agent::new(script, tools, ToolCtx { cwd: "/tmp".into() });
    let handle = source.snapshots();
    let (tx, _rx) = crate::event::channel();
    let mut run = Box::pin(source.run("question", &tx));
    assert!(run.as_mut().now_or_never().is_none());
    let captured = handle.capture().unwrap();
    assert!(captured.records.iter().any(|record| matches!(record,
        SessionRecord::Item(Item::ToolCall { id, .. }) if id == "held-call"
    )));
    assert!(
        !captured
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Item(Item::ToolResult { .. })))
    );
    release.notify_one();
    run.await.unwrap();
    assert!(
        handle
            .capture()
            .unwrap()
            .records
            .iter()
            .any(|record| matches!(record,
                SessionRecord::Item(Item::ToolResult { id, .. }) if id == "held-call"
            ))
    );
    assert!(
        !captured
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Item(Item::ToolResult { .. })))
    );
}

#[tokio::test]
async fn capture_during_compaction_keeps_the_previous_committed_history() {
    let release = Arc::new(Notify::new());
    let mut source = agent(Script::new(vec![]))
        .with_plugin("compaction", |host| {
            host.compactor(ControlledCompactor(release.clone()))
        })
        .unwrap();
    source.seed_history(vec![
        Item::user("old"),
        Item::assistant("old answer"),
        Item::user("latest"),
        Item::assistant("latest answer"),
    ]);
    let handle = source.snapshots();
    let before = handle.capture().unwrap();
    let (tx, _rx) = crate::event::channel();
    let mut compact = Box::pin(source.compact(&tx));
    assert!(compact.as_mut().now_or_never().is_none());
    same_publication(&before, &handle.capture().unwrap());
    release.notify_one();
    compact.await.unwrap();
    let after = handle.capture().unwrap();
    assert!(matches!(
        after.records.last(),
        Some(SessionRecord::Compacted(_))
    ));
    assert!(after.publication > before.publication);
    assert!(
        !before
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Compacted(_)))
    );
}

struct Writer {
    path: PathBuf,
    gate: Option<(Arc<Barrier>, Arc<Barrier>)>,
    fail: bool,
    post_commit: bool,
    renamed_path: Option<PathBuf>,
}

impl Writer {
    fn new(path: &str) -> Self {
        Self {
            path: path.into(),
            gate: None,
            fail: false,
            post_commit: false,
            renamed_path: None,
        }
    }
}

impl SessionWriter for Writer {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
        if let Some((entered, release)) = &self.gate {
            entered.wait();
            release.wait();
        }
        if self.fail {
            bail!("rejected append");
        }
        if let Some(path) = self.renamed_path.take() {
            self.path = path;
        }
        if self.post_commit {
            return Err(PostCommitError("fixture index failure".into()).into());
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

struct HeldHandler {
    entered: Arc<Barrier>,
    release: Arc<Barrier>,
}

impl SessionPlugin for HeldHandler {
    fn on_record(&mut self, record: &SessionRecord, _: &mut SessionCx<'_>) -> Result<()> {
        if matches!(record, SessionRecord::Plugin(_)) {
            self.entered.wait();
            self.release.wait();
        }
        Ok(())
    }
}

#[test]
fn capture_excludes_an_uncommitted_or_half_applied_group() {
    let write_entered = Arc::new(Barrier::new(2));
    let write_release = Arc::new(Barrier::new(2));
    let apply_entered = Arc::new(Barrier::new(2));
    let apply_release = Arc::new(Barrier::new(2));
    let handler_entered = apply_entered.clone();
    let handler_release = apply_release.clone();
    let mut writer = Writer::new("/unsaved");
    writer.gate = Some((write_entered.clone(), write_release.clone()));
    let mut source = agent(Script::new(vec![]))
        .with_session(Box::new(writer))
        .with_plugin("held", |host| {
            host.on_record(move || HeldHandler {
                entered: handler_entered.clone(),
                release: handler_release.clone(),
            })
        })
        .unwrap();
    let handle = source.snapshots();
    let before = handle.capture().unwrap();
    let expected = vec![
        SessionRecord::Item(Item::user("group start")),
        SessionRecord::Plugin(PluginRecord::new("held", 1, serde_json::json!({}))),
        SessionRecord::Item(Item::assistant("group end")),
    ];
    let group = expected.clone();
    let worker = std::thread::spawn(move || {
        let (tx, _rx) = crate::event::channel();
        commit_records(&mut source.session, &mut source.plugins, &group, &tx).unwrap();
        source
    });
    write_entered.wait();
    same_publication(&before, &handle.capture().unwrap());
    write_release.wait();
    // The first record is now applied, but the group still is not published.
    apply_entered.wait();
    same_publication(&before, &handle.capture().unwrap());
    apply_release.wait();
    let source = worker.join().unwrap();
    let after = handle.capture().unwrap();
    assert_eq!(*after.records, expected);
    assert_eq!(after.publication, before.publication + 1);
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.incarnation, before.incarnation);
    drop(source);
    assert_eq!(before.record_count(), 0);
    same_publication(&after, &handle.capture().unwrap());
}

#[test]
fn rejected_append_and_callback_leave_the_publication_unchanged() {
    struct Reject;
    impl SessionPlugin for Reject {
        fn on_record(&mut self, record: &SessionRecord, _: &mut SessionCx<'_>) -> Result<()> {
            if matches!(record, SessionRecord::Plugin(_)) {
                bail!("rejected callback");
            }
            Ok(())
        }
    }
    for callback_failure in [false, true] {
        let mut writer = Writer::new("/fixture");
        writer.fail = !callback_failure;
        let mut source = agent(Script::new(vec![]))
            .with_session(Box::new(writer))
            .with_plugin("reject", |host| host.on_record(|| Reject))
            .unwrap();
        let handle = source.snapshots();
        let before = handle.capture().unwrap();
        let group = [
            SessionRecord::Item(Item::user("not fully accepted")),
            SessionRecord::Plugin(PluginRecord::new("reject", 1, serde_json::json!({}))),
        ];
        let (tx, _rx) = crate::event::channel();
        assert!(commit_records(&mut source.session, &mut source.plugins, &group, &tx).is_err());
        same_publication(&before, &handle.capture().unwrap());
        // Idle metadata changes remain possible after poisoning. They cannot
        // turn the failed private group into a committed publication.
        source.switch_model("after-failure").unwrap();
        let changed = handle.capture().unwrap();
        assert_eq!(changed.settings.model, "after-failure");
        assert_eq!(changed.records, before.records);
        assert_eq!(changed.incarnation, before.incarnation);
        assert_eq!(changed.publication, before.publication + 1);
    }
}

#[test]
fn post_commit_catalog_failure_still_publishes_the_accepted_group() {
    let mut writer = Writer::new("/fixture");
    writer.post_commit = true;
    let mut source = agent(Script::new(vec![])).with_session(Box::new(writer));
    let handle = source.snapshots();
    let before = handle.capture().unwrap();
    let group = [SessionRecord::Item(Item::user("accepted"))];
    let (tx, _rx) = crate::event::channel();
    commit_records(&mut source.session, &mut source.plugins, &group, &tx).unwrap();
    let after = handle.capture().unwrap();
    assert_eq!(after.records.as_slice(), group);
    assert_eq!(after.publication, before.publication + 1);
}

#[test]
fn a_writer_canonicalized_on_append_publishes_its_path_with_the_group() {
    for post_commit in [false, true] {
        let mut writer = Writer::new("/deferred");
        writer.renamed_path = Some("/canonical".into());
        writer.post_commit = post_commit;
        let mut source = agent(Script::new(vec![])).with_session(Box::new(writer));
        let handle = source.snapshots();
        let before = handle.capture().unwrap();
        let group = [SessionRecord::Item(Item::user("accepted"))];
        let (tx, _rx) = crate::event::channel();
        commit_records(&mut source.session, &mut source.plugins, &group, &tx).unwrap();
        let after = handle.capture().unwrap();
        assert_eq!(after.session_path, Some("/canonical".into()));
        assert_eq!(after.records.as_slice(), group);
        assert_eq!(after.publication, before.publication + 1);
        assert_eq!(before.session_path, Some("/deferred".into()));
        assert_eq!(before.record_count(), 0);
    }
}

#[test]
fn installing_a_session_publishes_writer_identity_and_settings_together() {
    let mut source = agent(Script::new(vec![]))
        .with_model("old-model")
        .with_session(Box::new(Writer::new("/old")));
    source
        .resume(vec![SessionRecord::Item(Item::user("old history"))])
        .unwrap();
    let handle = source.snapshots();
    let before = handle.capture().unwrap();
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let mut writer = Writer::new("/new");
    writer.gate = Some((entered.clone(), release.clone()));
    let provider = Arc::new(HeldProvider {
        script: Script::new(vec![]),
        entered: Notify::new(),
        release: Notify::new(),
    });
    let worker = std::thread::spawn(move || {
        source
            .install_session(
                vec![
                    SessionRecord::Item(Item::user("new history")),
                    SessionRecord::Item(call("unanswered", "ping", "{}")),
                ],
                Some(Box::new(writer)),
                provider,
                "new-model".into(),
                Some("high".into()),
                0,
            )
            .unwrap();
        source
    });
    entered.wait();
    same_publication(&before, &handle.capture().unwrap());
    release.wait();
    let source = worker.join().unwrap();
    let after = handle.capture().unwrap();
    assert_eq!(after.session_path, Some("/new".into()));
    assert_eq!(
        after.settings.provider,
        ProviderId::default_instance("held")
    );
    assert_eq!(after.settings.model, "new-model");
    assert_eq!(after.settings.effort.as_deref(), Some("high"));
    assert_eq!(after.generation, before.generation + 1);
    assert_ne!(after.incarnation, before.incarnation);
    assert_eq!(after.publication, before.publication + 1);
    assert!(matches!(
        after.records.last(),
        Some(SessionRecord::Item(Item::ToolResult { .. }))
    ));
    assert_eq!(before.session_path, Some("/old".into()));
    assert_eq!(
        *before.records,
        [SessionRecord::Item(Item::user("old history"))]
    );
    drop(source);
    assert_eq!(before.settings.model, "old-model");
    assert_eq!(before.record_count(), 1);
}

#[tokio::test]
async fn metadata_only_changes_advance_without_copying_records_or_pending_settings() {
    let mut source = agent(Script::new(vec![]));
    let handle = source.snapshots();
    let before = handle.capture().unwrap();
    source.inbox().push_action(Action::Select {
        provider: ProviderId::default_instance("pending"),
        model: "pending-model".into(),
        effort: Some("pending".into()),
    });
    same_publication(&before, &handle.capture().unwrap());
    source.switch_model("effective-model").unwrap();
    source.set_effort(Some("high".into())).unwrap();
    let settings = handle.capture().unwrap();
    assert_eq!(settings.settings.model, "effective-model");
    assert_eq!(settings.settings.effort.as_deref(), Some("high"));
    assert!(Arc::ptr_eq(&before.records, &settings.records));
    assert_eq!(settings.publication, before.publication + 2);
    let cwd = tempfile::tempdir().unwrap();
    let (tx, _rx) = crate::event::channel();
    source.change_directory(cwd.path(), &tx).await.unwrap();
    let directory = handle.capture().unwrap();
    assert_eq!(directory.cwd, cwd.path());
    assert_eq!(directory.publication, settings.publication + 1);
    assert!(Arc::ptr_eq(&directory.records, &before.records));
    assert_ne!(directory.cwd, before.cwd);
    assert_eq!(directory.generation, before.generation);
    assert_eq!(directory.incarnation, before.incarnation);
}

#[test]
fn replayed_historical_usage_can_be_invalidated_without_losing_accounting() {
    let mut destination = agent(Script::new(vec![]));
    destination
        .resume(vec![SessionRecord::Usage(
            Usage {
                input: 100,
                output: 10,
                ..Usage::default()
            }
            .into(),
        )])
        .unwrap();
    let cost = destination.cost();
    assert_eq!(destination.state.last_input_tokens(), Some(100));
    destination.invalidate_context_measurement();
    assert_eq!(destination.state.last_input_tokens(), None);
    let preserved = destination.cost();
    assert_eq!(preserved.steps, cost.steps);
    assert_eq!(preserved.fresh_input, cost.fresh_input);
    assert_eq!(preserved.cached_input, cost.cached_input);
    assert_eq!(preserved.cache_write, cost.cache_write);
    assert_eq!(preserved.output, cost.output);
    assert_eq!(preserved.context, cost.context);
    assert_eq!(destination.records().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_commit_card_survives_resume() {
    let dir = tempfile::tempdir().unwrap();
    // No repository: git cannot describe it, so the summary line stands alone.
    let command = "git() { echo '[main 1a2b3c4] Kept across resume'; }; git commit";
    let spec: crate::mock::Script = serde_json::from_value(serde_json::json!({"steps": [
        {"calls": [{"id": "b", "name": "bash", "args": serde_json::json!({ "command": command }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let ctx = || ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    let mut agent = Agent::new(
        Arc::new(crate::mock::Mock::new(spec)),
        crate::tools::builtin(),
        ctx(),
    );
    let (tx, _rx) = crate::event::channel();
    agent.run("commit", &tx).await.unwrap();
    let commits = |items: &[Item]| {
        items
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    presentation: Some(crate::tool::ToolPresentation::Command(command)),
                    ..
                } => Some(
                    command
                        .commits
                        .iter()
                        .map(|c| c.subject.clone())
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    };
    assert_eq!(commits(agent.items()), ["Kept across resume"]);
    let empty: crate::mock::Script =
        serde_json::from_value(serde_json::json!({"steps": []})).unwrap();
    let mut resumed = Agent::new(
        Arc::new(crate::mock::Mock::new(empty)),
        crate::tools::builtin(),
        ctx(),
    );
    // As a journal gives them back: items and traces through their codecs,
    // which keep no presentation of a result.
    fn stored<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
    }
    let records = agent
        .records()
        .iter()
        .map(|record| match record {
            SessionRecord::Item(item) => SessionRecord::Item(stored(item)),
            SessionRecord::Execution(trace) => SessionRecord::Execution(stored(trace)),
            other => other.clone(),
        })
        .collect();
    resumed.resume(records).unwrap();
    assert_eq!(commits(resumed.items()), ["Kept across resume"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_push_line_survives_resume() {
    let dir = tempfile::tempdir().unwrap();
    let setup = "export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null && git init -q --bare remote.git && \
                 git init -q -b main repo && git -C repo remote add origin ../remote.git && \
                 git -C repo -c user.name=Ada -c user.email=a@b commit -q --allow-empty -m First";
    let push = "git -C repo push -q -u origin main";
    let spec: crate::mock::Script = serde_json::from_value(serde_json::json!({"steps": [
        {"calls": [{"id": "s", "name": "bash", "args": serde_json::json!({ "command": setup }).to_string()}]},
        {"calls": [{"id": "p", "name": "bash", "args": serde_json::json!({ "command": push }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let ctx = || ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    let mut agent = Agent::new(
        Arc::new(crate::mock::Mock::new(spec)),
        crate::tools::builtin(),
        ctx(),
    );
    let (tx, _rx) = crate::event::channel();
    agent.run("push", &tx).await.unwrap();
    // The push's call made no commit: only its push keeps its presentation.
    let pushed = |items: &[Item]| {
        items
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id,
                    presentation: Some(crate::tool::ToolPresentation::Command(command)),
                    ..
                } if id == "p" => Some(
                    command
                        .pushes
                        .iter()
                        .map(|p| format!("{}/{} {}", p.remote, p.branch, p.commits.len()))
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            })
            .unwrap_or_default()
    };
    assert_eq!(pushed(agent.items()), ["origin/main 1"]);
    let empty: crate::mock::Script =
        serde_json::from_value(serde_json::json!({"steps": []})).unwrap();
    let mut resumed = Agent::new(
        Arc::new(crate::mock::Mock::new(empty)),
        crate::tools::builtin(),
        ctx(),
    );
    fn stored<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
    }
    let records = agent
        .records()
        .iter()
        .map(|record| match record {
            SessionRecord::Item(item) => SessionRecord::Item(stored(item)),
            SessionRecord::Execution(trace) => SessionRecord::Execution(stored(trace)),
            other => other.clone(),
        })
        .collect();
    resumed.resume(records).unwrap();
    assert_eq!(pushed(resumed.items()), ["origin/main 1"]);
}

#[cfg(unix)]
#[tokio::test]
async fn a_test_run_survives_resume() {
    let dir = tempfile::tempdir().unwrap();
    let command = "cargo() { echo 'test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.20s'; }; cargo test";
    let spec: crate::mock::Script = serde_json::from_value(serde_json::json!({"steps": [
        {"calls": [{"id": "t", "name": "bash", "args": serde_json::json!({ "command": command }).to_string()}]},
        {"text": "done"}
    ]}))
    .unwrap();
    let ctx = || ToolCtx {
        cwd: dir.path().to_path_buf(),
    };
    let mut agent = Agent::new(
        Arc::new(crate::mock::Mock::new(spec)),
        crate::tools::builtin(),
        ctx(),
    );
    let (tx, _rx) = crate::event::channel();
    agent.run("test", &tx).await.unwrap();
    let passed = |items: &[Item]| {
        items.iter().find_map(|item| match item {
            Item::ToolResult {
                presentation: Some(crate::tool::ToolPresentation::Command(command)),
                ..
            } => command.tests.as_ref().map(|report| report.passed),
            _ => None,
        })
    };
    assert_eq!(passed(agent.items()), Some(3));
    fn stored<T: serde::Serialize + serde::de::DeserializeOwned>(value: &T) -> T {
        serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
    }
    let records = agent
        .records()
        .iter()
        .map(|record| match record {
            SessionRecord::Item(item) => SessionRecord::Item(stored(item)),
            SessionRecord::Execution(trace) => SessionRecord::Execution(stored(trace)),
            other => other.clone(),
        })
        .collect();
    let empty: crate::mock::Script =
        serde_json::from_value(serde_json::json!({"steps": []})).unwrap();
    let mut resumed = Agent::new(
        Arc::new(crate::mock::Mock::new(empty)),
        crate::tools::builtin(),
        ctx(),
    );
    resumed.resume(records).unwrap();
    assert_eq!(passed(resumed.items()), Some(3));
}
