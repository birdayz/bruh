use super::*;
use crate::delivery::{State as DeliveryState, WaitKind};
use crate::plugin::PluginInput;
use futures_util::FutureExt;
use tokio::sync::{Notify, oneshot};

const ADDITIONS: [&str; 3] = [
    "first queued message",
    "prepared human message",
    "last queued message",
];

struct HeldWork {
    release: Mutex<Option<oneshot::Receiver<()>>>,
    started: Arc<Notify>,
    executions: Arc<AtomicUsize>,
}

impl HeldWork {
    fn definition() -> ToolDef {
        ToolDef {
            name: "held_work".into(),
            description: "Barrier-controlled detachable work.".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            asyncness: Async::Sometimes,
            concurrency: Concurrency::Parallel,
        }
    }

    fn execution(&self) -> impl std::future::Future<Output = Done> + Send + use<> {
        let release = self.release.lock().unwrap().take().unwrap();
        let started = self.started.clone();
        let executions = self.executions.clone();
        async move {
            executions.fetch_add(1, Ordering::SeqCst);
            started.notify_one();
            release.await.unwrap();
            Done::ok("owned work completed")
        }
    }
}

#[async_trait]
impl Tool for HeldWork {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::foreground(self.execution())
    }
}

struct AwaitHeld;

#[async_trait]
impl crate::execution::Coordinator for AwaitHeld {
    async fn execute(
        &self,
        _: serde_json::Value,
        host: Arc<dyn crate::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        host.call("held_work", serde_json::json!({})).await
    }
}

#[async_trait]
impl Tool for AwaitHeld {
    fn coordinator(&self) -> Option<&dyn crate::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        unreachable!()
    }
}

#[tokio::test]
async fn human_input_gets_one_script_receipt_then_completion_of_the_same_work() {
    let provider = Script::new(vec![
        vec![call("script-call", "script", "{}")],
        vec![Item::assistant("responded to queued input")],
        vec![Item::assistant("received completion")],
    ]);
    let (release, pending) = oneshot::channel();
    let work = Arc::new(HeldWork {
        release: Mutex::new(Some(pending)),
        started: Arc::new(Notify::new()),
        executions: Arc::new(AtomicUsize::new(0)),
    });
    let tools = Registry::new();
    tools
        .register(work.clone(), HeldWork::definition())
        .unwrap();
    let mut definition = HeldWork::definition();
    definition.name = "script".into();
    tools.register(Arc::new(AwaitHeld), definition).unwrap();
    let mut agent = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let inbox = agent.inbox();
    let (tx, _rx) = crate::event::channel();
    let (ran, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(agent.run("start", &tx), async {
            work.started.notified().await;
            queue_human_messages(&inbox);
        })
    })
    .await
    .expect("human input did not release the script wait");
    ran.unwrap();
    let request = provider.request(1);
    assert_eq!(
        kinds(&request),
        ["user", "call", "result", "user", "user", "user"]
    );
    let Item::ToolResult {
        id,
        output,
        is_error: false,
        ..
    } = &request[2]
    else {
        panic!()
    };
    assert_eq!(id, "script-call");
    let receipt: serde_json::Value = serde_json::from_str(output).unwrap();
    let handle = receipt["future_id"].as_str().unwrap();
    let tasks = agent.tasks().clone();
    let task = tasks.parse_public_id(handle).unwrap();
    assert_eq!(tasks.state(task), Some(task::State::Running));
    let mut changes = tasks.subscribe_changes();
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !tasks.notification_eligible(task) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(agent.run_pending(&tx).await.unwrap());
    let final_request = provider.request(2);
    assert!(
        matches!(final_request.last(), Some(Item::Message { text, .. }) if text.contains(handle))
    );
    assert_eq!(
        final_request
            .iter()
            .filter(|item| matches!(item, Item::ToolResult { .. }))
            .count(),
        1
    );
    assert!(encode(&final_request).is_unchanged());
    assert!(
        tasks
            .collect_now(task)
            .text
            .contains("owned work completed")
    );
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
}

fn queue_human_messages(inbox: &Inbox) {
    inbox.push_user(ADDITIONS[0]);
    inbox.push_plugin(PluginInput::new(ADDITIONS[1], vec![]));
    inbox.push_user(ADDITIONS[2]);
}

fn assert_human_messages_are_unaccepted(inbox: &Inbox, rx: &mut EventRx) {
    let snapshot = inbox.delivery();
    let additions: Vec<_> = snapshot
        .inputs
        .iter()
        .filter(|input| ADDITIONS.contains(&input.preview.as_str()))
        .collect();
    assert_eq!(additions.len(), ADDITIONS.len());
    for (input, expected) in additions.into_iter().zip(ADDITIONS) {
        assert_eq!(input.preview, expected);
        assert_eq!(input.origin, None);
        assert_eq!(input.state, DeliveryState::Queued);
        assert_eq!(input.record, None);
        assert_eq!(input.request, None);
    }
    assert!(
        !std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
            event,
            Event::Item(Item::Message { text, .. }) if ADDITIONS.contains(&text.as_str())
        ))
    );
}

async fn human_messages_wait_for_work(collect: bool, before_admission: bool) {
    let script = Script::new(vec![]);
    let provider = Arc::new(ControlledProvider {
        script: script.clone(),
        started: Notify::new(),
        release: Notify::new(),
    });
    let (release, pending) = oneshot::channel();
    let work = Arc::new(HeldWork {
        release: Mutex::new(Some(pending)),
        started: Arc::new(Notify::new()),
        executions: Arc::new(AtomicUsize::new(0)),
    });
    let tools = Registry::new();
    tools
        .register(work.clone(), HeldWork::definition())
        .unwrap();
    let mut agent = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let tasks = agent.tasks().clone();
    let operation = if collect {
        let id = tasks.spawn("held_work", "{}", work.execution());
        call(
            "work",
            "tasks",
            &serde_json::json!({"action": "collect", "id": tasks.public_id(id)}).to_string(),
        )
    } else {
        call("work", "held_work", "{}")
    };
    script.steps.lock().unwrap().extend([
        vec![operation],
        vec![Item::assistant("used the result and queued messages")],
    ]);
    let inbox = agent.inbox();
    let (tx, mut rx) = crate::event::channel();
    let mut run = Box::pin(agent.run("start", &tx));

    // The first provider response is held, so this branch exercises input that
    // already exists when the returned call establishes its foreground wait.
    assert!(run.as_mut().now_or_never().is_none());
    assert_eq!(script.requests(), 0);
    if before_admission {
        queue_human_messages(&inbox);
        assert_human_messages_are_unaccepted(&inbox, &mut rx);
    }
    provider.release.notify_one();
    tokio::select! {
        biased;
        result = &mut run => panic!("work ended before its release: {result:?}"),
        _ = work.started.notified() => {},
    }
    // A collected operation may have started before the tool invocation's
    // admission task finishes. Drive that admission until its observer exists.
    let operation_id =
        loop {
            if let Some(wait) = inbox.delivery().waits.iter().find(|wait| {
                wait.kind == WaitKind::Observer && wait.call_id.as_deref() == Some("work")
            }) {
                break wait.operation_id.unwrap();
            }
            tokio::select! {
                biased;
                result = &mut run => panic!("observation ended before its release: {result:?}"),
                event = rx.recv() => assert!(event.is_some(), "event stream ended"),
            }
        };
    assert_eq!(script.requests(), 1);
    if !before_admission {
        queue_human_messages(&inbox);
    }

    // Poll the complete agent loop after enqueueing, not just the inbox. An
    // erroneous human-triggered handoff would reach the second scripted request.
    assert!(
        run.as_mut().now_or_never().is_none(),
        "human input released the foreground observation"
    );
    assert_eq!(script.requests(), 1, "human input started another request");
    assert_human_messages_are_unaccepted(&inbox, &mut rx);
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
    assert_eq!(tasks.state(operation_id), Some(task::State::Running));

    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), run)
        .await
        .expect("completed work did not release the agent")
        .unwrap();
    assert_eq!(script.requests(), 2);
    let request = script.request(1);
    assert_eq!(
        kinds(&request),
        ["user", "call", "result", "user", "user", "user"]
    );
    assert!(matches!(
        &request[2],
        Item::ToolResult { id, output, is_error: false, synthetic: None, .. }
            if id == "work" && output.starts_with("owned work completed")
    ));
    for (item, expected) in request[3..].iter().zip(ADDITIONS) {
        assert_eq!(item, &Item::user(expected));
    }
    assert!(encode(&request).is_unchanged(), "exchange needed repair");
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
    assert_eq!(tasks.running(), 0);
    assert!(
        inbox
            .delivery()
            .inputs
            .iter()
            .filter(|input| input.operation_id.is_none())
            .all(|input| {
                input.state == DeliveryState::Submitted
                    && input.request == Some(if input.preview == "start" { 1 } else { 2 })
            })
    );
}

#[tokio::test]
async fn human_input_waits_for_detachable_foreground_work_before_and_during_observation() {
    for before_admission in [true, false] {
        human_messages_wait_for_work(false, before_admission).await;
    }
}

#[tokio::test]
async fn human_input_waits_for_task_collection_before_and_during_observation() {
    for before_admission in [true, false] {
        human_messages_wait_for_work(true, before_admission).await;
    }
}
