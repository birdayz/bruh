// Append to crates/core/src/agent/tests/durable.rs (it uses that file's helpers).

/// AUDIT (throwaway reproduction, not part of the repository): a host that dies
/// every time it reruns a call that is safe to repeat never runs out of
/// attempts, because the rerun commits `CallsStarted` again and that fact
/// resets the attempt count.
#[tokio::test]
async fn audit_a_crash_loop_in_a_rerun_call_is_never_bounded() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
        SessionRecord::Item(call("look1", "look", "{}")),
        SessionRecord::Durable(Fact::CallsStarted {
            ids: vec!["look1".into()],
        }),
    ];
    let mut total_runs = 0;
    for round in 1..=10 {
        let provider = Script::new(vec![]);
        let tools = crate::mock::tools();
        // The tool never returns: the host "dies" while it runs.
        let runs = Counted::register(&tools, "look", Effect::ReadOnly, true);
        let session = RecordingSession::default();
        let mut agent = Agent::new(
            provider,
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        )
        .with_session(Box::new(session.clone()));
        let recovery = agent.recover(records.clone()).unwrap();
        assert!(recovery.resumed(), "round {round}: {:?}", recovery.gave_up);
        eprintln!(
            "round {round}: resumed as attempt {} of {MAX_ATTEMPTS}",
            recovery.attempt
        );
        assert_eq!(recovery.attempt, 1, "round {round}");
        let (root, driver) = crate::driver::start(&mut agent);
        let watch = runs.clone();
        let frontend = async move {
            while watch.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            // The host goes away mid-call: nothing more is recorded.
            root.suspend();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(frontend, driver)
        })
        .await
        .expect("the loop ended");
        total_runs += runs.load(Ordering::SeqCst);
        records.extend(journal(&session));
    }
    assert_eq!(total_runs, 10, "the call ran once per restart");
    let fold = Durable::fold(&records);
    eprintln!("facts: {:?}", facts(&records));
    assert!(
        fold.working && fold.may_resume(),
        "still resumable after 10 host deaths in the same call"
    );
    assert_eq!(fold.attempts, 0);
}

/// AUDIT (throwaway): the same loop without a call to rerun is bounded, as the
/// RFC says: the host dies during the provider request every time.
#[tokio::test]
async fn audit_a_crash_loop_in_the_provider_request_is_bounded() {
    let mut records = vec![
        SessionRecord::Durable(Fact::TurnStarted),
        SessionRecord::Item(Item::user("go")),
    ];
    let mut resumed = 0;
    for round in 1..=10 {
        let session = RecordingSession::default();
        let mut agent = agent(Script::new(vec![])).with_session(Box::new(session.clone()));
        let recovery = agent.recover(records.clone()).unwrap();
        records.extend(journal(&session));
        if !recovery.resumed() {
            eprintln!("round {round}: gave up: {:?}", recovery.gave_up);
            break;
        }
        resumed += 1;
        eprintln!("round {round}: resumed as attempt {}", recovery.attempt);
        // The host dies before anything else is written.
    }
    assert_eq!(resumed, MAX_ATTEMPTS);
    assert!(!Durable::fold(&records).working);
}

/// A journal that remembers what the working index was told and has a
/// durable inbox.
struct IndexedInbox(
    RecordingSession,
    Arc<MemoryInbox>,
    Arc<std::sync::Mutex<Vec<bool>>>,
);

impl SessionWriter for IndexedInbox {
    fn path(&self) -> &Path {
        self.0.path()
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.0.append_records(records)
    }
    fn sync(&mut self) -> Result<()> {
        self.0.sync()
    }
    fn durable_inbox(&self) -> Option<Arc<dyn DurableInbox>> {
        Some(self.1.clone())
    }
    fn set_working(&mut self, working: bool) -> Result<()> {
        self.2.lock().unwrap().push(working);
        Ok(())
    }
}

/// AUDIT (throwaway): when a turn that accepted a request ends, core takes the
/// journal out of the working index although the fold says it still needs an
/// executor (the reply is owed until the host records `Replied`).
#[tokio::test]
async fn audit_a_reply_still_owed_leaves_the_working_index_with_its_turn() {
    let provider = Script::new(vec![vec![Item::assistant("the answer")]]);
    let index = Arc::new(std::sync::Mutex::new(Vec::new()));
    let store = Arc::new(MemoryInbox::default());
    let session = RecordingSession::default();
    let mut agent = agent(provider).with_session(Box::new(IndexedInbox(
        session.clone(),
        store.clone(),
        index.clone(),
    )));
    // Another agent's request is queued, durably, with who is owed its reply.
    let mut input =
        crate::plugin::PluginInput::new("[request #7 from root]\nwork".to_string(), Vec::new());
    input.origin = Some(crate::item::MessageOrigin::Agent);
    agent.inbox().push_request(
        input,
        crate::session::StoredRequest {
            from: "root".into(),
            id: "7".into(),
        },
    );
    let (tx, _rx) = crate::event::channel();
    assert!(agent.run_pending(&tx).await.unwrap());
    // The turn has ended. The agents host has not delivered the reply yet:
    // this is what an exit here leaves behind.
    let records = journal(&session);
    let fold = Durable::fold(&records);
    eprintln!("facts: {:?}", facts(&records));
    eprintln!("index was told: {:?}", index.lock().unwrap());
    eprintln!("inbox entries left: {}", store.list().unwrap().len());
    assert!(!fold.working);
    assert!(fold.needs_work(), "a reply is owed");
    assert_eq!(
        index.lock().unwrap().last(),
        Some(&false),
        "and the journal was taken out of the index"
    );
}
