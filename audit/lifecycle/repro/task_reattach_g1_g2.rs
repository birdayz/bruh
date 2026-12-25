// ---- audit-lifecycle throwaway reproductions (not part of bruh) ----

/// A coordinator that waits to be released, then starts `hang` in the background.
struct LateCode(Arc<tokio::sync::Notify>);

#[async_trait]
impl crate::execution::Coordinator for LateCode {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        self.0.notified().await;
        host.call("hang", serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for LateCode {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

/// A coordinator that starts `hang` in the background and cancels it again
/// before returning: the task is settled inside the script's own call.
struct StartAndCancel;

fn future_id(receipt: &serde_json::Value) -> String {
    let object = match receipt {
        serde_json::Value::String(text) => serde_json::from_str(text).unwrap(),
        other => other.clone(),
    };
    object["future_id"].as_str().expect("a receipt").to_owned()
}

#[async_trait]
impl crate::execution::Coordinator for StartAndCancel {
    async fn execute(
        &self,
        _args: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        let receipt = host.call("hang", serde_json::json!({})).await?;
        let id = future_id(&receipt);
        host.call("tasks", serde_json::json!({"action": "cancel", "id": id}))
            .await?;
        Ok(serde_json::json!({ "cancelled": id }))
    }
}

#[async_trait]
impl Tool for StartAndCancel {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        unreachable!("a coordinator runs through its host")
    }
}

/// G1: background work that a *background* coordinator starts after its own
/// receipt was committed is never journaled: its `TaskStarted` waits for a
/// batch holding the result of a call that was committed long ago.
#[tokio::test]
async fn audit_g1_background_script_work_started_after_its_receipt_is_never_journaled() {
    let session = Session::new();
    let release = Arc::new(tokio::sync::Notify::new());
    let steps = vec![
        vec![call("s1", "late", r#"{"background":true}"#)],
        vec![Item::assistant("started")],
        vec![Item::assistant("noted")],
        vec![Item::assistant("again")],
    ];
    let (mut agent, _provider) = session.agent(steps);
    agent
        .tool_registry()
        .register(
            Arc::new(LateCode(release.clone())),
            definition("late", Async::Sometimes),
        )
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let started = session.started();
    eprintln!(
        "AUDIT-G1 after the first turn, TaskStarted facts: {:?}",
        started.iter().map(|t| t.tool.as_str()).collect::<Vec<_>>()
    );
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].tool, "late");

    // The background script now starts in-process background work of its own.
    release.notify_one();
    eventually("the nested background task never appeared", || {
        agent.tasks().listing().len() == 2
    })
    .await;
    let listing = agent.tasks().listing();
    let hang = listing.iter().find(|t| t.tool == "hang").expect("the nested task");
    let handle = agent.tasks().public_id(hang.id);
    eprintln!("AUDIT-G1 live nested task: {handle} state {:?}", hang.state);
    assert!(STATE_QUEUED_OR_RUNNING.contains(&hang.state));

    // Later turns commit more batches (the script's completion notice, new input).
    assert!(agent.run_pending(&tx).await.unwrap());
    agent.run("anything else?", &tx).await.unwrap();
    let started = session.started();
    eprintln!(
        "AUDIT-G1 after two more turns, TaskStarted facts: {:?}",
        started.iter().map(|t| t.tool.as_str()).collect::<Vec<_>>()
    );
    eprintln!("AUDIT-G1 journal has the nested task open: {}", session.open(&handle));
    assert_eq!(started.len(), 1, "the nested task was never recorded");
    assert!(!session.open(&handle));

    // A restart: the model was told a notice would come for it. Nothing does.
    drop(agent);
    let (mut next, _) = session.agent(vec![]);
    next.recover(session.records()).unwrap();
    let known = next.tasks().parse_public_id(&handle);
    eprintln!("AUDIT-G1 after restart, the nested task's handle resolves to: {known:?}");
    eprintln!(
        "AUDIT-G1 after restart, tasks taken back: {:?}",
        next.tasks().listing().iter().map(|t| (t.tool.clone(), t.state)).collect::<Vec<_>>()
    );
    assert!(known.is_err(), "it is not reported lost: it is forgotten");
}

/// G2: a task settled inside the call that holds its receipt, in a batch where
/// an earlier call commits first, has its `TaskSettled` journaled *before* its
/// `TaskStarted`. The fold then keeps it open for ever.
#[tokio::test]
async fn audit_g2_task_settled_is_journaled_before_task_started() {
    let session = Session::new();
    let steps = vec![
        vec![bash_call("f1", "true", false), call("s2", "startcancel", "{}")],
        vec![Item::assistant("started")],
    ];
    let (mut agent, _provider) = session.agent(steps);
    agent
        .tool_registry()
        .register(Arc::new(StartAndCancel), definition("startcancel", Async::Never))
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let records = session.records();
    let facts: Vec<String> = records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Durable(Fact::TaskStarted(task)) => Some(format!("TaskStarted({})", task.tool)),
            SessionRecord::Durable(Fact::TaskSettled { ids }) => Some(format!("TaskSettled x{}", ids.len())),
            SessionRecord::Item(Item::ToolResult { id, .. }) => Some(format!("ToolResult({id})")),
            _ => None,
        })
        .collect();
    eprintln!("AUDIT-G2 journal order: {facts:?}");
    let started = session.started();
    assert_eq!(started.len(), 1, "{started:?}");
    let handle = started[0].id.clone();
    let live = agent.tasks().parse_public_id(&handle).unwrap();
    eprintln!(
        "AUDIT-G2 live state of the task: {:?}; journal fold says open: {}",
        agent.tasks().state(live),
        session.open(&handle)
    );
    assert_eq!(agent.tasks().state(live), Some(crate::task::State::Cancelled));
    assert!(session.open(&handle), "cancelled live, open for ever in the journal");
    eprintln!(
        "AUDIT-G2 needs_work_at (keeps the journal in the working index): {}",
        Durable::fold(&records).needs_work_at(&session.path)
    );

    // A restart reports the cancelled task as lost.
    drop(agent);
    let (mut next, provider) = session.agent(vec![vec![Item::assistant("noted")]]);
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&handle).unwrap();
    eprintln!("AUDIT-G2 after restart the cancelled task is: {:?}", next.tasks().state(id));
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());
    let (_, notice) = seen(&provider);
    eprintln!("AUDIT-G2 notice after restart: {notice}");
    assert!(notice.contains(crate::durable::TASK_LOST), "{notice}");
}
