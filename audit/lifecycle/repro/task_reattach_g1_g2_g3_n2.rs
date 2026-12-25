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
    // On one line, so that a filter on the prefix keeps all of it.
    eprintln!("AUDIT-G2 notice after restart: {}", notice.replace('\n', " | "));
    assert!(notice.contains(crate::durable::TASK_LOST), "{notice}");
}

/// A journal that also records, at each batch, whether a spool still exists.
struct Probed {
    path: PathBuf,
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
    spool: PathBuf,
    seen: Arc<Mutex<Vec<bool>>>,
}

impl SessionWriter for Probed {
    fn path(&self) -> &Path {
        &self.path
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        self.seen.lock().unwrap().push(self.spool.exists());
        self.batches.lock().unwrap().push(records.to_vec());
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
    fn set_working(&mut self, _working: bool) -> Result<()> {
        Ok(())
    }
}

/// G3: one response with an unrelated call and a `tasks collect`. The batch of
/// the unrelated call journals the task's `TaskSettled` and removes its spool;
/// the collected output is only in the collect's result, committed afterwards.
#[tokio::test]
async fn audit_g3_a_collected_task_is_settled_before_the_collecting_result_is_journaled() {
    let session = Session::new();
    let (first, ids) = session.first_run("echo precious-output", false).await;
    let bash = ids[0].clone();
    let spool = session.spool("c1");
    eventually("the command never finished", || spool.join("exit").exists()).await;
    drop(first);

    // The successor: its journal writer notes, at every batch, whether the
    // task's spool is still there.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tools = crate::tools::builtin();
    let provider = Script::new(vec![
        vec![bash_call("x1", "true", false), collect_call("x2", &bash)],
        vec![Item::assistant("collected")],
    ]);
    let before = session.batches.lock().unwrap().len();
    let mut next = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: session.cwd.clone(),
        },
    )
    .with_session(Box::new(Probed {
        path: session.path.clone(),
        batches: session.batches.clone(),
        spool: spool.clone(),
        seen: seen.clone(),
    }));
    next.recover(session.records()).unwrap();
    let id = next.tasks().parse_public_id(&bash).unwrap();
    eventually("the recorded result never arrived", || {
        next.tasks().state(id) == Some(crate::task::State::Finished)
    })
    .await;
    let (tx, _rx) = crate::event::channel();
    assert!(next.run_pending(&tx).await.unwrap());

    let batches = session.batches.lock().unwrap().clone();
    let seen = seen.lock().unwrap().clone();
    let has = |batch: &Vec<SessionRecord>, call: &str| {
        batch.iter().any(
            |record| matches!(record, SessionRecord::Item(Item::ToolResult { id, .. }) if id == call),
        )
    };
    let settled = |batch: &Vec<SessionRecord>| {
        batch
            .iter()
            .any(|record| matches!(record, SessionRecord::Durable(Fact::TaskSettled { .. })))
    };
    let x1 = batches.iter().position(|b| has(b, "x1")).expect("x1's batch");
    let x2 = batches.iter().position(|b| has(b, "x2")).expect("x2's batch");
    eprintln!(
        "AUDIT-G3 batch of x1 = #{x1} (TaskSettled in it: {}), batch of x2 (the collect) = #{x2} (TaskSettled in it: {})",
        settled(&batches[x1]),
        settled(&batches[x2])
    );
    eprintln!(
        "AUDIT-G3 spool existed when x1's batch was written: {}; when x2's batch was written: {}",
        seen[x1 - before],
        seen[x2 - before]
    );
    assert!(x1 < x2);
    assert!(settled(&batches[x1]), "TaskSettled rode the unrelated call's batch");
    assert!(seen[x1 - before], "the spool was there before");
    assert!(!seen[x2 - before], "the spool was removed before the collect's result was journaled");

    // A crash between the two batches: the journal ends with x1's batch.
    drop(next);
    let crashed: Vec<SessionRecord> = batches[..=x1].concat();
    let fold = Durable::fold(&crashed);
    eprintln!(
        "AUDIT-G3 after a crash between the batches: task open in the journal: {}, spool exists: {}",
        fold.tasks.iter().any(|open| open.task.id == bash),
        spool.exists()
    );
    let (mut recovered, _) = session.agent(vec![vec![Item::assistant("noted")]]);
    recovered.recover(crashed).unwrap();
    eprintln!(
        "AUDIT-G3 the recovered agent resolves the task's handle to: {:?}",
        recovered.tasks().parse_public_id(&bash)
    );
    let answered: Vec<String> = recovered
        .items()
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { id, output, .. } if id == "x2" => Some(output.clone()),
            _ => None,
        })
        .collect();
    eprintln!("AUDIT-G3 recovery's answer to the collect call x2: {answered:?}");
    assert!(!answered.iter().any(|o| o.contains("precious-output")));
}

/// What a tool sees when it starts a process: in `run` itself (`in_run`), or
/// in the work it hands back (`deferred`).
struct StartsAProcess {
    in_run: bool,
    table: crate::process::Scope,
    seen: Arc<Mutex<Vec<(bool, bool, bool)>>>,
}

async fn start_and_look(
    table: crate::process::Scope,
    seen: Arc<Mutex<Vec<(bool, bool, bool)>>>,
    in_run: bool,
) -> Done {
    let mut cmd = tokio::process::Command::new("sleep");
    cmd.arg("5");
    crate::process::isolate(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let group = crate::process::Group::adopt(child.id());
    let pgid = group.pgid().unwrap();
    seen.lock().unwrap().push((
        in_run,
        table.groups().contains(&pgid),
        crate::process::Scope::root().groups().contains(&pgid),
    ));
    drop(group);
    let _ = child.wait().await;
    Done::ok("looked")
}

#[async_trait]
impl Tool for StartsAProcess {
    async fn run(&self, _args: serde_json::Value, _ctx: &ToolCtx) -> ToolOut {
        if self.in_run {
            ToolOut::Done(start_and_look(self.table.clone(), self.seen.clone(), true).await)
        } else {
            ToolOut::foreground(start_and_look(self.table.clone(), self.seen.clone(), false))
        }
    }
}

/// N2: a process a tool starts inside `Tool::run` is adopted into the root
/// scope only; one started by the work it hands back is in the agent's scope.
#[tokio::test]
async fn audit_n2_a_process_started_inside_run_is_not_in_the_agents_scope() {
    let session = Session::new();
    let (mut agent, _) = session.agent(vec![
        vec![call("p1", "inrun", "{}"), call("p2", "deferred", "{}")],
        vec![Item::assistant("looked")],
    ]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let table = agent.tasks().scope().clone();
    for (name, in_run) in [("inrun", true), ("deferred", false)] {
        agent
            .tool_registry()
            .register(
                Arc::new(StartsAProcess {
                    in_run,
                    table: table.clone(),
                    seen: seen.clone(),
                }),
                definition(name, Async::Never),
            )
            .unwrap();
    }
    let (tx, _rx) = crate::event::channel();
    agent.run("go", &tx).await.unwrap();
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    for (in_run, in_table, in_root) in &seen {
        eprintln!(
            "AUDIT-N2 process started {}: in the agent's scope: {in_table}; in the root scope: {in_root}",
            if *in_run { "inside Tool::run" } else { "by deferred work" }
        );
    }
    assert_eq!(seen, vec![(false, true, true), (true, false, true)]);
}
