//! Real TypeScript host-call tasks, native skills and durable session lifecycle.
//! No model, external service or substitute Coordinator is involved.
use anyhow::Result;
use async_trait::async_trait;
use bruh_core::{
    Agent, Compactor, Item, Registry, Role, Usage,
    event::{self, EventTx},
    gate::{GateDecision, ToolGate, ToolGateCall},
    interceptor::InterceptorCx,
    item::Synthetic,
    managed::Managed,
    provider::{Provider, Request, Response},
    session::{Meta, SessionRecord, SessionWriter},
    session_store::SessionStore,
    tool::{Async, Concurrency, ExposurePolicy, Tool, ToolCtx, ToolDef, ToolOut, ToolPresentation},
};
use bruh_script::TypeScriptTool;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::Notify;

const INSTRUCTIONS: &str = "SAVED_REAL_TYPESCRIPT_SKILL_INSTRUCTIONS_4f9a\nExact saved bytes: ä\n";
const LOAD: &str = r#"
    import { tools } from 'bruh';
    if (!JSON.stringify(tools.search('skills')).includes('skills')) throw new Error('skill discovery failed');
    const description = tools.describe('skills');
    if (!description || description.name !== 'skills') throw new Error('skill contract missing');
    const listing = await tools.call('skills', {action:'list'});
    if (!listing || !Array.isArray(listing.skills) || !listing.skills.some(skill => skill.name === 'real-ts-skill')) throw new Error('skill listing failed');
    const receipt = await tools.call('skills', {action:'load', skill:'real-ts-skill'});
    if (typeof receipt !== 'string' || !receipt.includes('loaded')) throw new Error('skill receipt missing');
    throw new Error('outer-after-real-load');
"#;
const CANCEL_LOAD: &str = r#"
    import { tools } from 'bruh';
    await tools.call('skills', {action:'load', skill:'real-ts-skill'});
    await tools.call('probe', {});
    return 'unexpected continuation after cancellation';
"#;

type Batches = Arc<Mutex<Vec<Vec<SessionRecord>>>>;
#[derive(Default)]
struct Model {
    steps: Mutex<VecDeque<Vec<Item>>>,
    requests: Mutex<Vec<Vec<Item>>>,
    direct: Mutex<Vec<Vec<String>>>,
}
#[async_trait]
impl Provider for Model {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "fixture"
    }
    async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
        self.requests.lock().unwrap().push(request.items.to_vec());
        self.direct
            .lock()
            .unwrap()
            .push(request.tools.iter().map(|tool| tool.name.clone()).collect());
        Ok(Response {
            items: self
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| vec![Item::assistant("done")]),
            usage: Usage::default(),
            ttft: None,
        })
    }
}
struct RecordedWriter {
    inner: Box<dyn SessionWriter>,
    batches: Batches,
}
impl SessionWriter for RecordedWriter {
    fn path(&self) -> &Path {
        self.inner.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.inner.append_records(records)?;
        self.batches.lock().unwrap().push(records.to_vec());
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }
}
struct Checkpoint;
#[async_trait]
impl Compactor for Checkpoint {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        assert!(
            !history.iter().any(|item| text(item).contains(INSTRUCTIONS)),
            "generated skill context entered base compaction history"
        );
        let at = history
            .iter()
            .rposition(|item| {
                matches!(
                    item,
                    Item::Message {
                        role: Role::User,
                        ..
                    }
                )
            })
            .unwrap();
        let mut replacement = vec![Item::user("checkpoint of earlier conversation")];
        replacement.extend_from_slice(&history[at..]);
        Ok(Some(replacement))
    }
}
fn text(item: &Item) -> &str {
    match item {
        Item::Message { text, .. } => text,
        _ => "",
    }
}
fn skill(root: &Path) -> PathBuf {
    let file = root.join("real-ts-skill/SKILL.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, format!("---\nname: real-ts-skill\ndescription: Fixture skill for interpreter lifecycle.\n---\n{INSTRUCTIONS}")).unwrap();
    file
}
fn agent(model: Arc<Model>, root: &Path, registry: Registry) -> Agent {
    registry.set_exposure_policy(Managed::fixed(ExposurePolicy::DirectOnly(
        ["script".into()].into(),
    )));
    let script = Arc::new(TypeScriptTool::default());
    registry
        .register(script.clone(), script.definition())
        .unwrap();
    let catalog = bruh_skills::Catalog::discover(&bruh_skills::Config {
        cwd: root.into(),
        home: None,
        project: false,
        claude: Default::default(),
        extra_roots: vec![root.into()],
    });
    Agent::new(model, registry, ToolCtx { cwd: root.into() })
        .with_plugin("skills", |host| bruh_skills::install(host, catalog))
        .unwrap()
        .with_plugin("checkpoint", |host| host.compactor(Checkpoint))
        .unwrap()
}
fn store(root: &Path, indexed: bool) -> Box<dyn SessionStore> {
    if indexed {
        Box::new(bruh_session_store::LocalStore::new(&root.join("storage")).unwrap())
    } else {
        Box::new(bruh_session_store::JsonlStore::new(&root.join("storage")).unwrap())
    }
}
fn attach(
    agent: Agent,
    store: &dyn SessionStore,
    path: &Path,
    root: &Path,
    batches: Batches,
) -> Agent {
    let inner = store
        .create(
            path,
            &Meta {
                provider: bruh_core::provider::ProviderId::default_instance("fixture"),
                model: "fixture".into(),
                cwd: root.display().to_string(),
            },
        )
        .unwrap();
    agent.with_session(Box::new(RecordedWriter { inner, batches }))
}
fn script_call(source: &str) -> Item {
    assert!(
        !source.contains(INSTRUCTIONS),
        "fixture source must not supply expected context"
    );
    Item::ToolCall {
        id: "real-script".into(),
        name: "script".into(),
        args: json!({"source":source}).to_string(),
        opaque: None,
    }
}
fn assert_skill_fact(records: &[SessionRecord]) {
    let facts: Vec<_> = records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Plugin(fact) if fact.plugin == "skills" => Some(fact),
            _ => None,
        })
        .collect();
    assert_eq!(facts.len(), 1, "skill invocation was lost or replayed");
    assert_eq!(facts[0].payload["snapshot"]["body"], INSTRUCTIONS);
    assert!(records.iter().any(|record| matches!(record, SessionRecord::Execution(trace) if trace.call_id == "real-script" && trace.calls.iter().any(|call| call.name == "skills" && call.arguments.contains("load") && !call.is_error))));
}
/// The real script result shows the one load, as the fact recorded it, in the
/// execution record kept with it; the instructions shown are the fact's.
fn assert_skill_shown(records: &[SessionRecord]) {
    let shown = records.iter().rev().find_map(|record| match record {
        SessionRecord::Execution(trace) if trace.call_id == "real-script" => {
            trace.presentation.clone()
        }
        _ => None,
    });
    let Some(ToolPresentation::CodeExecution(execution)) = shown else {
        panic!("{shown:?}")
    };
    let loads: Vec<_> = execution
        .skills
        .iter()
        .map(|load| (load.name.as_str(), load.instructions.as_str(), load.bytes))
        .collect();
    assert_eq!(loads, [("real-ts-skill", INSTRUCTIONS, INSTRUCTIONS.len())]);
}
fn assert_atomic_skill_fact(batches: &Batches) {
    let batches = batches.lock().unwrap();
    let accepted: Vec<_> = batches
        .iter()
        .filter(|batch| {
            batch.iter().any(
                |record| matches!(record, SessionRecord::Plugin(fact) if fact.plugin == "skills"),
            )
        })
        .collect();
    assert_eq!(accepted.len(), 1);
    assert_skill_fact(accepted[0]);
    assert!(
        accepted[0]
            .iter()
            .all(|record| !matches!(record, SessionRecord::Item(_))),
        "nested invocation fabricated conversation items"
    );
}
fn assert_generated_context(agent: &Agent, request: &[Item]) {
    assert_eq!(
        request
            .iter()
            .filter(|item| text(item).contains(INSTRUCTIONS))
            .count(),
        1
    );
    assert!(request.iter().any(
        |item| text(item).starts_with("Loaded skill instructions")
            && text(item).contains("do not load it again unless the user asks for a reload")
            && text(item).contains(INSTRUCTIONS)
    ));
    assert!(
        !agent
            .items()
            .iter()
            .any(|item| text(item).contains(INSTRUCTIONS)),
        "instruction sentinel came from base conversation rather than retained context"
    );
    assert!(bruh_core::encode::encode(request).is_unchanged());
}

#[tokio::test]
async fn real_typescript_skill_load_survives_outer_failure_compaction_and_both_store_resumes() {
    for indexed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("skills");
        let file = skill(&root);
        let store = store(directory.path(), indexed);
        let path = directory.path().join("conversation.jsonl");
        let batches = Batches::default();
        let model = Arc::new(Model::default());
        let mut source = attach(
            agent(model.clone(), &root, Registry::new()),
            store.as_ref(),
            &path,
            &root,
            batches.clone(),
        );
        let (tx, _) = event::channel();
        source.run("earlier question", &tx).await.unwrap();
        model
            .steps
            .lock()
            .unwrap()
            .push_back(vec![script_call(LOAD)]);
        tokio::time::timeout(
            Duration::from_secs(10),
            source.run("use the applicable installed skill", &tx),
        )
        .await
        .expect("real TypeScript skill load did not settle")
        .unwrap();
        assert!(source.items().iter().any(|item| matches!(item, Item::ToolResult { id, is_error:true, output, .. } if id == "real-script" && output.contains("outer-after-real-load"))), "{:?}", source.items());
        assert_atomic_skill_fact(&batches);
        assert_skill_shown(source.records());
        let next = model.requests.lock().unwrap()[2].clone();
        assert_generated_context(&source, &next);
        let result = next
            .iter()
            .position(|item| matches!(item, Item::ToolResult { id, .. } if id == "real-script"))
            .unwrap();
        let instructions = next
            .iter()
            .position(|item| text(item).contains(INSTRUCTIONS))
            .unwrap();
        assert!(
            instructions > result,
            "retained instructions split the tool exchange"
        );
        assert!(
            model
                .direct
                .lock()
                .unwrap()
                .iter()
                .all(|tools| tools == &["script"])
        );
        source
            .run("latest question before checkpoint", &tx)
            .await
            .unwrap();
        assert!(matches!(
            source.compact(&tx).await.unwrap(),
            bruh_core::CompactionOutcome::Compacted { .. }
        ));
        assert_skill_fact(source.records());
        drop(source);
        std::fs::remove_file(file).unwrap();
        let loaded = store.load(&path).unwrap();
        assert_skill_fact(&loaded.records);
        // Still shown after the file is gone and the store is reopened.
        assert_skill_shown(&loaded.records);
        assert!(
            loaded
                .records
                .iter()
                .any(|record| matches!(record, SessionRecord::Compacted(_)))
        );
        let resumed_model = Arc::new(Model::default());
        let mut resumed = agent(resumed_model.clone(), &root, Registry::new());
        resumed.resume(loaded.records).unwrap();
        resumed
            .run("continue after disk replay", &tx)
            .await
            .unwrap();
        assert_generated_context(&resumed, &resumed_model.requests.lock().unwrap()[0]);
        assert_skill_fact(resumed.records());
    }
}

struct LoadGate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}
#[async_trait]
impl ToolGate for LoadGate {
    async fn check(&self, call: &ToolGateCall) -> Result<GateDecision> {
        if call.name == "skills" && serde_json::from_str::<Value>(&call.args)?["action"] == "load" {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(GateDecision::Allow)
    }
}
struct Probe(Arc<AtomicUsize>);
#[async_trait]
impl Tool for Probe {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.0.fetch_add(1, Ordering::SeqCst);
        ToolOut::ok("continued")
    }
}

#[tokio::test]
async fn cancelling_the_real_typescript_execution_keeps_a_submitted_skill_load() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("skills");
    let file = skill(&root);
    let store = store(directory.path(), true);
    let path = directory.path().join("cancelled.jsonl");
    let batches = Batches::default();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let continued = Arc::new(AtomicUsize::new(0));
    let registry = Registry::new();
    registry
        .register(
            Arc::new(Probe(continued.clone())),
            ToolDef {
                name: "probe".into(),
                description: "Detect forbidden guest continuation.".into(),
                parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
            },
        )
        .unwrap();
    let model = Arc::new(Model::default());
    model
        .steps
        .lock()
        .unwrap()
        .push_back(vec![script_call(CANCEL_LOAD)]);
    let gated = agent(model.clone(), &root, registry)
        .with_plugin("load-gate", |host| {
            host.tool_gate(LoadGate {
                entered: entered.clone(),
                release: release.clone(),
            });
            Ok(())
        })
        .unwrap();
    let mut source = attach(gated, store.as_ref(), &path, &root, batches.clone());
    let inbox = source.inbox();
    let snapshots = source.snapshots();
    let tasks = source.tasks().clone();
    let (tx, _) = event::channel();
    let mut run = Box::pin(source.run("load the installed skill", &tx));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            biased;
            _ = entered.notified() => {},
            result = &mut run => panic!("TypeScript did not reach gated native load: {result:?}"),
        }
    })
    .await
    .expect("interpreter reached native admission gate");
    assert!(
        inbox.is_empty(),
        "gate must hold before native settlement submission"
    );
    release.notify_one();
    // Do not poll Agent::run here. Its independently owned TypeScript execution
    // runs the real native tool and submits facts, but the agent cannot accept
    // them until after we cancel the outer execution below.
    tokio::time::timeout(Duration::from_secs(5), async {
        while inbox.is_empty() {
            inbox.notified().await;
        }
    })
    .await
    .expect("native skill load submitted its settlement");
    assert!(
        !snapshots
            .capture()
            .unwrap()
            .records
            .iter()
            .any(|record| matches!(record, SessionRecord::Plugin(_)))
    );
    assert!(
        !batches
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .any(|record| matches!(record, SessionRecord::Plugin(_)))
    );
    assert_eq!(continued.load(Ordering::SeqCst), 0);
    drop(run); // Cancels the actual TypeScriptEngine and its host-call JoinSet.
    tokio::time::timeout(Duration::from_secs(5), tasks.settled())
        .await
        .expect("cancelled interpreter host-call tasks did not settle");
    assert!(
        !inbox.is_empty(),
        "interpreter teardown discarded submitted native facts"
    );
    source
        .interrupt("cancelled real TypeScript execution")
        .unwrap();
    assert_atomic_skill_fact(&batches);
    assert_skill_fact(source.records());
    assert_eq!(
        continued.load(Ordering::SeqCst),
        0,
        "guest resumed after outer cancellation"
    );
    assert!(source.items().iter().any(|item| matches!(item, Item::ToolResult { id, synthetic:Some(Synthetic::MayHaveRun), .. } if id == "real-script")));
    source
        .run("continue after interruption", &tx)
        .await
        .unwrap();
    assert_generated_context(&source, &model.requests.lock().unwrap()[1]);
    drop(source);
    std::fs::remove_file(file).unwrap();
    let loaded = store.load(&path).unwrap();
    assert_skill_fact(&loaded.records);
    let resumed_model = Arc::new(Model::default());
    let mut resumed = agent(resumed_model.clone(), &root, Registry::new());
    resumed.resume(loaded.records).unwrap();
    resumed
        .run("continue after cancelled-session replay", &tx)
        .await
        .unwrap();
    assert_generated_context(&resumed, &resumed_model.requests.lock().unwrap()[0]);
    assert_skill_fact(resumed.records());
    assert_eq!(
        continued.load(Ordering::SeqCst),
        0,
        "resume replayed the interpreter"
    );
}

/// The real script lists its first sixteen loads in the order it made them
/// and counts the rest, in the presentation journaled with its result.
#[tokio::test]
async fn real_typescript_lists_sixteen_loads_and_counts_the_rest() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("skills");
    for i in 1..=18 {
        let file = root.join(format!("s{i:02}/SKILL.md"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(
            &file,
            format!("---\nname: s{i:02}\ndescription: Skill {i}.\n---\nBody {i}.\n"),
        )
        .unwrap();
    }
    let model = Arc::new(Model::default());
    model.steps.lock().unwrap().push_back(vec![Item::ToolCall {
        id: "real-script".into(),
        name: "script".into(),
        args: json!({"source": "import { tools } from 'bruh';\nfor (let i = 1; i <= 18; i++) await tools.call('skills', {action: 'load', skill: 's' + String(i).padStart(2, '0')});\nreturn 'ok';"}).to_string(),
        opaque: None,
    }]);
    let mut agent = agent(model, &root, Registry::new());
    let (tx, _) = event::channel();
    tokio::time::timeout(Duration::from_secs(20), agent.run("load them all", &tx))
        .await
        .expect("the script settles")
        .unwrap();
    let facts = agent
        .records()
        .iter()
        .filter(|record| matches!(record, SessionRecord::Plugin(fact) if fact.plugin == "skills"))
        .count();
    assert_eq!(facts, 18, "every load is retained");
    let shown = agent
        .records()
        .iter()
        .rev()
        .find_map(|record| match record {
            SessionRecord::Execution(trace) if trace.call_id == "real-script" => {
                trace.presentation.clone()
            }
            _ => None,
        });
    let Some(ToolPresentation::CodeExecution(execution)) = shown else {
        panic!("{shown:?}")
    };
    let names: Vec<_> = execution
        .skills
        .iter()
        .map(|load| load.name.as_str())
        .collect();
    let expected: Vec<String> = (1..=16).map(|i| format!("s{i:02}")).collect();
    assert_eq!(names, expected);
    assert_eq!(execution.skills_omitted, 2);
}
