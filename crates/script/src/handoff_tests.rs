//! Awaiting values a call hands over: agents' answers, here without agents.
use super::*;
use bruh_core::execution::Handoffs;
use serde_json::json;
use std::future::Future;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::task::Poll;

/// `agents.spawn` and `agents.ask` hand over answers the test resolves through gates.
struct Handing {
    handoffs: Handoffs,
    gates: Mutex<Vec<tokio::sync::oneshot::Sender<Result<Value, String>>>>,
    calls: AtomicUsize,
    entered: tokio::sync::Notify,
    polled: Arc<AtomicUsize>,
    /// `slow` returns once this is notified.
    slow: tokio::sync::Notify,
}

impl Handing {
    fn new() -> Arc<Self> {
        Arc::new(Handing {
            handoffs: Handoffs::new(),
            gates: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            polled: Arc::new(AtomicUsize::new(0)),
            slow: tokio::sync::Notify::new(),
        })
    }

    fn called(&self) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
    }

    fn open_all(&self, value: Result<Value, String>) {
        for gate in self.gates.lock().unwrap().drain(..) {
            let _ = gate.send(value.clone());
        }
    }
}

#[async_trait::async_trait]
impl Host for Handing {
    fn operations(&self) -> Vec<Operation> {
        let op = |name: &str| Operation {
            name: name.into(),
            description: name.into(),
            input_schema: json!({"type":"object"}),
            output_schema: None,
            mcp: None,
            doc: None,
        };
        vec![op("agents.spawn"), op("agents.ask"), op("slow")]
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, String> {
        if name == "slow" {
            self.called();
            self.slow.notified().await;
            return Ok(Value::Null);
        }
        if name == "agents.spawn" {
            if args["name"] == "refused" {
                self.called();
                return Err("spawn admission refused".into());
            }
            if args.get("task").is_none() {
                self.called();
                return Ok(json!({"created": "Created helper."}));
            }
        }
        let (gate, opened) = tokio::sync::oneshot::channel();
        let task = if name == "agents.spawn" {
            &args["task"]
        } else {
            &args["message"]
        };
        if task == "now" {
            let _ = gate.send(Ok(json!("immediate")));
        } else if task == "fail now" {
            let _ = gate.send(Err("helper was stopped".into()));
        } else {
            self.gates.lock().unwrap().push(gate);
        }
        let mut answer =
            Box::pin(async move { opened.await.unwrap_or(Err("gate dropped".into())) });
        let polled = self.polled.clone();
        let ticket = self
            .handoffs
            .put(Box::pin(std::future::poll_fn(move |cx| {
                polled.fetch_add(1, Ordering::SeqCst);
                answer.as_mut().poll(cx)
            })))
            .ok()
            .expect("open");
        self.called();
        Ok(json!({ "handoff": ticket, "request": 1 }))
    }
    fn handoffs(&self) -> Option<Handoffs> {
        Some(self.handoffs.clone())
    }
}

async fn calls(host: &Handing, n: usize) {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let entered = host.entered.notified();
            if host.calls.load(Ordering::SeqCst) >= n {
                break;
            }
            entered.await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("only {} of {n} calls", host.calls.load(Ordering::SeqCst)));
}

fn spawn_limits() -> Limits {
    Limits {
        wall_time: Duration::from_secs(60),
        ..Limits::default()
    }
}

fn poll_handoff(host: &Handing, ticket: u64) -> Poll<Option<Result<Value, String>>> {
    host.handoffs.poll(
        ticket,
        &mut std::task::Context::from_waker(std::task::Waker::noop()),
    )
}

#[tokio::test]
async fn an_unobserved_spawn_is_eager_and_leaves_its_answer_unpolled() {
    let host = Handing::new();
    let done = execute(
        r#"
        import {agents, tools} from 'bruh';
        if ('create' in agents || tools.describe('agents.create') !== null) throw new Error('legacy create remains');
        const child = agents.spawn({name:'helper', task:'later'});
        if (!(child instanceof Promise) || Object.prototype.toString.call(child) !== '[object Promise]') throw new Error('spawn is not a Promise');
        return 'ended';
        "#,
        host.clone(),
        spawn_limits(),
    )
    .await
    .unwrap();
    assert_eq!(done.value, json!("ended"));
    assert_eq!(host.calls.load(Ordering::SeqCst), 1, "spawn was not eager");
    assert_eq!(host.polled.load(Ordering::SeqCst), 0);
    host.open_all(Ok(json!("late")));
    assert_eq!(
        poll_handoff(&host, 1),
        Poll::Ready(Some(Ok(json!("late")))),
        "the unobserved answer still belongs to the host"
    );
}

#[tokio::test]
async fn unobserved_spawn_answers_are_not_polled_while_an_unrelated_await_keeps_the_module_open() {
    for answer in [Ok(json!("ready")), Err("helper was stopped".into())] {
        let host = Handing::new();
        let running = tokio::spawn(execute(
            r#"
            agents.spawn({name:'helper', task:'later'});
            await tools.call('slow', {});
            await tools.call('slow', {});
            return 'ended';
            "#,
            host.clone(),
            spawn_limits(),
        ));
        calls(&host, 2).await;
        assert_eq!(host.polled.load(Ordering::SeqCst), 0);
        host.open_all(answer.clone());
        host.slow.notify_one();
        // The spawn receipt precedes the first slow response. Reaching the
        // second await proves it was delivered while the module stayed open.
        calls(&host, 3).await;
        assert!(!running.is_finished());
        assert_eq!(host.polled.load(Ordering::SeqCst), 0, "{answer:?}");
        host.slow.notify_one();
        assert_eq!(running.await.unwrap().unwrap().value, json!("ended"));
        assert_eq!(host.polled.load(Ordering::SeqCst), 0, "{answer:?}");
        assert_eq!(poll_handoff(&host, 1), Poll::Ready(Some(answer)));
    }
}

#[tokio::test]
async fn a_spawn_can_first_be_awaited_after_its_answer_is_ready() {
    let host = Handing::new();
    let running = tokio::spawn(execute(
        r#"
        const child = agents.spawn({name:'helper', task:'later'});
        await tools.call('slow', {});
        return await child;
        "#,
        host.clone(),
        spawn_limits(),
    ));
    calls(&host, 2).await;
    host.open_all(Ok(json!("already ready")));
    assert_eq!(host.polled.load(Ordering::SeqCst), 0);
    host.slow.notify_one();
    assert_eq!(
        running.await.unwrap().unwrap().value,
        json!("already ready")
    );
    assert_eq!(host.calls.load(Ordering::SeqCst), 2);
    assert_eq!(host.polled.load(Ordering::SeqCst), 1);
    assert_eq!(poll_handoff(&host, 1), Poll::Ready(None));
}

#[tokio::test]
async fn sequential_and_concurrent_spawn_observations_share_one_answer_or_rejection() {
    for (task, outcome) in [
        ("now", json!({"value": "immediate"})),
        ("fail now", json!({"error": "helper was stopped"})),
    ] {
        let host = Handing::new();
        let source = r#"
            const child = agents.spawn({name:'helper', task:TASK});
            const read = value => Promise.resolve(value).then(
                value => ({value}), error => ({error:error.message}));
            const events = [];
            const parallel = Promise.all([
                read(child),
                read(child.then(value => value)),
                read(child.catch(error => { throw error; })),
                read(child.finally(() => events.push('finally'))),
            ]);
            const first = await read(child);
            const second = await read(child);
            return {first, second, parallel:await parallel, events};
        "#
        .replace("TASK", &json!(task).to_string());
        let done = execute(source, host.clone(), spawn_limits()).await.unwrap();
        assert_eq!(
            done.value,
            json!({
                "first": outcome,
                "second": outcome,
                "parallel": [outcome, outcome, outcome, outcome],
                "events": ["finally"],
            }),
            "{task}"
        );
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        assert_eq!(host.polled.load(Ordering::SeqCst), 1);
        assert_eq!(poll_handoff(&host, 1), Poll::Ready(None));
    }
}

#[tokio::test]
async fn spawn_methods_promise_combinators_and_returns_observe_the_answer() {
    for (source, expected, admitted) in [
        (
            "return await agents.spawn({name:'helper',task:'now'}).then(value => 'then: ' + value);",
            json!("then: immediate"),
            1,
        ),
        (
            "return await agents.spawn({name:'helper',task:'fail now'}).then(undefined, error => error.message);",
            json!("helper was stopped"),
            1,
        ),
        (
            "return await agents.spawn({name:'helper',task:'fail now'}).catch(error => error.message);",
            json!("helper was stopped"),
            1,
        ),
        (
            "let finalized = 0; const answer = await agents.spawn({name:'helper',task:'now'}).finally(() => finalized++); return {answer,finalized};",
            json!({"answer": "immediate", "finalized": 1}),
            1,
        ),
        (
            "let finalized = 0; const reason = await agents.spawn({name:'helper',task:'fail now'}).finally(() => finalized++).catch(error => error.message); return {reason,finalized};",
            json!({"reason": "helper was stopped", "finalized": 1}),
            1,
        ),
        (
            "return await Promise.resolve(agents.spawn({name:'helper',task:'now'}));",
            json!("immediate"),
            1,
        ),
        (
            "return await Promise.all(['one','two'].map(name => agents.spawn({name,task:'now'})));",
            json!(["immediate", "immediate"]),
            2,
        ),
        (
            "return await Promise.race([agents.spawn({name:'helper',task:'now'})]);",
            json!("immediate"),
            1,
        ),
        (
            "return await Promise.any([agents.spawn({name:'helper',task:'now'})]);",
            json!("immediate"),
            1,
        ),
        (
            r#"
            const results = await Promise.allSettled([
                agents.spawn({name:'one',task:'now'}),
                agents.spawn({name:'two',task:'fail now'}),
            ]);
            return results.map(result => result.status === 'fulfilled'
                ? {status:result.status,value:result.value}
                : {status:result.status,reason:result.reason.message});
            "#,
            json!([
                {"status": "fulfilled", "value": "immediate"},
                {"status": "rejected", "reason": "helper was stopped"},
            ]),
            2,
        ),
        (
            "return agents.spawn({name:'helper',task:'now'});",
            json!("immediate"),
            1,
        ),
        (
            "async function child() { return agents.spawn({name:'helper',task:'now'}); } return await child();",
            json!("immediate"),
            1,
        ),
    ] {
        let host = Handing::new();
        let done = execute(source, host.clone(), spawn_limits())
            .await
            .unwrap_or_else(|error| panic!("{source}: {error}"));
        assert_eq!(done.value, expected, "{source}");
        assert_eq!(host.calls.load(Ordering::SeqCst), admitted, "{source}");
        assert_eq!(host.polled.load(Ordering::SeqCst), admitted, "{source}");
        for ticket in 1..=admitted {
            assert_eq!(poll_handoff(&host, ticket as u64), Poll::Ready(None));
        }
    }
}

#[tokio::test]
async fn a_spawn_without_a_task_returns_its_creation_summary_without_a_handoff() {
    for (source, expected) in [
        (
            "return await agents.spawn({name:'helper'});",
            "Created helper.",
        ),
        ("return agents.spawn({name:'helper'});", "Created helper."),
        ("agents.spawn({name:'helper'}); return 'ended';", "ended"),
    ] {
        let host = Handing::new();
        let done = execute(source, host.clone(), spawn_limits()).await.unwrap();
        assert_eq!(done.value, json!(expected), "{source}");
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        assert_eq!(host.polled.load(Ordering::SeqCst), 0);
        assert_eq!(poll_handoff(&host, 1), Poll::Ready(None));
    }
}

#[tokio::test]
async fn spawn_admission_failures_are_errors_even_when_the_promise_is_unobserved() {
    for (name, max_calls, reason, admitted) in [
        ("refused", 100, "spawn admission refused", 1),
        (
            "helper",
            0,
            "host-call limit exceeded: script.max_calls is 0",
            0,
        ),
    ] {
        for (continuation, caught) in [
            ("return await child;", false),
            ("return 'ended';", false),
            ("return await child.catch(error => error.message);", true),
        ] {
            let host = Handing::new();
            let source = format!(
                "const child = agents.spawn({{name:{},task:'later'}}); {continuation}",
                json!(name)
            );
            let result = execute(
                &source,
                host.clone(),
                Limits {
                    max_calls,
                    ..spawn_limits()
                },
            )
            .await;
            if caught {
                assert_eq!(result.unwrap().value, json!(reason), "{source}");
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(reason), "{source}: {error}");
            }
            assert_eq!(host.calls.load(Ordering::SeqCst), admitted, "{source}");
            assert_eq!(host.polled.load(Ordering::SeqCst), 0);
            assert_eq!(poll_handoff(&host, 1), Poll::Ready(None));
        }
    }
}

#[tokio::test]
async fn an_awaited_value_resolves_and_rejects_with_its_reason() {
    let host = Handing::new();
    let done = execute(
        "return await agents.ask('helper', 'now');",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(done.value, json!("immediate"));
    let running = tokio::spawn(execute(
        "try { await agents.ask({name:'helper', message:'later'}); return 'resolved'; } catch (e) { return e.message; }",
        host.clone(),
        Limits::default(),
    ));
    calls(&host, 2).await;
    host.open_all(Err("helper was stopped".into()));
    assert_eq!(
        running.await.unwrap().unwrap().value,
        json!("helper was stopped")
    );
}

#[tokio::test]
async fn a_script_that_ends_first_takes_nothing() {
    let host = Handing::new();
    let done = execute(
        "agents.ask('helper', 'later'); return 'ended';",
        host.clone(),
        Limits::default(),
    )
    .await
    .unwrap();
    assert_eq!(done.value, json!("ended"));
    // The answer arrives after the end: still there, for its owner to drop.
    host.open_all(Ok(json!("late")));
    let value = std::future::poll_fn(|cx| host.handoffs.poll(1, cx)).await;
    assert_eq!(value, Some(Ok(json!("late"))), "never taken by the script");
}

#[tokio::test]
async fn a_value_ready_after_the_module_settled_is_not_taken_while_calls_drain() {
    let host = Handing::new();
    let running = tokio::spawn(execute(
        "agents.ask('helper', 'later'); tools.call('slow', {}); return 'ended';",
        host.clone(),
        Limits::default(),
    ));
    calls(&host, 2).await;
    // Ready, and the interpreter is woken, while `slow` keeps it running.
    host.open_all(Ok(json!("late")));
    tokio::time::sleep(Duration::from_millis(100)).await;
    host.slow.notify_one();
    assert_eq!(running.await.unwrap().unwrap().value, json!("ended"));
    let value = std::future::poll_fn(|cx| host.handoffs.poll(1, cx)).await;
    assert_eq!(value, Some(Ok(json!("late"))), "the ended script took it");
}

#[tokio::test]
async fn promise_all_over_several_values() {
    let host = Handing::new();
    let running = tokio::spawn(execute(
        "return await Promise.all(['a','b','c'].map(name => agents.ask(name, 'later')));",
        host.clone(),
        Limits::default(),
    ));
    calls(&host, 3).await;
    host.open_all(Ok(json!("same")));
    assert_eq!(
        running.await.unwrap().unwrap().value,
        json!(["same", "same", "same"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scripts_waiting_for_values_give_up_their_admission() {
    // More waiting scripts than there are admissions: every one starts.
    let host = Handing::new();
    let running: Vec<_> = (0..6)
        .map(|_| {
            tokio::spawn(execute(
                "return await agents.ask('helper', 'later');",
                host.clone(),
                Limits::default(),
            ))
        })
        .collect();
    calls(&host, 6).await;
    host.open_all(Ok(json!("done")));
    for script in running {
        assert_eq!(script.await.unwrap().unwrap().value, json!("done"));
    }
}

#[tokio::test]
async fn a_background_script_waits_past_the_foreground_wall_time() {
    use bruh_core::execution::Coordinator;
    let limits = Limits {
        // Above Node's bootstrap in a debug build under load.
        wall_time: Duration::from_secs(3),
        background_wall_time: Duration::from_secs(30),
        ..Limits::default()
    };
    let engine = TypeScriptEngine {
        limits: bruh_core::managed::Managed::fixed(limits),
        ..Default::default()
    };
    // (background, timeout_ms): only a foreground script with its own deadline
    // is held to the foreground wall time; one without may move to the
    // background, so it has the background deadline from the start.
    for (background, timeout_ms) in [(false, Some(3_000)), (false, None), (true, None)] {
        let host = Handing::new();
        let opener = host.clone();
        let open = tokio::spawn(async move {
            calls(&opener, 1).await;
            tokio::time::sleep(Duration::from_millis(4000)).await;
            opener.open_all(Ok(json!("answer")));
        });
        let mut args = json!({
            "source": "return await agents.ask('helper', 'later');",
            "background": background,
        });
        if let Some(ms) = timeout_ms {
            args["timeout_ms"] = json!(ms);
        }
        let result = engine.execute(args, host).await;
        open.await.unwrap();
        if timeout_ms.is_none() {
            assert_eq!(result.unwrap()["value"], json!("answer"));
        } else {
            assert!(
                result.unwrap_err().contains("wall time limit exceeded"),
                "the foreground deadline still applies"
            );
        }
    }
}
