use super::*;
use serde_json::json;

/// Behaves like a lazy backend: no scratch until the first conversation commit.
struct ScratchWriter {
    journal: PathBuf,
    root: PathBuf,
    created: bool,
    fail: bool,
    calls: Arc<AtomicUsize>,
}

impl ScratchWriter {
    fn new(root: &Path) -> Self {
        Self {
            journal: root.join("journal.jsonl"),
            root: root.to_path_buf(),
            created: false,
            fail: false,
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl SessionWriter for ScratchWriter {
    fn path(&self) -> &Path {
        &self.journal
    }
    fn scratchpad(&self) -> Result<Option<PathBuf>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            anyhow::bail!("unsafe scratch ownership");
        }
        Ok(self.created.then(|| self.root.clone()))
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.created |= records
            .iter()
            .any(|record| matches!(record, SessionRecord::Item(_) | SessionRecord::Compacted(_)));
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn scratch_is_lazy_durable_context_and_recomposed_across_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Script::new(vec![vec![Item::assistant("done")]]);
    let mut a = agent(provider.clone()).with_session(Box::new(ScratchWriter::new(dir.path())));
    assert!(a.scratchpad().is_none());
    assert!(a.system.contains("scratchpad unavailable"));
    let (tx, _rx) = crate::event::channel();
    a.run("work", &tx).await.unwrap();
    assert_eq!(a.scratchpad(), Some(dir.path()));
    let system = provider.systems.lock().unwrap()[0].clone();
    assert!(system.contains(&format!(
        "Session scratchpad (local/controller): {}",
        dir.path().display()
    )));
    assert!(system.contains("not cutoff-time snapshots"));
    assert!(system.contains("persist indefinitely"));
    // Core neither reads content nor promotes it into context.
    std::fs::write(dir.path().join("note"), "NEVER_AUTOLOAD_THIS_NOTE").unwrap();
    let mut compacted = vec![Item::user_from(
        "checkpoint",
        Some(crate::item::MessageOrigin::Compaction),
    )];
    compacted.extend_from_slice(a.items());
    a.commit_history(compacted, &tx).unwrap();
    a.resume(a.records().to_vec()).unwrap();
    assert_eq!(a.system, system);
    assert!(!a.system.contains("NEVER_AUTOLOAD_THIS_NOTE"));
    let cwd = tempfile::tempdir().unwrap();
    a.change_directory(cwd.path(), &tx).await.unwrap();
    assert_eq!(a.scratchpad(), Some(dir.path()));
    assert!(a.system.contains(&cwd.path().display().to_string()));
    assert!(a.system.contains(&dir.path().display().to_string()));
    let other = tempfile::tempdir().unwrap();
    let mut writer = ScratchWriter::new(other.path());
    writer.created = true;
    a.switch_session(Vec::new(), Box::new(writer)).unwrap();
    assert_eq!(a.scratchpad(), Some(other.path()));
    assert!(!a.system.contains(&format!(
        "Session scratchpad (local/controller): {}.",
        dir.path().display()
    )));
    a.take_session().unwrap();
    assert!(a.scratchpad().is_none());
    assert!(a.system.contains("scratchpad unavailable"));
    assert!(dir.path().join("note").exists(), "detach must retain files");
}

#[tokio::test]
async fn allocation_errors_are_visible_without_advertising_a_path_or_losing_commit() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ScratchWriter::new(dir.path());
    writer.fail = true;
    let provider = Script::new(vec![vec![Item::assistant("done")]]);
    let mut a = agent(provider.clone()).with_session(Box::new(writer));
    let (tx, rx) = crate::event::channel();
    a.run("work", &tx).await.unwrap();
    assert!(a.scratchpad().is_none());
    assert!(a.items().iter().any(Item::is_human_input));
    assert!(
        provider.systems.lock().unwrap()[0]
            .contains("scratchpad unavailable: unsafe scratch ownership")
    );
    let notices: Vec<_> = drain(rx)
        .into_iter()
        .filter(|event| matches!(event, Event::Notice { source, .. } if source == "scratchpad"))
        .collect();
    assert_eq!(notices.len(), 1);
}

#[test]
fn remote_disabling_never_queries_backend_and_clears_prepared_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut writer = ScratchWriter::new(dir.path());
    writer.created = true;
    let calls = writer.calls.clone();
    let mut a = agent(Script::new(vec![]));
    a.set_local_scratchpad_enabled(false);
    let mut a = a.with_session(Box::new(writer));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(a.scratchpad().is_none());
    a.set_local_scratchpad_enabled(true);
    assert_eq!(a.scratchpad(), Some(dir.path()));
    a.set_local_scratchpad_enabled(false);
    assert!(a.scratchpad().is_none());
    assert!(a.system.contains("scratchpad unavailable"));
}

#[tokio::test]
async fn bash_background_captures_scratch_before_session_switch_and_spills_there() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(first.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(second.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let ready = first.path().join("ready");
    let release = first.path().join("release");
    let mut writer = ScratchWriter::new(first.path());
    writer.created = true;
    let mut a = Agent::new(
        Script::new(vec![]),
        crate::tools::builtin(),
        ToolCtx {
            cwd: first.path().to_path_buf(),
        },
    )
    .with_session(Box::new(writer));
    let args = json!({"command": format!("touch '{}'; while [ ! -f '{}' ]; do sleep 0.01; done; printf '%s\\n' \"$BRUH_SCRATCH\"; yes x | head -c 65000", ready.display(), release.display()), "background": true});
    let result = a
        .invoke(&a.tools.snapshot(), "bash", &args.to_string())
        .await;
    let receipt: serde_json::Value = serde_json::from_str(&result.text).unwrap();
    let id = a
        .tasks
        .parse_public_id(receipt["future_id"].as_str().unwrap())
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut writer = ScratchWriter::new(second.path());
    writer.created = true;
    a.switch_session(Vec::new(), Box::new(writer)).unwrap();
    std::fs::write(release, "").unwrap();
    let done = a.tasks.wait_result(id).await;
    assert!(!done.is_error, "{}", done.text);
    assert!(
        done.text
            .starts_with(&format!("{}\n", first.path().display()))
    );
    assert!(
        done.text
            .contains(&first.path().join("outputs").display().to_string())
    );
    assert!(!second.path().join("outputs").exists());
}
