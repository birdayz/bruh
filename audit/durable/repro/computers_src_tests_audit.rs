//! AUDIT (throwaway reproduction, not part of the repository): a call that was
//! cut off while it ran on an attached computer is run again, on the
//! controller, by the next executor.

use super::*;
use bruh_core::durable::Durable;
use bruh_core::session::{SessionRecord, SessionWriter};
use bruh_core::tool::Effect;

/// A computer whose command never returns: bruh dies while it runs there.
struct Hanging(Arc<AtomicUsize>);
#[async_trait]
impl Computer for Hanging {
    async fn read(&self, _: &Path) -> Result<Vec<u8>> {
        anyhow::bail!("not found")
    }
    async fn write(&self, _: &Path, _: &[u8]) -> Result<()> {
        Ok(())
    }
    async fn create_dir_all(&self, _: &Path) -> Result<()> {
        Ok(())
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        eprintln!("remote computer runs: {}", request.command);
        self.0.fetch_add(1, Ordering::SeqCst);
        std::future::pending().await
    }
}
struct Connects(Arc<AtomicUsize>);
#[async_trait]
impl Connector for Connects {
    async fn connect(&self) -> Result<Connected> {
        Ok(Connected {
            computer: Arc::new(Hanging(self.0.clone())),
            cwd: "/remote".into(),
        })
    }
}

/// An in-memory journal at a path, as a session writer.
#[derive(Clone)]
struct Journal(Arc<Mutex<Vec<SessionRecord>>>, PathBuf);
impl SessionWriter for Journal {
    fn path(&self) -> &Path {
        &self.1
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.lock().unwrap().extend_from_slice(records);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

fn provider(steps: Value) -> Arc<bruh_core::mock::Mock> {
    Arc::new(bruh_core::mock::Mock::new(
        serde_json::from_value(json!({ "steps": steps })).unwrap(),
    ))
}

#[tokio::test]
async fn audit_a_call_cut_off_on_an_attached_computer_runs_again_on_the_controller() {
    let work = tempfile::tempdir().unwrap();
    let work_dir = work.path().canonicalize().unwrap();
    let marker = work_dir.join("ran-on-the-controller");
    let command = format!("touch {}", marker.display());
    let args = serde_json::to_string(&json!({ "command": command })).unwrap();
    let journal_path = work_dir.join("session.jsonl");
    let (tx, _rx) = bruh_core::event::channel();

    // ---- First process: the agent attaches a computer and runs bash there.
    let (dir, registry, catalog) = fixture(true);
    let execs = Arc::new(AtomicUsize::new(0));
    catalog
        .attach(
            &catalog.root(),
            "remote",
            ComputerConfig {
                endpoint: "fixture".into(),
                working_directory: "/remote".into(),
                identity: None,
                connector: Arc::new(Connects(execs.clone())),
            },
        )
        .await
        .unwrap();
    assert_eq!(registry.snapshot().effect("bash"), Effect::Effectful);
    let journal = Journal(Arc::default(), journal_path.clone());
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "calls": [{ "id": "c1", "name": "bash", "args": args }] }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    // bruh dies while the command runs on the computer.
    tokio::select! {
        result = agent.run("go", &tx) => panic!("the remote command never returns: {result:?}"),
        _ = async {
            while execs.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => {}
    }
    drop(agent);
    drop(catalog);
    drop(dir);
    let records = journal.0.lock().unwrap().clone();
    let fold = Durable::fold(&records);
    assert!(fold.working && fold.started.contains("c1"));
    assert_eq!(execs.load(Ordering::SeqCst), 1, "it ran on the computer");
    assert!(!marker.exists(), "and not on the controller");

    // ---- Next process: nothing about the attachment is persisted, so the
    // agent is on `local` and `bash` is a detached tool again.
    let (dir, registry, catalog) = fixture(true);
    assert_eq!(registry.snapshot().effect("bash"), Effect::Detached);
    let journal = Journal(Arc::default(), journal_path);
    let mut agent = bruh_core::Agent::new(
        provider(json!([{ "text": "done" }])),
        registry,
        ToolCtx {
            cwd: work_dir.clone(),
        },
    )
    .with_session(Box::new(journal.clone()));
    let recovery = agent.recover(records).unwrap();
    let ids = |calls: &[bruh_core::state::PendingCall]| {
        calls.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
    };
    eprintln!("recovery: rerun {:?}, lost {:?}", ids(&recovery.rerun), ids(&recovery.lost));
    eprintln!("note to the model: {}", recovery.note());
    assert_eq!(ids(&recovery.rerun), ["c1"]);
    assert!(recovery.lost.is_empty());
    agent.run_pending(&tx).await.unwrap();
    for record in journal.0.lock().unwrap().iter() {
        if let SessionRecord::Item(bruh_core::Item::ToolResult { id, output, metadata, is_error, .. }) = record {
            eprintln!("result of {id}: error={is_error} computer={:?} output={output:?}", metadata.computer);
        }
    }
    assert!(
        marker.exists(),
        "the command the model issued for the attached computer ran on the controller"
    );
    assert_eq!(execs.load(Ordering::SeqCst), 1);
    drop((agent, catalog, dir));
}
