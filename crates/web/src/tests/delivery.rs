use super::*;
use bruh_core::tool::{Async, Concurrency, ToolDef};
use tokio::sync::{Notify, Semaphore};

struct InlineWork {
    entered: Notify,
    release: Semaphore,
}
#[async_trait]
impl Tool for InlineWork {
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        self.entered.notify_one();
        self.release.acquire().await.unwrap().forget();
        ToolOut::ok("inline complete")
    }
}

#[tokio::test]
async fn child_reply_wakes_idle_root_once_without_task_notifications() {
    let work = Arc::new(InlineWork {
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let (_dir, server, _) = fixture_using(
        json!([
            {"calls":[{"id":"create","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"work\"}}"}]},
            {"text":"root is idle"},
            {"text":"root received reply"},
            {"agent":"helper","calls":[{"id":"barrier","name":"inline","args":"{}"}]},
            {"agent":"helper","text":"unique child result"}
        ]),
        true,
        Some((
            work.clone(),
            ToolDef {
                name: "inline".into(),
                description: "child barrier".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
                doc: None,
            },
        )),
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "delegate").await;
    let mut seen = until(&mut tab, turn_ended("root")).await;
    tokio::time::timeout(Duration::from_secs(5), work.entered.notified())
        .await
        .unwrap();
    assert!(
        entries(&seen, "root")
            .iter()
            .any(|e| e["message"]["text"] == "root is idle")
    );
    work.release.add_permits(1);
    seen.extend(until(&mut tab, turn_ended("root")).await);
    let root = entries(&seen, "root");
    let replies: Vec<_> = root
        .iter()
        .filter(|e| {
            e["message"]["text"] == "[reply from helper to #1]\nunique child result"
                && e["message"]["sender"]["header"] == "[reply from helper to #1]\n"
        })
        .collect();
    assert_eq!(replies.len(), 1, "{seen:#?}");
    assert_eq!(replies[0]["message"]["origin"], "ORIGIN_AGENT");
    assert!(
        root.iter()
            .any(|e| e["message"]["text"] == "root received reply")
    );
    assert!(
        !root
            .iter()
            .any(|e| e["message"]["origin"] == "ORIGIN_RUNTIME"),
        "no task notification: {seen:#?}"
    );
    server.close().await;
}

async fn delivery_reconnect(child: bool) {
    let work = Arc::new(InlineWork {
        entered: Notify::new(),
        release: Semaphore::new(0),
    });
    let target = if child { "helper" } else { "root" };
    let script_target = child.then_some("helper");
    let mut steps = vec![
        json!({"agent":script_target,"calls":[{"id":"inline","name":"inline","args":"{}"}]}),
        json!({"agent":script_target,"text":"received queued input"}),
    ];
    if child {
        steps.extend([
            json!({"calls":[{"id":"child","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"start\"}}"}]}),
            json!({"text":"root complete"}),
        ]);
    }
    let (_dir, server, _) = fixture_using(
        json!(steps),
        child,
        Some((
            work.clone(),
            ToolDef {
                name: "inline".into(),
                description: "non-detachable barrier".into(),
                parameters: json!({"type":"object"}),
                asyncness: Async::Never,
                concurrency: Concurrency::Parallel,
                doc: None,
            },
        )),
    );
    let id = create(&server).await;
    let conversation = server.hub.live(&id).unwrap();
    let (_, mut live) = conversation.watch();
    send(&server, &id, "start").await;
    tokio::time::timeout(Duration::from_secs(5), work.entered.notified())
        .await
        .unwrap();
    ok(
        &server,
        "Send",
        json!({"conversationId":id,"agent":target,"text":"queued unique body"}),
    )
    .await;
    // Reconnect before display events have necessarily caught up: snapshot
    // reads the owning inbox rather than reconstructing delivery from bubbles.
    let (snapshot, mut updates) = conversation.watch();
    let snapshot = serde_json::to_value(snapshot).unwrap();
    let agent = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["status"]["name"] == target)
        .unwrap();
    let delivery = &agent["delivery"];
    let queued = delivery["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["preview"] == "queued unique body")
        .unwrap();
    assert_eq!(queued["state"], "STATE_QUEUED");
    assert!(
        queued["status"]
            .as_str()
            .unwrap()
            .contains("non-yieldable admission/execution")
    );
    assert!(
        delivery["waits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["kind"] == "KIND_TOOL" && w["callId"] == "inline")
    );
    assert!(
        !agent["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["message"]["text"] == "queued unique body")
    );
    let input_id = queued["id"].clone();
    let owner = delivery["owner"].clone();
    work.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = updates.recv().await.unwrap();
            let value = serde_json::to_value(event.as_ref()).unwrap();
            if value["agent"]["agent"] == target
                && value["agent"]["entry"]["message"]["text"] == "received queued input"
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let (snapshot, _) = conversation.watch();
    let snapshot = serde_json::to_value(snapshot).unwrap();
    let agent = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["status"]["name"] == target)
        .unwrap();
    let delivery = &agent["delivery"];
    assert_eq!(delivery["owner"], owner);
    let input = delivery["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == input_id)
        .unwrap();
    assert_eq!(input["state"], "STATE_SUBMITTED");
    assert!(input.get("preview").is_none_or(|p| p == ""));
    assert!(
        input["status"]
            .as_str()
            .unwrap()
            .contains("not a read receipt")
    );
    assert_eq!(
        agent["transcript"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["message"]["text"] == "queued unique body")
            .count(),
        1
    );
    let mut known = std::collections::HashSet::from(["root".to_string()]);
    while let Ok(event) = live.try_recv() {
        let value = serde_json::to_value(event.as_ref()).unwrap();
        if let Some(name) = value["agent"]["agent"].as_str() {
            if value["agent"]["status"].is_object() {
                known.insert(name.to_string());
            }
            if value["agent"]["delivery"].is_object() {
                assert!(
                    known.contains(name),
                    "diagnostics arrived before the agent existed: {name}"
                );
            }
        }
    }
    server.hub.suspend_all().await;
}

#[tokio::test]
async fn delivery_root_reconnect_distinguishes_queued_from_submitted() {
    delivery_reconnect(false).await;
}

#[tokio::test]
async fn delivery_child_reconnect_uses_child_authority_and_no_duplicate_preview() {
    delivery_reconnect(true).await;
}
