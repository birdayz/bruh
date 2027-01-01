//! A rejected tool call or cut-off reply (`docs/specs/provider.md`): resampled within
//! the per-step bound whether or not an answer is owed, then an explicit failure.

use super::*;
use crate::item::MessageOrigin;
use crate::mock::Mock;
use crate::plugin::PluginInput;
use crate::retry::RetryPolicy;

fn agent(steps: &str) -> (Agent, RecordingSession) {
    let script = format!(r#"{{"window":200000,"steps":[{steps}]}}"#);
    let mock = Mock::new(serde_json::from_str(&script).unwrap());
    let tools = crate::mock::tools();
    let ping = Arc::new(Ping);
    tools.register(ping.clone(), ping.definition()).unwrap();
    let recorded = RecordingSession::default();
    let agent = Agent::new(
        Arc::new(mock),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_retry_policy(RetryPolicy {
        max_retries: 5,
        initial_backoff_ms: 1,
        max_backoff_ms: 4,
    })
    .unwrap()
    .with_session(Box::new(recorded.clone()));
    (agent, recorded)
}

#[tokio::test(start_paused = true)]
async fn accepted_tool_start_blocks_measured_step_resampling() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct AnnouncingProvider {
        kind: &'static str,
        attempts: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for AnnouncingProvider {
        fn name(&self) -> &str {
            "announcing-test-provider"
        }
        fn default_model(&self) -> &str {
            "test-model"
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            if self.attempts.fetch_add(1, Ordering::SeqCst) != 0 {
                return Ok(Response {
                    items: vec![Item::assistant("replayed")],
                    usage: Usage::default(),
                    ttft: None,
                });
            }
            tx.send(Event::ToolStart {
                id: "call".into(),
                name: "tool".into(),
                args: "{}".into(),
                of: 1,
            })?;
            let usage = Usage { input: 17, output: 4, ..Default::default() };
            let failure = match self.kind {
                "silent" => ResponseFailure::silent("empty", usage, None),
                "resample" => ResponseFailure::resample("rejected call", usage, None),
                "truncated" => ResponseFailure::truncated("output limit", usage, None),
                _ => unreachable!(),
            };
            Err(failure.into())
        }
    }

    for kind in ["silent", "resample", "truncated"] {
        let provider = Arc::new(AnnouncingProvider { kind, attempts: AtomicUsize::new(0) });
        let mut agent = Agent::new(
            provider.clone(),
            Registry::new(),
            ToolCtx { cwd: std::env::temp_dir() },
        );
        let (tx, rx) = crate::event::channel();
        let result = agent.run("answer this", &tx).await;
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 1, "{kind}");
        assert!(result.unwrap_err().downcast_ref::<ResponseFailure>().is_some());
        assert_eq!(agent.cost().fresh_input, 17);
        assert_eq!(agent.cost().output, 4);
        let events = drain(rx);
        assert!(retry_events(&events).is_empty());
        assert!(events.iter().any(|e| matches!(e, Event::ToolStart { .. })));
    }
}

/// Partial prose before the rejected call must not survive the retry.
const REJECTED: &str = r#"{"text":"Implementing the fix now.","resample":"UNEXPECTED_TOOL_CALL","usage":{"input":528709,"output":489,"reasoning":201}}"#;
const SILENT: &str = r#"{"usage":{"input":58906,"output":2}}"#;

fn retry_events(events: &[Event]) -> Vec<(u32, u32, bool)> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Retry {
                attempt,
                max_retries,
                reset_output,
                ..
            } => Some((*attempt, *max_retries, *reset_output)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn rejected_call_after_tool_results_is_resampled_without_committing_it() {
    let (mut a, recorded) = agent(&format!(
        r#"{{"calls":[{{"id":"grep","name":"ping","args":"{{}}"}}]}},{REJECTED},{{"calls":[{{"id":"fix","name":"ping","args":"{{}}"}}]}},{{"text":"fixed"}}"#
    ));
    let (tx, rx) = crate::event::channel();

    a.run("make it exit on I/O errors", &tx).await.unwrap();

    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(
        kinds(a.items()),
        ["user", "call", "result", "call", "result", "assistant"],
        "neither the rejected call's prose nor the call enters history"
    );
    assert_eq!(a.cost().steps, 4, "the rejected attempt is accounted");
    let usage = recorded.0.lock().unwrap().usage.clone();
    assert_eq!(usage.len(), 4);
    assert_eq!(usage[1].input, 528_709);
    assert_eq!(usage[1].reasoning, 201);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true)]);
}

#[tokio::test]
async fn rejected_call_is_resampled_even_when_no_answer_is_owed() {
    let (mut a, recorded) = agent(&format!(
        r#"{{"text":"both are running"}},{REJECTED},{{"text":"both replied"}}"#
    ));
    let (tx, _rx) = crate::event::channel();
    a.run("delegate to two agents", &tx).await.unwrap();

    let (tx, rx) = crate::event::channel();
    let mut reply = PluginInput::new("[reply from fast]\nfast verdict", Vec::new());
    reply.origin = Some(MessageOrigin::Agent);
    reply.answer_optional = true;
    a.inbox().push_plugin(reply);
    assert!(a.run_pending(&tx).await.unwrap());

    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "assistant", "user", "assistant"]);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 3);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true)]);
}

#[tokio::test]
async fn exhausted_rejected_calls_surface_explicit_failure() {
    let (mut a, recorded) = agent(&format!("{REJECTED},{REJECTED},{REJECTED}"));
    let (tx, rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_resample() && !failure.is_silent());
    let formatted = crate::diagnostics::diagnostic_error(&error);
    assert!(
        formatted.contains("model returned a rejected tool call after 2 retries"),
        "{formatted}"
    );
    assert!(formatted.contains("UNEXPECTED_TOOL_CALL"), "{formatted}");
    assert_eq!(kinds(a.items()), ["user"]);
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(a.cost().steps, 3);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 3);
    let events = drain(rx);
    assert_eq!(retry_events(&events), vec![(1, 2, true), (2, 2, true)]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::FinalResponse { .. }))
    );
}

#[tokio::test]
async fn silence_and_rejected_calls_share_one_step_budget() {
    let (mut a, recorded) = agent(&format!("{SILENT},{REJECTED},{SILENT}"));
    let (tx, rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    assert!(
        crate::diagnostics::diagnostic_error(&error)
            .contains("model returned an empty response after 2 retries"),
        "{error:#}"
    );
    assert_eq!(kinds(a.items()), ["user"]);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 3);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true), (2, 2, true)]);
}

#[tokio::test]
async fn a_successful_step_resets_the_budget() {
    let (mut a, recorded) = agent(&format!(
        r#"{REJECTED},{REJECTED},{{"calls":[{{"id":"p","name":"ping","args":"{{}}"}}]}},{REJECTED},{REJECTED},{{"text":"done"}}"#
    ));
    let (tx, rx) = crate::event::channel();

    a.run("work", &tx).await.unwrap();

    assert_eq!(kinds(a.items()), ["user", "call", "result", "assistant"]);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 6);
    assert_eq!(
        retry_events(&drain(rx)),
        vec![(1, 2, true), (2, 2, true), (1, 2, true), (2, 2, true)]
    );
}

/// Scripted replies and the items each request carried.
struct CutOffs {
    replies: Vec<&'static str>,
    requests: std::sync::Mutex<Vec<Vec<Item>>>,
}

#[async_trait::async_trait]
impl Provider for CutOffs {
    fn name(&self) -> &str {
        "cut-offs"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let round = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(req.items.to_vec());
            requests.len() - 1
        };
        let usage = Usage {
            input: 100,
            output: 65_536,
            reasoning: 65_534,
            ..Default::default()
        };
        let items = match self.replies[round] {
            "cut off" => {
                tx.send(Event::ReasoningDelta("and again".into()))?;
                tx.send(Event::TextDelta("half an ans".into()))?;
                return Err(ResponseFailure::truncated("length", usage, None).into());
            }
            "silent" => return Err(ResponseFailure::silent("empty", usage, None).into()),
            "call" => vec![Item::ToolCall {
                id: "p".into(),
                name: "ping".into(),
                args: "{}".into(),
                opaque: None,
            }],
            text => vec![Item::assistant(text)],
        };
        Ok(Response {
            items,
            usage,
            ttft: None,
        })
    }
}

fn cut_offs(replies: &[&'static str]) -> (Agent, Arc<CutOffs>) {
    let provider = Arc::new(CutOffs {
        replies: replies.to_vec(),
        requests: Default::default(),
    });
    let tools = Registry::new();
    let ping = Arc::new(Ping);
    tools.register(ping.clone(), ping.definition()).unwrap();
    let agent = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    (agent, provider)
}

/// The notice `request` ends with, after exactly the items of `plain`.
fn notice_after<'a>(request: &'a [Item], plain: &[Item]) -> &'a str {
    let (last, prefix) = request.split_last().unwrap();
    assert_eq!(prefix, plain, "the request before the notice is unchanged");
    let Item::Message {
        role: Role::User,
        text,
        origin: Some(MessageOrigin::Runtime),
        ..
    } = last
    else {
        panic!("no runtime notice: {last:?}");
    };
    text
}

#[tokio::test(start_paused = true)]
async fn a_cut_off_reply_is_resampled_with_one_notice_that_history_never_holds() {
    let (mut a, provider) = cut_offs(&["call", "cut off", "cut off", "call", "done"]);
    let (tx, rx) = crate::event::channel();

    a.run("fix it", &tx).await.unwrap();

    let requests = provider.requests.lock().unwrap();
    let notice = notice_after(&requests[2], &requests[1]);
    assert!(notice.contains("cut off at the output limit"), "{notice}");
    assert!(
        notice.contains("think less and take smaller steps"),
        "{notice}"
    );
    assert!(!notice.contains(|c: char| c.is_ascii_digit()), "{notice}");
    assert_eq!(requests[3], requests[2], "each retry carries one notice");
    assert_eq!(
        kinds(&requests[4]),
        ["user", "call", "result", "call", "result"]
    );
    assert_eq!(
        kinds(a.items()),
        ["user", "call", "result", "call", "result", "assistant"],
        "neither the cut-off replies nor the notice enter history"
    );
    assert_eq!(a.cost().steps, 5);
    assert_eq!(a.cost().output, 5 * 65_536, "cut-off replies are accounted");
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true), (2, 2, true)]);
}

#[tokio::test(start_paused = true)]
async fn exhausted_cut_offs_name_the_output_limit_and_the_session_goes_on() {
    let (mut a, provider) = cut_offs(&["cut off", "cut off", "cut off", "going on"]);
    let (tx, _rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    let formatted = crate::diagnostics::diagnostic_error(&error);
    assert!(
        formatted.contains("the reply hit the output limit 3 times"),
        "{formatted}"
    );
    assert!(!formatted.contains("tool call"), "{formatted}");
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(a.cost().steps, 3);

    a.run("go on", &tx).await.unwrap();
    let question = [Item::user("a question"), Item::user("go on")];
    assert_eq!(
        provider.requests.lock().unwrap()[3],
        question,
        "no notice in a later step"
    );
    assert_eq!(kinds(a.items()), ["user", "user", "assistant"]);
}

#[tokio::test(start_paused = true)]
async fn an_empty_reply_between_cut_offs_keeps_the_notice_and_the_count() {
    let (mut a, provider) = cut_offs(&["cut off", "silent", "cut off"]);
    let (tx, _rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3, "one budget for both");
    notice_after(&requests[2], &requests[0]);
    assert!(
        format!("{error:#}").contains("the reply hit the output limit 2 times"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_zero_retry_budget_reports_the_single_cut_off() {
    let (a, provider) = cut_offs(&["cut off"]);
    let mut a = a
        .with_retry_policy(RetryPolicy {
            max_retries: 0,
            ..Default::default()
        })
        .unwrap();
    let (tx, rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    assert!(
        format!("{error:#}").contains("the reply hit the output limit once"),
        "{error:#}"
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert!(retry_events(&drain(rx)).is_empty());
}
