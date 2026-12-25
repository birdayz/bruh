// ---- audit-lifecycle throwaway reproductions (not part of bruh) ----

/// F1: foreground work handed to the background after its foreground wait keeps
/// its *foreground* execution slot. Eight such never-ending commands exhaust the
/// foreground pool; every later foreground call is accepted but never starts.
#[tokio::test]
async fn audit_f1_handed_off_foreground_work_starves_later_foreground_calls() {
    let inbox = Inbox::new();
    let tasks = Tasks::with_inbox(inbox.clone());
    for i in 0..crate::task::MAX_RUNNING {
        let batch = Batch::new(1, inbox.clone(), tasks.clone());
        let out = ToolOut::foreground_yielding(
            std::future::pending::<Done>(),
            Duration::from_millis(30),
        );
        let done = batch.resolve("bash", &format!("service {i}"), out).await;
        let value: serde_json::Value = serde_json::from_str(&done.text).unwrap();
        assert_eq!(value["status"], "running", "{}", done.text);
        assert!(value["reason"].as_str().unwrap().contains("moved to the background"));
    }
    // All eight are background tasks now (visible, listed)...
    assert_eq!(tasks.running(), crate::task::MAX_RUNNING);
    eprintln!("AUDIT-F1 visible running background tasks: {}", tasks.running());

    // ...yet a trivial foreground call no longer runs: it waits its whole
    // foreground window and is then itself moved to the background, queued.
    let ran = Arc::new(AtomicUsize::new(0));
    let count = ran.clone();
    let batch = Batch::new(1, inbox.clone(), tasks.clone());
    let out = ToolOut::foreground_yielding(
        async move {
            count.fetch_add(1, Ordering::SeqCst);
            Done::ok("healthy")
        },
        Duration::from_millis(300),
    );
    let done = batch.resolve("bash", "curl localhost:3000", out).await;
    eprintln!("AUDIT-F1 ninth foreground call returned: {}", done.text);
    let value: serde_json::Value = serde_json::from_str(&done.text).unwrap();
    assert_eq!(value["status"], "queued", "{}", done.text);
    assert_eq!(ran.load(Ordering::SeqCst), 0, "the ninth call never executed");

    // A foreground call with no yield (nested in a script, or one with a
    // timeout) waits for as long as the services run.
    let batch = Batch::new(1, inbox.clone(), tasks.clone());
    let waited = tokio::time::timeout(
        Duration::from_millis(500),
        batch.resolve("bash", "echo hi", ToolOut::foreground(async { Done::ok("hi") })),
    )
    .await;
    eprintln!("AUDIT-F1 tenth (non-yielding) foreground call finished: {}", waited.is_ok());
    assert!(waited.is_err(), "it is still queued behind the handed-off services");

    // Control: the same eight services started as explicit background work
    // leave the foreground pool free (the existing guarantee).
    let inbox = Inbox::new();
    let tasks = Tasks::with_inbox(inbox.clone());
    for i in 0..crate::task::MAX_RUNNING {
        let batch = Batch::new(1, inbox.clone(), tasks.clone());
        let done = batch
            .resolve("bash", &format!("service {i}"), ToolOut::deferred(std::future::pending::<Done>()))
            .await;
        assert!(!done.is_error);
    }
    let batch = Batch::new(1, inbox.clone(), tasks.clone());
    let done = tokio::time::timeout(
        Duration::from_secs(2),
        batch.resolve("bash", "echo hi", ToolOut::foreground(async { Done::ok("hi") })),
    )
    .await
    .expect("explicit background work does not starve the foreground");
    assert_eq!(done.text, "hi");
    eprintln!("AUDIT-F1 control (explicit background) foreground call returned: {}", done.text);
}
