use super::*;
use bruh_core::event::{self, EventTx};
use bruh_core::execution::{Coordinator, Host};
use bruh_core::managed::Managed;
use bruh_core::provider::{Provider, ProviderId, Request, Response};
use bruh_core::session::{Meta, SessionWriter};
use bruh_core::session_store::SessionStore;
use bruh_core::tool::{ExposurePolicy, Registry};
use bruh_core::{Agent, Item, Usage};
use std::sync::Mutex;

#[derive(Default)]
struct Script {
    requests: Mutex<Vec<Vec<Item>>>,
    tools: Mutex<Vec<Vec<String>>>,
    steps: Mutex<std::collections::VecDeque<Vec<Item>>>,
}
#[async_trait]
impl Provider for Script {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "fixture"
    }
    async fn context_window(&self, _: &str) -> Option<u64> {
        Some(100)
    }
    async fn stream(&self, req: Request<'_>, _: &EventTx) -> Result<Response> {
        self.requests.lock().unwrap().push(req.items.to_vec());
        self.tools
            .lock()
            .unwrap()
            .push(req.tools.iter().map(|tool| tool.name.clone()).collect());
        Ok(Response {
            items: self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![Item::assistant("done")]),
            usage: Usage {
                input: 90,
                ..Default::default()
            },
            ttft: None,
        })
    }
}

struct Summary;
#[async_trait]
impl bruh_core::Compactor for Summary {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn bruh_core::interceptor::InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        assert!(
            !history
                .iter()
                .any(|item| text(item).contains("SECRET SKILL BODY")),
            "compactor received generated context"
        );
        let at = history
            .iter()
            .rposition(|item| {
                matches!(
                    item,
                    Item::Message {
                        role: bruh_core::Role::User,
                        ..
                    }
                )
            })
            .unwrap_or(history.len());
        if at == 0 {
            return Ok(None);
        }
        let mut items = vec![Item::user("summary")];
        items.extend_from_slice(&history[at..]);
        Ok(Some(items))
    }
}

fn text(item: &Item) -> &str {
    match item {
        Item::Message { text, .. } => text,
        _ => "",
    }
}
fn document(root: &Path, dir: &str, name: &str, flags: &str, body: &str) -> PathBuf {
    let path = root.join(dir).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Renamed into place whole: a live watcher must never see a half-written
    // document, which would list a skill that has no name yet.
    let staging = path.with_extension("tmp");
    std::fs::write(
        &staging,
        format!("---\nname: {name}\ndescription: Helps test the plugin.\n{flags}---\n{body}"),
    )
    .unwrap();
    std::fs::rename(staging, &path).unwrap();
    path
}
fn catalog(root: &Path) -> Catalog {
    Catalog::discover(&Config {
        cwd: root.into(),
        home: None,
        project: false,
        extra_roots: vec![root.into()],
    })
}
fn agent(provider: Arc<Script>, catalog: Catalog) -> Agent {
    agent_with_registry(provider, catalog, Registry::new())
}
fn agent_with_registry(provider: Arc<Script>, catalog: Catalog, registry: Registry) -> Agent {
    Agent::new(
        provider,
        registry,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_plugin("skills", |host| install(host, catalog))
    .unwrap()
    .with_plugin("compaction", |host| host.compactor(Summary))
    .unwrap()
}
type Commits = Arc<Mutex<Vec<Vec<SessionRecord>>>>;

struct RecordingWriter(Commits);
impl SessionWriter for RecordingWriter {
    fn path(&self) -> &Path {
        Path::new("recording.jsonl")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.lock().unwrap().push(records.to_vec());
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

struct SkillScript {
    commits: Option<Commits>,
}
#[async_trait]
impl Coordinator for SkillScript {
    async fn execute(
        &self,
        args: serde_json::Value,
        host: Arc<dyn Host>,
    ) -> std::result::Result<serde_json::Value, String> {
        assert!(
            host.operations()
                .iter()
                .any(|operation| operation.name == "skills")
        );
        let mut results = Vec::new();
        for call in args["calls"].as_array().unwrap() {
            results.push(host.call("skills", call.clone()).await?);
            if call["action"] == "load"
                && let Some(commits) = &self.commits
            {
                assert!(
                    commits.lock().unwrap().iter().any(|group| group
                        .iter()
                        .any(|record| matches!(record, SessionRecord::Plugin(_)))),
                    "nested load returned before its facts were committed"
                );
            }
        }
        if args["fail"] == true {
            return Err("script failed after skills call".into());
        }
        Ok(json!(results))
    }
}
#[async_trait]
impl Tool for SkillScript {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        panic!("script bypassed its invocation host")
    }
}
fn nested_agent(provider: Arc<Script>, catalog: Catalog, commits: Option<Commits>) -> Agent {
    let registry = Registry::new();
    registry
        .register(
            Arc::new(SkillScript { commits }),
            ToolDef {
                name: "script".into(),
                description: "Call skills through an owned execution.".into(),
                parameters: json!({"type":"object","properties":{"calls":{"type":"array","items":{"type":"object"}},"fail":{"type":"boolean"}},"required":["calls"],"additionalProperties":false}),
                asyncness: Async::Never,
                concurrency: Concurrency::Exclusive,
            },
        )
        .unwrap();
    registry.set_exposure_policy(Managed::fixed(ExposurePolicy::DirectOnly(
        ["script", "tasks"].into_iter().map(str::to_owned).collect(),
    )));
    agent_with_registry(provider, catalog, registry)
}
fn script_call(id: &str, calls: serde_json::Value, fail: bool) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: "script".into(),
        args: json!({"calls":calls,"fail":fail}).to_string(),
        opaque: None,
    }
}

fn queue(agent: &Agent, command: &str) {
    agent.inbox().push_plugin(
        agent
            .commands()
            .prepare(command)
            .unwrap()
            .unwrap()
            .input
            .unwrap(),
    );
}

#[tokio::test]
async fn snapshots_survive_auto_manual_repeated_compaction_and_both_store_resumes() {
    for (indexed, nested) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("skills");
        let path = document(
            &root,
            "one",
            "one",
            "",
            "SECRET SKILL BODY\nexact bytes ä\n",
        );
        let store: Box<dyn SessionStore> = if indexed {
            Box::new(bruh_session_store::LocalStore::new(&dir.path().join("store")).unwrap())
        } else {
            Box::new(bruh_session_store::JsonlStore::new(&dir.path().join("store")).unwrap())
        };
        let session_path = dir.path().join("conversation.jsonl");
        let writer = store
            .create(
                &session_path,
                &Meta {
                    provider: ProviderId::default_instance("fixture"),
                    model: "fixture".into(),
                    cwd: dir.path().display().to_string(),
                },
            )
            .unwrap();
        let provider = Arc::new(Script::default());
        let mut a = if nested {
            nested_agent(provider.clone(), catalog(&root), None)
        } else {
            agent(provider.clone(), catalog(&root))
        }
        .with_session(writer);
        let (tx, _) = event::channel();
        a.run("old question", &tx).await.unwrap();
        if nested {
            provider.steps.lock().unwrap().push_back(vec![script_call(
                "nested-load",
                json!([{"action":"load","skill":"one"}]),
                true,
            )]);
            tokio::time::timeout(std::time::Duration::from_secs(5), a.run("test this", &tx))
                .await
                .expect("nested load never settled")
                .unwrap();
        } else {
            queue(&a, ":skill one test this");
            a.run_pending(&tx).await.unwrap();
        }
        a.run("latest question", &tx).await.unwrap();
        a.compact(&tx).await.unwrap();
        a.compact(&tx).await.unwrap();
        let context = a.context_items().unwrap();
        assert_eq!(
            context
                .iter()
                .filter(|i| text(i).contains("SECRET SKILL BODY"))
                .count(),
            1
        );
        assert!(
            a.records()
                .iter()
                .any(|r| matches!(r, SessionRecord::Compacted(_)))
        );
        assert!(
            !a.items()
                .iter()
                .any(|i| text(i).contains("SECRET SKILL BODY"))
        );
        assert_eq!(
            a.commands()
                .prepare(":skills")
                .unwrap()
                .unwrap()
                .message
                .matches("[loaded]")
                .count(),
            1
        );
        let raw = a.records().to_vec();
        drop(a);
        std::fs::remove_file(&path).unwrap();
        let loaded = store.load(&session_path).unwrap();
        assert_eq!(
            loaded.meta.provider,
            ProviderId::default_instance("fixture")
        );
        assert_eq!(loaded.records, raw);
        let resumed_provider = Arc::new(Script::default());
        let mut resumed = if nested {
            nested_agent(resumed_provider.clone(), catalog(&root), None)
        } else {
            agent(resumed_provider.clone(), catalog(&root))
        };
        resumed.resume(loaded.records).unwrap();
        assert_eq!(resumed.context_items().unwrap(), context);
        let view = resumed
            .commands()
            .prepare(":skills")
            .unwrap()
            .unwrap()
            .message;
        assert!(view.contains("Loaded skills (1)"));
        assert!(view.contains("Available skills (0)"));
        assert!(view.contains("not found in your skill folders"));
        resumed.run("continue after resume", &tx).await.unwrap();
        assert_eq!(
            resumed_provider.requests.lock().unwrap()[0]
                .iter()
                .filter(|item| text(item).ends_with("SECRET SKILL BODY\nexact bytes ä\n"))
                .count(),
            1
        );
        assert_eq!(
            resumed
                .records()
                .iter()
                .filter(|record| matches!(record, SessionRecord::Plugin(_)))
                .count(),
            1
        );
        let mut missing = Agent::new(
            provider,
            Registry::new(),
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        assert!(
            missing
                .resume(raw)
                .unwrap_err()
                .to_string()
                .contains("unavailable plugin")
        );
    }
}

#[tokio::test]
async fn model_load_is_atomic_and_context_follows_the_complete_tool_exchange() {
    let root = tempfile::tempdir().unwrap();
    document(root.path(), "one", "one", "", "SECRET SKILL BODY");
    let provider = Arc::new(Script::default());
    provider
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "load".into(),
            name: "skills".into(),
            args: json!({"action":"load","skill":"one"}).to_string(),
            opaque: None,
        }]);
    let discovered = catalog(root.path());
    let expected = discovered.resolve("one", true).unwrap().snapshot.clone();
    let mut a = agent(provider.clone(), discovered);
    let (tx, mut events) = event::channel();
    a.run("use one", &tx).await.unwrap();
    // The call ends once, as committed: accepted, with its load.
    let mut ended = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let bruh_core::Event::ToolEnd {
            id,
            is_error,
            presentation,
            ..
        } = event
            && id == "load"
        {
            ended.push((
                is_error,
                matches!(presentation, Some(ToolPresentation::Skills(_))),
            ));
        }
    }
    assert_eq!(ended, [(false, true)]);
    let records = a.records();
    let at = records
        .iter()
        .position(|r| matches!(r, SessionRecord::Plugin(_)))
        .unwrap();
    // The load is shown as what the conversation retains, and kept with the
    // result: it cannot be rebuilt from the call on resume.
    let [
        SessionRecord::Item(Item::ToolResult {
            is_error: false,
            presentation: Some(ToolPresentation::Skills(shown)),
            ..
        }),
        SessionRecord::Execution(trace),
    ] = &records[at - 2..at]
    else {
        panic!("{:?}", &records[at - 2..at]);
    };
    assert_eq!(
        trace.presentation.as_ref(),
        Some(&ToolPresentation::Skills(shown.clone()))
    );
    // Written as the result's own, never left to a legacy reading.
    assert_eq!(trace.standalone, Some(false));
    let [load] = shown.loads.as_slice() else {
        panic!("{shown:?}")
    };
    assert_eq!(
        (
            load.id.as_str(),
            load.name.as_str(),
            load.description.as_str()
        ),
        (expected.id.as_str(), "one", "Helps test the plugin.")
    );
    assert_eq!(
        (load.directory.as_str(), load.revision.as_str()),
        (expected.directory.as_str(), expected.revision.as_str())
    );
    assert_eq!(
        (load.bytes, load.instructions.as_str()),
        (expected.body.len(), "SECRET SKILL BODY")
    );
    let requests = provider.requests.lock().unwrap();
    let request = &requests[1];
    assert!(bruh_core::encode::encode(request).is_unchanged());
    let result = request
        .iter()
        .position(|i| matches!(i, Item::ToolResult { .. }))
        .unwrap();
    let context = request
        .iter()
        .position(|i| text(i).contains("SECRET SKILL BODY"))
        .unwrap();
    assert!(context > result);
}

#[tokio::test]
async fn script_only_load_commits_its_trace_and_facts_before_outer_failure_and_next_request() {
    let root = tempfile::tempdir().unwrap();
    let body = "SECRET SKILL BODY\nexact bytes ä\n";
    document(root.path(), "one", "one", "", body);
    let discovered = catalog(root.path());
    let expected = discovered.resolve("one", true).unwrap().snapshot.clone();
    let provider = Arc::new(Script::default());
    provider.steps.lock().unwrap().push_back(vec![script_call(
        "nested-load",
        json!([{"action":"list"},{"action":"load","skill":expected.id}]),
        true,
    )]);
    let commits = Arc::new(Mutex::new(Vec::new()));
    let mut a = nested_agent(provider.clone(), discovered, Some(commits.clone()))
        .with_session(Box::new(RecordingWriter(commits.clone())));
    let (tx, _) = event::channel();
    tokio::time::timeout(std::time::Duration::from_secs(5), a.run("use one", &tx))
        .await
        .expect("nested load never settled")
        .unwrap();

    let commits = commits.lock().unwrap();
    assert_eq!(
        commits.iter().flatten().cloned().collect::<Vec<_>>(),
        a.records()
    );
    let groups: Vec<_> = commits
        .iter()
        .filter(|group| {
            group
                .iter()
                .any(|record| matches!(record, SessionRecord::Plugin(_)))
        })
        .collect();
    assert_eq!(groups.len(), 1);
    let [SessionRecord::Execution(trace), SessionRecord::Plugin(fact)] = groups[0].as_slice()
    else {
        panic!("skill fact was not committed atomically with its execution trace");
    };
    assert_eq!(trace.call_id, "nested-load");
    assert_eq!(trace.calls.len(), 2);
    assert!(
        trace
            .calls
            .iter()
            .all(|call| call.name == "skills" && !call.is_error)
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&trace.calls[0].result).unwrap(),
        json!({"skills":[{"id":expected.id,"name":"one","description":"Helps test the plugin."}],"next_offset":null,"total":1})
    );
    assert_eq!(
        trace.calls[1].result,
        json!("Skill one is loaded for this chat.").to_string()
    );
    assert!(!trace.calls.iter().any(|call| call.result.contains(body)));
    assert_eq!(fact.plugin, "skills");
    let SkillEvent::Loaded { snapshot } = serde_json::from_value(fact.payload.clone()).unwrap()
    else {
        panic!("not a load");
    };
    assert_eq!(snapshot, expected);

    let fact_at = a
        .records()
        .iter()
        .position(|record| matches!(record, SessionRecord::Plugin(_)))
        .unwrap();
    let result_at = a
        .records()
        .iter()
        .position(|record| {
            matches!(
                record,
                SessionRecord::Item(Item::ToolResult { id, is_error: true, output, .. })
                    if id == "nested-load" && output.contains("script failed after skills call")
            )
        })
        .unwrap();
    assert!(fact_at < result_at);
    assert!(
        !a.items()
            .iter()
            .any(|item| matches!(item, Item::ToolCall { name, .. } if name == "skills"))
    );
    assert!(!a.items().iter().any(|item| text(item).contains(body)));
    assert!(
        a.commands()
            .prepare(":skills")
            .unwrap()
            .unwrap()
            .message
            .contains("Loaded skills (1)")
    );

    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].iter().any(|item| text(item).contains(body)));
    let next = &requests[1];
    assert!(bruh_core::encode::encode(next).is_unchanged());
    assert_eq!(
        next.iter()
            .filter(|item| text(item).ends_with(body))
            .count(),
        1
    );
    let result = next
        .iter()
        .position(|item| {
            matches!(
                item,
                Item::ToolResult { id, is_error: true, .. } if id == "nested-load"
            )
        })
        .unwrap();
    let context = next
        .iter()
        .position(|item| text(item).ends_with(body))
        .unwrap();
    assert!(context > result);
    assert!(
        provider
            .tools
            .lock()
            .unwrap()
            .iter()
            .all(|tools| tools == &["script", "tasks"])
    );
}

#[tokio::test]
async fn rejected_load_is_data_and_does_not_replace_accepted_context() {
    let root = tempfile::tempdir().unwrap();
    document(root.path(), "one", "one", "", &"a".repeat(40_000));
    document(root.path(), "two", "two", "", &"b".repeat(40_000));
    let provider = Arc::new(Script::default());
    let mut a = agent(provider.clone(), catalog(root.path()));
    let (tx, mut events) = event::channel();
    queue(&a, ":skill one");
    a.run_pending(&tx).await.unwrap();
    provider
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "over".into(),
            name: "skills".into(),
            args: json!({"action":"load","skill":"two"}).to_string(),
            opaque: None,
        }]);
    a.run("load two", &tx).await.unwrap();
    assert_eq!(
        a.records()
            .iter()
            .filter(|r| matches!(r, SessionRecord::Plugin(_)))
            .count(),
        1
    );
    assert!(a.items().iter().any(|i| matches!(i, Item::ToolResult { is_error: true, output, .. } if output.contains("context exceeds"))));
    // Nothing shown live says it was loaded: the call ends once, as the
    // committed refusal, with no load on it, and its authoritative item is
    // that refusal too.
    let mut ended = Vec::new();
    let mut items = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            bruh_core::Event::ToolEnd {
                id,
                output,
                is_error,
                presentation,
                ..
            } if id == "over" => ended.push((
                is_error,
                output.contains("context exceeds"),
                presentation.is_none(),
            )),
            bruh_core::Event::Item(Item::ToolResult {
                id,
                output,
                is_error,
                presentation,
                ..
            }) if id == "over" => items.push((
                is_error,
                output.contains("context exceeds"),
                presentation.is_none(),
            )),
            _ => {}
        }
    }
    assert_eq!(ended, [(true, true, true)]);
    assert_eq!(items, [(true, true, true)]);
    // Nor does the journal keep one for it, so reopening shows none.
    assert!(
        !a.records()
            .iter()
            .any(|r| matches!(r, SessionRecord::Execution(trace) if trace.call_id == "over"))
    );
    let mut reopened = agent(provider.clone(), catalog(root.path()));
    reopened.resume(a.records().to_vec()).unwrap();
    let restored: Vec<_> = reopened
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                id,
                is_error,
                presentation,
                ..
            } if id == "over" => Some((*is_error, presentation.is_none())),
            _ => None,
        })
        .collect();
    assert_eq!(restored, [(true, true)]);
    assert!(
        a.context_items()
            .unwrap()
            .iter()
            .any(|i| text(i).contains(&"a".repeat(40_000)))
    );
}

/// A direct list and a load of an unknown skill load nothing: their results
/// stay plain text, with no card, live or committed.
#[tokio::test]
async fn a_direct_list_or_unknown_skill_has_no_card() {
    let root = tempfile::tempdir().unwrap();
    document(root.path(), "one", "one", "", "SECRET SKILL BODY");
    let provider = Arc::new(Script::default());
    provider.steps.lock().unwrap().push_back(vec![
        Item::ToolCall {
            id: "list".into(),
            name: "skills".into(),
            args: json!({"action":"list"}).to_string(),
            opaque: None,
        },
        Item::ToolCall {
            id: "missing".into(),
            name: "skills".into(),
            args: json!({"action":"load","skill":"nowhere"}).to_string(),
            opaque: None,
        },
    ]);
    let mut a = agent(provider, catalog(root.path()));
    let (tx, mut events) = event::channel();
    a.run("look", &tx).await.unwrap();
    let mut ended = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let bruh_core::Event::ToolEnd {
            id,
            is_error,
            presentation,
            ..
        } = event
        {
            ended.push((id, is_error, presentation.is_none()));
        }
    }
    ended.sort();
    assert_eq!(
        ended,
        [("list".into(), false, true), ("missing".into(), true, true)]
    );
    let committed: Vec<_> = a
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                presentation,
                ..
            } => Some((
                id.as_str(),
                *is_error,
                presentation.is_none(),
                output.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(committed.len(), 2);
    assert!(committed[0].0 == "list" && !committed[0].1 && committed[0].2);
    assert!(committed[0].3.contains("one"), "{}", committed[0].3);
    assert!(committed[1].0 == "missing" && committed[1].1 && committed[1].2);
}

/// A direct load whose result and facts fail to append never ends as a
/// success: its end waits for the commit, which did not happen.
#[tokio::test]
async fn a_failed_append_never_ends_a_load_as_loaded() {
    struct FailingFacts;
    impl SessionWriter for FailingFacts {
        fn path(&self) -> &Path {
            Path::new("failing.jsonl")
        }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if records
                .iter()
                .any(|r| matches!(r, SessionRecord::Plugin(_)))
            {
                anyhow::bail!("the disk is full");
            }
            Ok(())
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let root = tempfile::tempdir().unwrap();
    document(root.path(), "one", "one", "", "SECRET SKILL BODY");
    let provider = Arc::new(Script::default());
    provider
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "load".into(),
            name: "skills".into(),
            args: json!({"action":"load","skill":"one"}).to_string(),
            opaque: None,
        }]);
    let mut a = agent(provider, catalog(root.path())).with_session(Box::new(FailingFacts));
    let (tx, mut events) = event::channel();
    let error = a.run("use one", &tx).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("the disk is full"),
        "{error:#}"
    );
    while let Ok(event) = events.try_recv() {
        if let bruh_core::Event::ToolEnd {
            id,
            is_error,
            presentation,
            ..
        } = &event
        {
            assert!(
                id != "load" || (*is_error && presentation.is_none()),
                "{event:?}"
            );
        }
    }
}

#[tokio::test]
async fn prepared_command_cannot_activate_in_a_different_session() {
    let root = tempfile::tempdir().unwrap();
    document(root.path(), "one", "one", "", "SECRET SKILL BODY");
    let provider = Arc::new(Script::default());
    let mut a = agent(provider.clone(), catalog(root.path()));
    let pending = a
        .commands()
        .prepare(":skill one")
        .unwrap()
        .unwrap()
        .input
        .unwrap();
    a.resume(Vec::new()).unwrap();
    a.inbox().push_plugin(pending);
    let (tx, _) = event::channel();
    assert!(!a.run_pending(&tx).await.unwrap());
    assert!(a.records().is_empty());
    assert!(provider.requests.lock().unwrap().is_empty());
}

#[test]
fn bounded_discovery_respects_trust_duplicates_and_invocation_flags() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join(".bruh/skills");
    document(&project, "one", "duplicate", "", "instructions");
    document(
        &project,
        "two",
        "duplicate",
        "disable-model-invocation: true\n",
        "hidden",
    );
    document(
        &project,
        "invalid",
        "invalid",
        "context: fork\n",
        "unsupported",
    );
    let mut config = Config {
        cwd: dir.path().into(),
        home: None,
        project: false,
        extra_roots: vec![],
    };
    assert!(Catalog::discover(&config).skills.is_empty());
    config.project = true;
    config.extra_roots.push(project.clone());
    let catalog = Catalog::discover(&config);
    assert_eq!(catalog.skills.len(), 2);
    assert!(catalog.resolve("duplicate", false).is_err());
    let hidden = catalog.skills.iter().find(|s| !s.automatic).unwrap();
    assert!(catalog.resolve(&hidden.snapshot.id, true).is_err());
    assert!(catalog.resolve(&hidden.snapshot.id, false).is_ok());
    assert!(catalog.diagnostics.iter().any(|d| d.contains("context")));
}

#[test]
fn claude_skills_are_discovered_by_default_in_home_and_project_ancestors() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("project");
    let nested = repo.join("src/nested");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    document(
        &home.join(".claude/skills"),
        "personal",
        "personal",
        "",
        "personal instructions",
    );
    document(
        &repo.join(".claude/skills"),
        "large",
        "large",
        "",
        &"x".repeat(60_000),
    );
    let plain = repo.join(".claude/skills/perf-grind/SKILL.md");
    std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
    std::fs::write(
        &plain,
        "# Perf Grind\n\nHelp improve query performance.\n\nKeep all instructions.\n",
    )
    .unwrap();
    document(
        &dir.path().join(".claude/skills"),
        "outside",
        "outside",
        "",
        "not this project",
    );
    let catalog = Catalog::discover(&Config {
        cwd: nested,
        home: Some(home),
        project: false,
        extra_roots: vec![],
    });
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    assert_eq!(catalog.skills.len(), 3);
    let plain = catalog.resolve("perf-grind", false).unwrap();
    assert_eq!(plain.description, "Help improve query performance.");
    assert_eq!(
        plain.snapshot.body,
        "# Perf Grind\n\nHelp improve query performance.\n\nKeep all instructions.\n"
    );
    assert_eq!(
        catalog.resolve("large", true).unwrap().snapshot.body.len(),
        60_000
    );
}

#[tokio::test]
async fn unloading_a_deleted_skill_by_name_uses_saved_session_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let path = document(dir.path(), "one", "one", "", "saved instructions");
    let mut a = agent(Arc::new(Script::default()), catalog(dir.path()));
    let (tx, _) = event::channel();
    queue(&a, ":skill one");
    a.run_pending(&tx).await.unwrap();
    let records = a.records().to_vec();
    std::fs::remove_file(path).unwrap();
    let mut resumed = agent(Arc::new(Script::default()), catalog(dir.path()));
    resumed.resume(records).unwrap();
    queue(&resumed, ":skill unload one");
    resumed.run_pending(&tx).await.unwrap();
    assert!(
        !resumed
            .context_items()
            .unwrap()
            .iter()
            .any(|i| text(i).contains("saved instructions"))
    );
    assert!(
        resumed
            .commands()
            .prepare(":skills")
            .unwrap()
            .unwrap()
            .message
            .contains("Loaded skills (0)")
    );
}

#[test]
fn claude_plain_descriptions_with_colons_are_read_without_relaxing_execution_metadata() {
    let root = tempfile::tempdir().unwrap();
    let path = document(root.path(), "colon", "colon", "", "instructions");
    std::fs::write(&path, "---\nname: colon\ndescription: A workflow: test, fix, repeat.\n---\nKeep this body unchanged.\n").unwrap();
    let skill = parse(&path).unwrap();
    assert_eq!(skill.description, "A workflow: test, fix, repeat.");
    assert_eq!(skill.snapshot.body, "Keep this body unchanged.\n");
    std::fs::write(
        &path,
        "---\nname: colon\ndescription: A workflow: test, fix, repeat.\ncontext: fork\n---\nbody",
    )
    .unwrap();
    assert!(
        parse(&path)
            .unwrap_err()
            .to_string()
            .contains("unsupported execution metadata")
    );
}

async fn wait_for_table(
    commands: &bruh_core::plugin::Commands,
    predicate: impl Fn(&CommandTable) -> bool,
) -> CommandTable {
    let mut changes = commands.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        loop {
            let table = commands.prepare(":skills").unwrap().unwrap().table.unwrap();
            if predicate(&table) {
                return table;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("skill change was not published")
}

#[tokio::test]
async fn live_discovery_updates_commands_and_new_bindings_not_loaded_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("missing/skills");
    let registry = Registry::new();
    let mut a = Agent::new(
        Arc::new(Script::default()),
        registry.clone(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_plugin("skills", |host| install(host, catalog(&root)))
    .unwrap();
    let commands = a.commands();
    assert!(
        commands
            .prepare(":skills")
            .unwrap()
            .unwrap()
            .table
            .unwrap()
            .rows
            .is_empty()
    );
    let path = document(&root, "one", "one", "", "FIRST EXACT BODY");
    let table = wait_for_table(&commands, |table| table.rows.len() == 1).await;
    assert_eq!(table.rows[0].cells[2], "one/SKILL.md");
    let before = registry.snapshot();
    queue(&a, ":skill one use this");
    let (tx, _) = event::channel();
    a.run_pending(&tx).await.unwrap();
    let original = a.context_items().unwrap();
    assert!(
        original
            .iter()
            .any(|item| text(item).contains("FIRST EXACT BODY"))
    );

    let replacement = path.with_extension("tmp");
    std::fs::write(
        &replacement,
        "---\nname: renamed\ndescription: A changed description.\n---\nSECOND EXACT BODY",
    )
    .unwrap();
    std::fs::rename(replacement, &path).unwrap();
    wait_for_table(&commands, |table| {
        table.rows[0].cells[0] == "renamed" && table.rows[0].cells[1] == "LOADED · CHANGED"
    })
    .await;
    assert_eq!(a.context_items().unwrap(), original);
    let after = registry.snapshot();
    assert!(after.revision() > before.revision());
    assert!(
        after.specs()[0]
            .description
            .contains("A changed description.")
    );
    assert!(
        !before.specs()[0]
            .description
            .contains("A changed description.")
    );
    for (binding, name, expected) in [
        (&before, "one", "FIRST EXACT BODY"),
        (&after, "renamed", "SECOND EXACT BODY"),
    ] {
        let ToolOut::Done(done) = binding
            .get("skills")
            .unwrap()
            .run(
                json!({"action":"load", "skill":name}),
                &ToolCtx {
                    cwd: dir.path().into(),
                },
            )
            .await
        else {
            panic!("load deferred");
        };
        assert!(!done.is_error, "{}", done.text);
        let SkillEvent::Loaded { snapshot } =
            serde_json::from_value(done.records[0].payload.clone()).unwrap()
        else {
            panic!("not a load");
        };
        assert!(snapshot.body.contains(expected));
    }
    std::fs::remove_file(&path).unwrap();
    wait_for_table(&commands, |table| {
        table.rows[0].cells[1] == "LOADED · MISSING"
    })
    .await;
    assert_eq!(a.context_items().unwrap(), original);
    queue(&a, ":skill unload one");
    a.run_pending(&tx).await.unwrap();
    assert!(
        !a.context_items()
            .unwrap()
            .iter()
            .any(|item| text(item).contains("FIRST EXACT BODY"))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn native_observer_ignores_idle_and_unrelated_files_and_follows_directory_replacement() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("skills");
    let path = document(&root, "one", "one", "", "initial");
    let config = Config {
        cwd: dir.path().into(),
        home: None,
        project: false,
        extra_roots: vec![root.clone()],
    };
    let initial = Catalog::discover(&config);
    let (tx, rx) = std::sync::mpsc::channel();
    let watcher = watch::Watcher::start(watch::Plan::new(&config, &initial), move || {
        let next = Catalog::discover(&config);
        let plan = watch::Plan::new(&config, &next);
        tx.send(next).unwrap();
        plan
    })
    .unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap(); // watches installed; initial race check
    std::fs::write(root.join("unrelated.txt"), "not a skill").unwrap();
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    ));
    std::fs::rename(path.parent().unwrap(), dir.path().join("old-one")).unwrap();
    document(&root, "one", "one", "", "replacement");
    loop {
        let next = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if next
            .skills
            .first()
            .is_some_and(|s| s.snapshot.body == "replacement")
        {
            break;
        }
    }
    // Allow the recheck after installing the replacement directory's watch.
    while rx.recv_timeout(Duration::from_millis(200)).is_ok() {}
    document(&root, "one", "one", "", "edited replacement");
    loop {
        let next = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if next
            .skills
            .first()
            .is_some_and(|s| s.snapshot.body == "edited replacement")
        {
            break;
        }
    }
    let started = std::time::Instant::now();
    drop(watcher);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "watcher did not wake for shutdown"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn watches_symlinked_skill_roots_and_new_skills_in_symlinked_groups() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("skills");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("group")).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&root, &alias).unwrap();
    let a = agent(Arc::new(Script::default()), catalog(&alias));
    document(&outside, "one", "one", "", "linked body");
    wait_for_table(&a.commands(), |table| table.rows.len() == 1).await;
    document(&outside, "two", "two", "", "new linked body");
    wait_for_table(&a.commands(), |table| table.rows.len() == 2).await;
}

#[tokio::test]
async fn missing_relative_extra_roots_are_watched_under_the_configured_working_directory() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        cwd: dir.path().into(),
        home: None,
        project: false,
        extra_roots: vec![PathBuf::from("extra/skills")],
    };
    let a = agent(Arc::new(Script::default()), Catalog::discover(&config));
    let path = document(
        &dir.path().join("extra/skills"),
        "one",
        "one",
        "",
        "extra instructions",
    );
    let table = wait_for_table(&a.commands(), |table| table.rows.len() == 1).await;
    assert_eq!(table.rows[0].cells[2], "extra/skills/one/SKILL.md");
    std::fs::remove_file(path).unwrap();
    wait_for_table(&a.commands(), |table| table.rows.is_empty()).await;
}

/// A long skill loaded by the tool shows its first instructions, on a
/// character boundary, with their whole size, its full source, the SHA-256 of
/// its whole instruction body, and the catalog's whole description; the fact
/// retains the whole body.
#[tokio::test]
async fn a_long_skill_shows_its_first_instructions_and_keeps_them_all() {
    let root = tempfile::tempdir().unwrap();
    let body = format!("x{}", "ä".repeat(6000));
    let description = "d".repeat(2000);
    // Five 220-byte folders: a source longer than 1 KiB, within the depth bound.
    let deep = format!("{}long", format!("{}/", "n".repeat(220)).repeat(5));
    let path = root.path().join(&deep).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("---\nname: long\ndescription: {description}\n---\n{body}"),
    )
    .unwrap();
    let provider = Arc::new(Script::default());
    provider
        .steps
        .lock()
        .unwrap()
        .push_back(vec![Item::ToolCall {
            id: "long".into(),
            name: "skills".into(),
            args: json!({"action":"load","skill":"long"}).to_string(),
            opaque: None,
        }]);
    let mut a = agent(provider, catalog(root.path()));
    let (tx, _) = event::channel();
    a.run("load it", &tx).await.unwrap();
    let shown = a
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                presentation: Some(ToolPresentation::Skills(shown)),
                ..
            } => Some(shown.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{:?}", a.items().last()));
    let [load] = shown.loads.as_slice() else {
        panic!("{shown:?}")
    };
    assert!(
        load.id.ends_with(&format!("{deep}/SKILL.md")) && load.id.len() > 1024,
        "{}",
        load.id
    );
    assert_eq!(load.description, description);
    assert_eq!(load.bytes, body.len());
    assert_eq!(load.instructions, format!("x{}", "ä".repeat(4095)));
    assert_eq!(
        load.revision,
        format!("{:x}", Sha256::digest(body.as_bytes()))
    );
    let fact = a
        .records()
        .iter()
        .find_map(|record| match record {
            SessionRecord::Plugin(fact) => Some(fact.payload.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(fact["snapshot"]["body"], body);
}
