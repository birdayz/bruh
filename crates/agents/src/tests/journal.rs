//! A command an agent's tools start is told that agent's own journal in
//! `BRUH_SESSION`: the root's for the root, the one in `agents.json` for an
//! agent it created (`docs/specs/agents.md#persistence`).
use super::*;

/// A `bash` call writing what its command was told to `<name>.session`.
fn print_journal(dir: &Path, name: &str) -> serde_json::Value {
    let out = dir.join(format!("{name}.session"));
    let command = format!(
        "printf %s \"${{BRUH_SESSION-unset}}\" > '{out}.tmp' && mv '{out}.tmp' '{out}'",
        out = out.display()
    );
    serde_json::json!({
        "id": format!("{name}-bash"),
        "name": "bash",
        "args": serde_json::json!({ "command": command }).to_string(),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_created_agents_commands_are_told_its_journal_not_the_roots() {
    let dir = tempfile::tempdir().unwrap();
    let provider: Arc<dyn bruh_core::Provider> = script(serde_json::json!([
        { "calls": [print_journal(dir.path(), "root")] },
        { "text": "root done" },
        { "agent": "worker", "calls": [print_journal(dir.path(), "worker")] },
        { "agent": "worker", "text": "worker done" },
    ]));
    let base = Registry::new();
    let bash = bruh_core::tools::Bash::default();
    base.register(Arc::new(bash.clone()), bash.definition())
        .unwrap();
    let agents = Agents::new(
        Arc::new(Fixture {
            provider: provider.clone(),
        }),
        base.clone(),
        vec!["tasks".into()],
        Limits::default(),
    );
    let me = Arc::new(agents.tool(ROOT));
    base.register(me.clone(), me.definition()).unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let meta = Meta {
        provider: ProviderId::default_instance("mock"),
        model: "mock".into(),
        cwd: dir.path().display().to_string(),
    };
    let mut root = Agent::new(
        provider,
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    agents.attach_root(root.inbox(), Some(&journal));
    // The root first, so the worker's reply cannot extend the root's turn.
    let (tx, _rx) = bruh_core::event::channel();
    root.run("print it", &tx).await.unwrap();
    // The call's own id names its spool beside the journal, so a restart
    // reattaches to it (RFC 0035). Once the journal has the call's result,
    // the spool has nothing left to tell and is gone.
    let calls = bruh_core::spool::calls_dir(&journal.canonicalize().unwrap());
    assert!(calls.exists(), "{}", calls.display());
    assert!(
        !calls.join("root-bash").exists(),
        "an answered call keeps no spool"
    );

    let mut request = create_request("worker");
    request.cwd = dir.path().into();
    agents.create(ROOT, request).await.unwrap();
    agents.send(ROOT, "worker", "print it").unwrap();

    let told = |name: &str| dir.path().join(format!("{name}.session"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !(told("root").exists() && told("worker").exists()) {
        assert!(Instant::now() < deadline, "a command never ran");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let read = |name: &str| PathBuf::from(std::fs::read_to_string(told(name)).unwrap());

    let root_journal = journal.canonicalize().unwrap();
    assert_eq!(read("root"), root_journal);
    let worker_journal = agents.entry("worker").unwrap().journal.unwrap();
    assert_eq!(read("worker"), worker_journal.canonicalize().unwrap());
    assert_ne!(read("worker"), root_journal);
    // The file `agents.json` lists, beside it.
    let listed: serde_json::Value = serde_json::from_slice(
        &std::fs::read(read("worker").parent().unwrap().join("agents.json")).unwrap(),
    )
    .unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|spec| spec["name"] == "worker"
                && PathBuf::from(spec["journal"].as_str().unwrap())
                    .canonicalize()
                    .unwrap()
                    == read("worker")),
        "{listed}"
    );
    agents.shutdown(bruh_core::process::GRACE).await;
}

#[test]
fn an_agents_journal_is_the_live_one_by_its_name_else_the_latest_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("session.jsonl");
    let spec = |name: &str, created: u64, deleted: bool| Spec {
        name: name.into(),
        parent: ROOT.into(),
        provider: ProviderId::default_instance("mock"),
        model: String::new(),
        effort: None,
        cwd: dir.path().into(),
        computer: None,
        tools: None,
        plugin_tools: None,
        journal: Some(dir.path().join(format!("{name}-{created}.jsonl"))),
        deleted,
        created,
    };
    let agents = agents_dir(&root);
    std::fs::create_dir_all(&agents).unwrap();
    // Legacy manifests contain plain specs, without deletion reply intents.
    let legacy = serde_json::to_vec(&[
        spec("helper", 1, true),
        spec("helper", 2, false),
        spec("helper", 3, true),
        spec("gone", 5, true),
        spec("gone", 9, true),
        spec("gone", 7, true),
    ]).unwrap();
    std::fs::write(agents.join(MANIFEST), legacy).unwrap();
    let journal = |name: &str| journal_of(&root, name).unwrap();
    assert_eq!(journal("helper"), Some(dir.path().join("helper-2.jsonl")));
    assert_eq!(journal("gone"), Some(dir.path().join("gone-9.jsonl")));
    assert_eq!(journal("never"), None);
    // A session that never had agents has no manifest.
    assert_eq!(
        journal_of(&dir.path().join("other.jsonl"), "helper").unwrap(),
        None
    );
}
