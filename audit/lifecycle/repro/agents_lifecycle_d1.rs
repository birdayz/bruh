// ---- audit-lifecycle throwaway reproductions (not part of bruh) ----

/// D1: `agents delete` returns at once and retires the agent in the
/// background (`retire_later`). During that retirement the agent's turn is
/// still polled while its processes are signalled (`retire` terminates the
/// scopes first and aborts the driver afterwards), so the killed call returns,
/// is journaled as the call's result, and the deleted agent takes another
/// model step and runs another tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_d1_a_deleted_agent_takes_another_step_and_writes_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let pgid_file = dir.path().join("worker.pgid");
    let after = dir.path().join("written-after-delete.txt");
    let command = format!(
        "echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; sleep 300",
        p = pgid_file.display()
    );
    // The command that holds the grace open: it ignores SIGTERM, and says so
    // only once it does (a SIGTERM before the trap would end it at once and
    // the grace with it).
    let stubborn_file = dir.path().join("stubborn.pgid");
    let stubborn = format!(
        "trap '' TERM; echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; while :; do sleep 1; done",
        p = stubborn_file.display()
    );
    let provider: Arc<dyn bruh_core::Provider> = script(serde_json::json!([
        {"agent": "worker", "calls": [
            {
                "id": "stubborn", "name": "bash",
                "args": serde_json::json!({"command": stubborn, "background": true}).to_string(),
            },
            {
                "id": "long", "name": "bash",
                "args": serde_json::json!({"command": command}).to_string(),
            },
        ]},
        {"agent": "worker", "calls": [{
            "id": "late", "name": "write",
            "args": serde_json::json!({
                "path": after.display().to_string(),
                "content": "written by an agent that had been deleted",
            }).to_string(),
        }]},
        {"agent": "worker", "text": "done"},
    ]));
    let base = Registry::new();
    let bash = bruh_core::tools::Bash::default();
    base.register(Arc::new(bash.clone()), bash.definition()).unwrap();
    let write = bruh_core::tools::Write::default();
    let definition = write.definition();
    base.register(Arc::new(write), definition).unwrap();
    let factory = Arc::new(Recording {
        inner: Fixture { provider: provider.clone() },
        built: Mutex::new(Vec::new()),
    });
    let agents = Agents::new(factory.clone(), base.clone(), vec!["tasks".into()], Limits::default());
    let root = Agent::new(provider, base, ToolCtx { cwd: dir.path().into() });
    agents.attach_root(root.inbox(), Some(&dir.path().join("sessions").join("root.jsonl")));

    let mut request = create_request("worker");
    request.cwd = dir.path().into();
    agents.create(ROOT, request).await.unwrap();
    agents.send(ROOT, "worker", "start it").unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !pgid_file.exists() || !stubborn_file.exists() {
        assert!(Instant::now() < deadline, "the commands never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pgid: i32 = std::fs::read_to_string(&pgid_file).unwrap().trim().parse().unwrap();
    let stubborn_pgid: i32 =
        std::fs::read_to_string(&stubborn_file).unwrap().trim().parse().unwrap();
    assert!(group_exists(pgid));
    assert!(group_exists(stubborn_pgid));
    assert!(!after.exists());

    let deleted_at = Instant::now();
    let names = agents.delete(Some(ROOT), "worker").unwrap();
    eprintln!(
        "AUDIT-D1 delete returned {names:?} after {:?}; worker still listed: {}; file exists at return: {}",
        deleted_at.elapsed(),
        agents.entry("worker").is_some(),
        after.exists()
    );
    // Give the background retirement its whole bound, and note when things
    // happen in it.
    let (mut long_gone, mut stubborn_gone, mut written) = (None, None, None);
    while deleted_at.elapsed() < GRACE * 2 + Duration::from_millis(500) {
        if long_gone.is_none() && !group_exists(pgid) {
            long_gone = Some(deleted_at.elapsed());
        }
        if stubborn_gone.is_none() && !group_exists(stubborn_pgid) {
            stubborn_gone = Some(deleted_at.elapsed());
        }
        if written.is_none() && after.exists() {
            written = Some(deleted_at.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    eprintln!(
        "AUDIT-D1 after delete: the killed command was gone at {long_gone:?}, the file appeared at {written:?}, the SIGTERM-ignoring command was gone (SIGKILL at the end of the grace) at {stubborn_gone:?}"
    );
    eprintln!(
        "AUDIT-D1 {:?} after delete: process groups alive: {} {}; file written by the deleted agent exists: {}",
        deleted_at.elapsed(),
        group_exists(pgid),
        group_exists(stubborn_pgid),
        after.exists()
    );
    if after.exists() {
        eprintln!(
            "AUDIT-D1 file content: {:?}",
            std::fs::read_to_string(&after).unwrap()
        );
    }
    drop(root);
}
