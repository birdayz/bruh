use super::*;
use crate::item::MessageOrigin;
use crate::task::State as TaskState;
use crate::tool::Done;
use futures_util::FutureExt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::sync::{Semaphore, mpsc};

struct GatedWork {
    gates: Vec<Arc<Semaphore>>,
    entered: mpsc::UnboundedSender<usize>,
    cancelled: Arc<AtomicUsize>,
}

struct Cancellation {
    count: Arc<AtomicUsize>,
    completed: bool,
}

impl Cancellation {
    fn complete(&mut self) {
        self.completed = true;
    }
}

impl Drop for Cancellation {
    fn drop(&mut self) {
        if !self.completed {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl Tool for GatedWork {
    async fn run(&self, args: serde_json::Value, _: &ToolCtx) -> ToolOut {
        let index = args["index"].as_u64().unwrap() as usize;
        let gate = self.gates[index].clone();
        let entered = self.entered.clone();
        let mut cancellation = Cancellation {
            count: self.cancelled.clone(),
            completed: false,
        };
        let work = async move {
            entered.send(index).unwrap();
            gate.acquire().await.unwrap().forget();
            cancellation.complete();
            Done::ok(format!("completed work {index}"))
        };
        if args["background"].as_bool().unwrap_or(false) {
            ToolOut::deferred(work)
        } else {
            ToolOut::foreground(work)
        }
    }
}

struct Harness {
    agent: Agent,
    gates: Vec<Arc<Semaphore>>,
    entered: mpsc::UnboundedReceiver<usize>,
    cancelled: Arc<AtomicUsize>,
}

fn harness(provider: Arc<Script>, count: usize, concurrency: Concurrency) -> Harness {
    let gates: Vec<_> = (0..count).map(|_| Arc::new(Semaphore::new(0))).collect();
    let (entered, events) = mpsc::unbounded_channel();
    let cancelled = Arc::new(AtomicUsize::new(0));
    let tools = crate::mock::tools();
    tools
        .register(
            Arc::new(GatedWork {
                gates: gates.clone(),
                entered,
                cancelled: cancelled.clone(),
            }),
            ToolDef {
                name: "gated-work".into(),
                description: "Controlled owned work".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"index":{"type":"integer"}},
                    "required":["index"],
                    "additionalProperties":false,
                }),
                asyncness: Async::Sometimes,
                concurrency,
            },
        )
        .unwrap();
    Harness {
        agent: Agent::new(
            provider,
            tools,
            ToolCtx {
                cwd: std::env::temp_dir(),
            },
        ),
        gates,
        entered: events,
        cancelled,
    }
}

fn queue_input(inbox: &Inbox, origin: Option<MessageOrigin>, text: &str) {
    if origin.is_none() {
        inbox.push_user(text);
    } else {
        inbox.push_plugin(crate::plugin::PluginInput {
            origin,
            ..crate::plugin::PluginInput::new(text, Vec::new())
        });
    }
}

async fn wait_entered(
    mut run: Pin<&mut impl Future<Output = Result<()>>>,
    entered: &mut mpsc::UnboundedReceiver<usize>,
) -> usize {
    tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            index = entered.recv() => index.expect("work entry channel closed"),
            result = &mut run => panic!("run ended before work started: {result:?}"),
        }
    })
    .await
    .expect("work did not start")
}

async fn stays_foreground(
    mut run: Pin<&mut impl Future<Output = Result<()>>>,
    provider: &Script,
    requests: usize,
) {
    tokio::select! {
        result = &mut run => panic!(
            "foreground released for queued input: {result:?}; provider requests: {:?}",
            provider.seen.lock().unwrap(),
        ),
        _ = tokio::time::sleep(Duration::from_millis(20)) => {},
    }
    assert_eq!(
        provider.requests(),
        requests,
        "queued input started an early provider request"
    );
}

fn real_result(request: &[Item], id: &str, expected: &str) -> usize {
    let results: Vec<_> = request
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            Item::ToolResult {
                id: result_id,
                output,
                is_error,
                synthetic,
                ..
            } if result_id == id => {
                assert!(!is_error, "{output}");
                assert_eq!(*synthetic, None);
                assert!(
                    output.starts_with(expected),
                    "expected completed work, got {output}"
                );
                Some(index)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        1,
        "invocation must have exactly one real result"
    );
    results[0]
}

fn input_index(request: &[Item], expected: &str) -> usize {
    request
        .iter()
        .position(|item| {
            matches!(item,
                Item::Message { role: Role::User, text, .. } if text == expected
            )
        })
        .expect("queued input missing from next provider request")
}

#[tokio::test]
async fn foreground_provider_queued_feedback_waits_for_real_result() {
    for origin in [
        Some(MessageOrigin::Agent),
        Some(MessageOrigin::Runtime),
        None,
    ] {
        let provider = Script::new(vec![
            vec![call("foreground", "gated-work", r#"{"index":0}"#)],
            vec![Item::assistant("done")],
        ]);
        let mut h = harness(provider.clone(), 1, Concurrency::Parallel);
        let inbox = h.agent.inbox();
        let (tx, _rx) = crate::event::channel();
        let mut run = Box::pin(h.agent.run("start", &tx));
        assert_eq!(wait_entered(run.as_mut(), &mut h.entered).await, 0);
        queue_input(&inbox, origin, "queued mid-call input");
        stays_foreground(run.as_mut(), &provider, 1).await;
        assert_eq!(h.cancelled.load(Ordering::SeqCst), 0);
        h.gates[0].add_permits(1);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
        let request = provider.request(1);
        assert!(
            real_result(&request, "foreground", "completed work 0")
                < input_index(&request, "queued mid-call input")
        );
        assert_eq!(provider.requests(), 2);
        assert_eq!(h.cancelled.load(Ordering::SeqCst), 0);
        assert!(h.entered.try_recv().is_err(), "work executed twice");
    }
}

#[tokio::test]
async fn foreground_provider_background_completion_waits_for_real_result() {
    let provider = Script::new(vec![
        vec![call("foreground", "gated-work", r#"{"index":0}"#)],
        vec![Item::assistant("done")],
    ]);
    let mut h = harness(provider.clone(), 1, Concurrency::Parallel);
    let tasks = h.agent.tasks().clone();
    let (tx, _rx) = crate::event::channel();
    let mut run = Box::pin(h.agent.run("start", &tx));
    assert_eq!(wait_entered(run.as_mut(), &mut h.entered).await, 0);
    let unrelated = tasks.spawn("earlier-background", "{}", async {
        Done::ok("background finished")
    });
    let mut changes = tasks.subscribe_changes();
    tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.state(unrelated) != Some(TaskState::Finished) {
            tokio::select! {
                result = &mut run => panic!("background completion released foreground: {result:?}"),
                _ = changes.changed() => {},
            }
        }
    }).await.unwrap();
    stays_foreground(run.as_mut(), &provider, 1).await;
    h.gates[0].add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap();
    let request = provider.request(1);
    let result = real_result(&request, "foreground", "completed work 0");
    let notice = request
        .iter()
        .position(|item| {
            matches!(item,
                Item::Message { origin: Some(MessageOrigin::Runtime), text, .. }
                    if text.contains(&tasks.public_id(unrelated))
            )
        })
        .expect("background completion missing from next request");
    assert!(result < notice);
    assert_eq!(
        tasks.wait_result(unrelated).await.text,
        "background finished"
    );
    assert!(
        !h.agent.run_pending(&tx).await.unwrap(),
        "stale completion started another request"
    );
}

#[tokio::test]
async fn foreground_provider_entire_response_batch_settles_before_queued_input() {
    const N: usize = 6;
    for concurrency in [Concurrency::Parallel, Concurrency::Exclusive] {
        let calls = (0..N)
            .map(|index| {
                call(
                    &format!("call-{index}"),
                    "gated-work",
                    &format!(r#"{{"index":{index}}}"#),
                )
            })
            .collect();
        let provider = Script::new(vec![calls, vec![Item::assistant("done")]]);
        let mut h = harness(provider.clone(), N, concurrency);
        let inbox = h.agent.inbox();
        let (tx, _rx) = crate::event::channel();
        let mut run = Box::pin(h.agent.run("start", &tx));
        for index in 0..N {
            let entered = wait_entered(run.as_mut(), &mut h.entered).await;
            queue_input(&inbox, Some(MessageOrigin::Agent), &format!("note-{index}"));
            stays_foreground(run.as_mut(), &provider, 1).await;
            h.gates[entered].add_permits(1);
        }
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
        let request = provider.request(1);
        let results: Vec<_> = (0..N)
            .map(|index| {
                real_result(
                    &request,
                    &format!("call-{index}"),
                    &format!("completed work {index}"),
                )
            })
            .collect();
        if concurrency == Concurrency::Exclusive {
            assert!(results.windows(2).all(|pair| pair[0] < pair[1]));
        }
        let notes: Vec<_> = (0..N)
            .map(|index| input_index(&request, &format!("note-{index}")))
            .collect();
        assert!(
            results.iter().all(|result| *result < notes[0]),
            "input split the response batch"
        );
        assert!(notes.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(provider.requests(), 2);
        assert_eq!(h.cancelled.load(Ordering::SeqCst), 0);
        assert!(h.entered.try_recv().is_err());
    }
}

#[tokio::test]
async fn foreground_provider_chained_calls_each_receive_results_before_notifications() {
    const N: usize = 6;
    let mut steps: Vec<_> = (0..N)
        .map(|index| {
            vec![call(
                &format!("call-{index}"),
                "gated-work",
                &format!(r#"{{"index":{index}}}"#),
            )]
        })
        .collect();
    steps.push(vec![Item::assistant("done")]);
    let provider = Script::new(steps);
    let mut h = harness(provider.clone(), N, Concurrency::Parallel);
    let inbox = h.agent.inbox();
    let (tx, _rx) = crate::event::channel();
    let mut run = Box::pin(h.agent.run("start", &tx));
    for index in 0..N {
        assert_eq!(wait_entered(run.as_mut(), &mut h.entered).await, index);
        queue_input(
            &inbox,
            Some(MessageOrigin::Runtime),
            &format!("runtime-{index}"),
        );
        queue_input(
            &inbox,
            Some(MessageOrigin::Agent),
            &format!("agent-{index}"),
        );
        stays_foreground(run.as_mut(), &provider, index + 1).await;
        h.gates[index].add_permits(1);
    }
    tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap();
    for index in 0..N {
        let request = provider.request(index + 1);
        let result = real_result(
            &request,
            &format!("call-{index}"),
            &format!("completed work {index}"),
        );
        let runtime = input_index(&request, &format!("runtime-{index}"));
        let agent = input_index(&request, &format!("agent-{index}"));
        assert!(result < runtime && runtime < agent);
    }
    assert_eq!(provider.requests(), N + 1);
    assert_eq!(h.cancelled.load(Ordering::SeqCst), 0);
    assert!(h.entered.try_recv().is_err());
}

#[tokio::test]
async fn foreground_provider_blocking_collect_does_not_release_for_feedback() {
    let provider = Script::new(vec![]);
    let mut h = harness(provider.clone(), 0, Concurrency::Parallel);
    let gate = Arc::new(Semaphore::new(0));
    let work_gate = gate.clone();
    let tasks = h.agent.tasks().clone();
    let id = tasks.spawn("earlier-background", "{}", async move {
        work_gate.acquire().await.unwrap().forget();
        Done::ok("collected real result")
    });
    let public_id = tasks.public_id(id);
    provider.steps.lock().unwrap().extend([
        vec![call(
            "collect",
            "tasks",
            &serde_json::json!({"action":"collect", "id":public_id}).to_string(),
        )],
        vec![Item::assistant("done")],
    ]);
    let inbox = h.agent.inbox();
    let (tx, _rx) = crate::event::channel();
    let mut run = Box::pin(h.agent.run("start", &tx));
    assert!(run.as_mut().now_or_never().is_none());
    queue_input(&inbox, Some(MessageOrigin::Agent), "note during collection");
    stays_foreground(run.as_mut(), &provider, 1).await;
    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), run)
        .await
        .unwrap()
        .unwrap();
    let request = provider.request(1);
    assert!(
        real_result(&request, "collect", "collected real result")
            < input_index(&request, "note during collection")
    );
    assert_eq!(tasks.state(id), Some(TaskState::Finished));
    assert!(
        tasks.take(id).is_none(),
        "result was not consumed by collection"
    );
    assert!(!h.agent.run_pending(&tx).await.unwrap());
    assert_eq!(provider.requests(), 2);
}

#[tokio::test]
async fn foreground_provider_explicit_interrupt_cancels_attached_work() {
    let provider = Script::new(vec![vec![call(
        "foreground",
        "gated-work",
        r#"{"index":0}"#,
    )]]);
    let mut h = harness(provider.clone(), 1, Concurrency::Parallel);
    let inbox = h.agent.inbox();
    let tasks = h.agent.tasks().clone();
    let (tx, _rx) = crate::event::channel();
    let mut run = Box::pin(h.agent.run("start", &tx));
    assert_eq!(wait_entered(run.as_mut(), &mut h.entered).await, 0);
    inbox.push_user("human input does not cancel");
    stays_foreground(run.as_mut(), &provider, 1).await;
    drop(run);
    let repairs = h.agent.interrupt("explicit interrupt").unwrap();
    assert!(
        matches!(&repairs[..], [Item::ToolResult { id, is_error: true, synthetic: Some(crate::item::Synthetic::MayHaveRun), .. }] if id == "foreground")
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while h.cancelled.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(h.cancelled.load(Ordering::SeqCst), 1);
    assert!(!tasks.activity().has_work());
    assert_eq!(provider.requests(), 1);
    assert_eq!(inbox.pending_users(), ["human input does not cancel"]);
    h.gates[0].add_permits(1);
    assert!(h.entered.try_recv().is_err());
}

#[tokio::test]
async fn foreground_provider_explicit_background_keeps_receipt_and_completion() {
    let provider = Script::new(vec![
        vec![call(
            "background",
            "gated-work",
            r#"{"index":0,"background":true}"#,
        )],
        vec![Item::assistant("background admitted")],
    ]);
    let mut h = harness(provider.clone(), 1, Concurrency::Parallel);
    let tasks = h.agent.tasks().clone();
    let (tx, _rx) = crate::event::channel();
    tokio::time::timeout(Duration::from_secs(2), h.agent.run("start", &tx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(h.entered.recv().await, Some(0));
    let request = provider.request(1);
    let receipt = request
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error: false,
                ..
            } if id == "background" => Some(output.clone()),
            _ => None,
        })
        .expect("explicit background admission must return a receipt");
    let receipt_value: serde_json::Value = serde_json::from_str(&receipt).unwrap();
    assert_eq!(receipt_value["reason"], "background");
    let public_id = receipt_value["future_id"].as_str().unwrap();
    let id = tasks.parse_public_id(public_id).unwrap();
    assert_ne!(tasks.state(id), Some(TaskState::Finished));
    let mut changes = tasks.subscribe_changes();
    h.gates[0].add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), async {
        while tasks.state(id) != Some(TaskState::Finished) {
            changes.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    provider.steps.lock().unwrap().extend([
        vec![call(
            "collect",
            "tasks",
            &serde_json::json!({"action":"collect", "id":public_id}).to_string(),
        )],
        vec![Item::assistant("collected")],
    ]);
    assert!(h.agent.run_pending(&tx).await.unwrap());
    let completion_request = provider.request(2);
    assert!(completion_request.iter().any(|item| matches!(item,
        Item::Message { origin: Some(MessageOrigin::Runtime), text, .. } if text.contains(public_id)
    )), "completion must notify using the same operation handle");
    let collected_request = provider.request(3);
    real_result(&collected_request, "collect", "completed work 0");
    let original_results: Vec<_> = collected_request
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { id, output, .. } if id == "background" => Some(output),
            _ => None,
        })
        .collect();
    assert_eq!(
        original_results,
        [&receipt],
        "completion overwrote or duplicated the committed receipt"
    );
    assert_eq!(tasks.state(id), Some(TaskState::Finished));
    assert!(
        tasks.take(id).is_none(),
        "result was not consumed by collection"
    );
    assert!(!h.agent.run_pending(&tx).await.unwrap());
    assert_eq!(provider.requests(), 4);
    assert_eq!(h.cancelled.load(Ordering::SeqCst), 0);
    assert!(h.entered.try_recv().is_err());
}
