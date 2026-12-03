//! No wall-clock sleep arranges ownership transitions: the operation stays
//! blocked until the test explicitly releases it or closes its runtime owner.

use super::*;
use bruh_core::tool::{Async, Concurrency, Done, ToolDef};
use tokio::sync::{Notify, Semaphore, broadcast};

pub(super) struct HeldWork {
    pub(super) release: Arc<Semaphore>,
    pub(super) started: Notify,
    dropped: Arc<Notify>,
    pub(super) executions: AtomicUsize,
}

struct DropSignal(Arc<Notify>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl HeldWork {
    pub(super) fn new() -> Self {
        Self {
            release: Arc::new(Semaphore::new(0)),
            started: Notify::new(),
            dropped: Arc::new(Notify::new()),
            executions: AtomicUsize::new(0),
        }
    }

    pub(super) fn definition() -> ToolDef {
        ToolDef {
            name: "held_work".into(),
            description: "Barrier-controlled owned work for scheduling tests.".into(),
            parameters: json!({"type":"object","properties":{}}),
            asyncness: Async::Sometimes,
            concurrency: Concurrency::Parallel,
        }
    }
}

#[async_trait]
impl Tool for HeldWork {
    async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
        self.executions.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        let release = self.release.clone();
        let signal = DropSignal(self.dropped.clone());
        let work = async move {
            let _signal = signal;
            let _permit = release.acquire().await.unwrap();
            Done::ok("owned work completed")
        };
        if args["background"] == true {
            ToolOut::deferred(work)
        } else {
            ToolOut::foreground(work)
        }
    }
}

/// Observe the stream without counting as an attached browser: the idle reaper
/// is exercised with zero watchers, not accidentally held off by this test.
async fn idle_after(
    updates: &mut broadcast::Receiver<Arc<crate::proto::bruh::web::v1::WatchResponse>>,
    target: &str,
    text: &str,
    steps: u64,
    require_root_idle: bool,
) -> Vec<Value> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut seen = Vec::new();
        let (mut message, mut idle, mut root_idle) = (false, false, !require_root_idle);
        while !message || !idle || !root_idle {
            let event = updates.recv().await.unwrap();
            let value = serde_json::to_value(event.as_ref()).unwrap();
            let agent = &value["agent"];
            if agent["agent"] == target {
                message |= agent["entry"]["message"]["text"] == text;
                idle |= agent["status"]["state"] == "AGENT_STATE_IDLE"
                    && agent["status"]["cost"]["steps"]
                        .as_u64()
                        .is_some_and(|n| n >= steps);
            }
            root_idle |= agent["agent"] == "root" && agent.get("turnEnded").is_some();
            seen.push(value);
        }
        seen
    })
    .await
    .unwrap_or_else(|_| panic!("{target} did not reach {text:?} at step {steps}"))
}

async fn owned_work_survives_idle(child: bool, shutdown: bool) {
    let target = if child { "helper" } else { "root" };
    let script_target = child.then_some("helper");
    let work = Arc::new(HeldWork::new());
    // These tests exercise idle ownership, not human input as a handoff trigger.
    let mut steps = vec![
        json!({"agent":script_target,"calls":[{"id":"work","name":"held_work","args":"{\"background\":true}"}]}),
        json!({"agent":script_target,"text":"observation released"}),
        json!({"agent":script_target,"text":"completion noticed"}),
        json!({"agent":script_target,"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"work"}]}),
        json!({"agent":script_target,"text":"result collected"}),
    ];
    if child {
        steps.extend([
            json!({"calls":[{"id":"child","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"own some work\"}}"}]}),
            json!({"text":"root idle"}),
        ]);
    }
    let (_dir, server, closed) = fixture_using(
        json!(steps),
        child,
        Some((work.clone(), HeldWork::definition())),
    );
    let id = create(&server).await;
    let conversation = server.hub.live(&id).unwrap();
    let (_, mut updates) = conversation.watch();
    send(&server, &id, "start").await;
    tokio::time::timeout(Duration::from_secs(5), work.started.notified())
        .await
        .unwrap();
    let seen = idle_after(&mut updates, target, "observation released", 2, true).await;
    let results = entries(&seen, target);
    let receipt = results
        .iter()
        .find(|entry| entry["toolResult"]["id"] == "work")
        .unwrap();
    let receipt: Value =
        serde_json::from_str(receipt["toolResult"]["output"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["reason"], "background");
    let handle = receipt["future_id"].as_str().unwrap();
    let (owner, local) = handle.split_once(':').unwrap();
    assert!(uuid::Uuid::parse_str(owner).is_ok());
    assert_eq!(local, "1");
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
    assert!(!conversation.idle_for(Duration::ZERO));
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(
        closed.load(Ordering::SeqCst),
        0,
        "idle model lost running work"
    );

    if !shutdown {
        work.release.add_permits(1);
        idle_after(&mut updates, target, "completion noticed", 3, false).await;
        assert!(!conversation.idle_for(Duration::ZERO));
        server.hub.reap(Duration::ZERO).await;
        assert_eq!(
            closed.load(Ordering::SeqCst),
            0,
            "uncollected result was discarded"
        );
        ok(
            &server,
            "Send",
            json!({"conversationId":id,"agent":target,"text":"collect it"}),
        )
        .await;
        let seen = idle_after(&mut updates, target, "result collected", 5, false).await;
        assert!(
            entries(&seen, target).iter().any(|entry| {
                entry["toolResult"]["id"] == "collect"
                    && entry["toolResult"]["output"]
                        .as_str()
                        .is_some_and(|s| s.contains("owned work completed"))
                    && entry["toolResult"]["isError"] != true
            }),
            "{seen:#?}"
        );
        assert!(conversation.idle_for(Duration::ZERO));
        server.hub.reap(Duration::ZERO).await;
        assert_eq!(
            closed.load(Ordering::SeqCst),
            1,
            "collected work pinned the conversation"
        );
    }
    server.close().await;
    tokio::time::timeout(Duration::from_secs(5), work.dropped.notified())
        .await
        .expect("shutdown orphaned owned work");
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert_eq!(work.executions.load(Ordering::SeqCst), 1);
}

/// The next task list published that `accept` takes, as JSON.
async fn task_list_where(
    updates: &mut broadcast::Receiver<Arc<crate::proto::bruh::web::v1::WatchResponse>>,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = updates.recv().await.unwrap();
            let value = serde_json::to_value(event.as_ref()).unwrap();
            if let Some(list) = value.get("taskList")
                && accept(list)
            {
                return list.clone();
            }
        }
    })
    .await
    .expect("no such task list was published")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchers_see_the_root_tasks_with_what_started_them() {
    let work = Arc::new(HeldWork::new());
    let steps = json!([
        {"calls":[{"id":"work","name":"held_work","args":"{\"background\":true,\"label\":\"dev server\"}"}]},
        {"text":"started"},
        {"text":"completion noticed"},
    ]);
    let (_dir, server, _closed) =
        fixture_using(steps, false, Some((work.clone(), HeldWork::definition())));
    let id = create(&server).await;
    let conversation = server.hub.live(&id).unwrap();
    let (snapshot, mut updates) = conversation.watch();
    assert!(snapshot.task_list.tasks.is_empty());
    send(&server, &id, "start").await;
    let list = task_list_where(&mut updates, |list| {
        list["tasks"][0]["state"] == "TASK_STATE_KIND_RUNNING"
    })
    .await;
    let task = &list["tasks"][0];
    assert_eq!(task["id"], "1");
    assert_eq!(task["tool"], "held_work");
    assert!(
        task["args"].as_str().unwrap().contains("dev server"),
        "{list}"
    );
    assert_eq!(task.get("ready"), None, "{list}");

    work.release.add_permits(1);
    task_list_where(&mut updates, |list| {
        list["tasks"][0]["state"] == "TASK_STATE_KIND_FINISHED" && list["tasks"][0]["ready"] == true
    })
    .await;
    // One who starts watching now is shown the same list.
    let (snapshot, _) = conversation.watch();
    let snapshot = serde_json::to_value(&snapshot).unwrap();
    let tasks = &snapshot["taskList"]["tasks"];
    assert_eq!(tasks.as_array().map(Vec::len), Some(1), "{snapshot}");
    assert_eq!(tasks[0]["state"], "TASK_STATE_KIND_FINISHED");
    server.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn root_and_child_operations_survive_idle_reaping_until_collected() {
    for child in [false, true] {
        owned_work_survives_idle(child, false).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_reaps_root_and_child_operations_after_handoff() {
    for child in [false, true] {
        owned_work_survives_idle(child, true).await;
    }
}
