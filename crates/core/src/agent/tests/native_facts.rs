use super::*;
use crate::execution::{Coordinator, Host};
use crate::plugin::{PluginRecord, SessionCx, SessionPlugin};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone)]
struct Journal {
    path: &'static str,
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
}
impl Journal {
    fn new(path: &'static str) -> Self {
        Self {
            path,
            batches: Arc::default(),
        }
    }
}
impl SessionWriter for Journal {
    fn path(&self) -> &Path {
        Path::new(self.path)
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.batches.lock().unwrap().push(records.to_vec());
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}
struct Facts;
#[async_trait]
impl Tool for Facts {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        ToolOut::Done(Done {
            records: vec![PluginRecord::new(
                "facts",
                1,
                json!("accepted native instructions"),
            )],
            ..Done::ok("accepted native receipt")
        })
    }
}
impl SessionPlugin for Facts {
    fn on_record(&mut self, record: &SessionRecord, cx: &mut SessionCx<'_>) -> Result<()> {
        if let SessionRecord::Plugin(record) = record
            && record.plugin == "facts"
        {
            cx.set_user_context([("retained".into(), record.payload.as_str().unwrap().into())])?;
        }
        Ok(())
    }
}
struct Program;
#[async_trait]
impl Coordinator for Program {
    async fn execute(&self, _: Value, host: Arc<dyn Host>) -> Result<Value, String> {
        host.call("facts", json!({})).await
    }
}
#[async_trait]
impl Tool for Program {
    fn coordinator(&self) -> Option<&dyn Coordinator> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}
fn definition(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: name.into(),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
        asyncness: Async::Never,
        concurrency: Concurrency::Parallel,
        doc: None,
    }
}
fn fixture() -> (Agent, Journal) {
    let registry = Registry::new();
    registry
        .register(Arc::new(Program), definition("program"))
        .unwrap();
    let outgoing = Journal::new("outgoing");
    let mut source = Agent::new(
        Script::new(vec![]),
        registry,
        ToolCtx { cwd: "/tmp".into() },
    )
    .with_plugin("facts", |host| {
        host.tool(Arc::new(Facts), definition("facts"))?;
        host.on_record(|| Facts)
    })
    .unwrap()
    .with_session(Box::new(outgoing.clone()));
    source
        .resume(vec![SessionRecord::Item(Item::user(
            "original conversation",
        ))])
        .unwrap();
    (source, outgoing)
}
async fn pending(source: &Agent) -> tokio::task::JoinHandle<Done> {
    let worker = tokio::spawn(source.invoke(&source.tools.snapshot(), "program", "{}"));
    let inbox = source.inbox();
    tokio::time::timeout(Duration::from_secs(3), async {
        while inbox.is_empty() {
            inbox.notified().await;
        }
    })
    .await
    .expect("native settlement was submitted");
    assert!(
        !worker.is_finished(),
        "queued native call needs acknowledgement"
    );
    worker
}
async fn acknowledged(worker: tokio::task::JoinHandle<Done>) {
    let done = tokio::time::timeout(Duration::from_secs(3), worker)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.is_error, "{}", done.text);
    assert!(done.text.contains("accepted native receipt"));
}
fn assert_outgoing_fact_once(outgoing: &Journal) {
    let batches = outgoing.batches.lock().unwrap();
    let accepted: Vec<_> = batches
        .iter()
        .filter(|batch| {
            batch
                .iter()
                .any(|record| matches!(record, SessionRecord::Plugin(_)))
        })
        .collect();
    assert_eq!(accepted.len(), 1);
    assert!(accepted[0].iter().any(|record| matches!(record, SessionRecord::Execution(trace) if trace.calls.iter().any(|call| call.name == "facts" && !call.is_error))));
    assert!(
        accepted[0]
            .iter()
            .all(|record| !matches!(record, SessionRecord::Item(_)))
    );
}
fn retains_instructions(source: &Agent) -> bool {
    source.context_items().unwrap().iter().any(
        |item| matches!(item, Item::Message { text, .. } if text == "accepted native instructions"),
    )
}

#[tokio::test]
async fn public_resume_retains_facts_submitted_after_its_record_snapshot() {
    let (mut source, outgoing) = fixture();
    let snapshot = source.records().to_vec();
    let worker = pending(&source).await;
    source.resume(snapshot).unwrap();
    acknowledged(worker).await;
    assert_outgoing_fact_once(&outgoing);
    assert!(retains_instructions(&source));
    assert_eq!(
        source
            .records()
            .iter()
            .filter(|record| matches!(record, SessionRecord::Plugin(_)))
            .count(),
        1
    );
    assert_eq!(source.session_path(), Some(Path::new("outgoing")));
}

#[tokio::test]
async fn same_writer_install_retains_facts_submitted_after_its_record_snapshot() {
    let (mut source, outgoing) = fixture();
    let snapshot = source.records().to_vec();
    let worker = pending(&source).await;
    source
        .install_session(
            snapshot,
            None,
            source.provider.clone(),
            source.model().into(),
            None,
            0,
        )
        .unwrap();
    acknowledged(worker).await;
    assert_outgoing_fact_once(&outgoing);
    assert!(retains_instructions(&source));
    assert_eq!(
        source
            .records()
            .iter()
            .filter(|record| matches!(record, SessionRecord::Plugin(_)))
            .count(),
        1
    );
    assert_eq!(source.session_path(), Some(Path::new("outgoing")));
}

#[tokio::test]
async fn public_resume_of_different_records_only_commits_facts_to_the_outgoing_log() {
    let (mut source, outgoing) = fixture();
    let destination = vec![SessionRecord::Item(Item::user("different conversation"))];
    let worker = pending(&source).await;
    source.resume(destination.clone()).unwrap();
    acknowledged(worker).await;
    assert_outgoing_fact_once(&outgoing);
    assert_eq!(source.records(), destination);
    assert!(!retains_instructions(&source));
}

#[tokio::test]
async fn public_switch_drains_outgoing_facts_without_copying_them_to_a_destination_writer() {
    for identical_records in [false, true] {
        let (mut source, outgoing) = fixture();
        // Equal record bytes do not make a different writer the same session.
        let destination = if identical_records {
            source.records().to_vec()
        } else {
            vec![SessionRecord::Item(Item::user("destination conversation"))]
        };
        let destination_writer = Journal::new("destination");
        let worker = pending(&source).await;
        source
            .switch_session(destination.clone(), Box::new(destination_writer.clone()))
            .unwrap();
        acknowledged(worker).await;
        assert_outgoing_fact_once(&outgoing);
        assert!(
            destination_writer.batches.lock().unwrap().is_empty(),
            "outgoing facts or trace leaked into destination"
        );
        assert_eq!(source.records(), destination);
        assert!(!retains_instructions(&source));
        assert_eq!(source.session_path(), Some(Path::new("destination")));
    }
}
