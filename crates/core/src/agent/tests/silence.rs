//! A model that says nothing (`docs/specs/provider.md`, `docs/specs/input.md#answers`):
//! an answer when nothing owed one, bounded retry then explicit failure when
//! something did.

use super::*;
use crate::item::MessageOrigin;
use crate::mock::Mock;
use crate::plugin::PluginInput;
use crate::retry::RetryPolicy;

/// The scripted provider the frontends use: a step with neither text nor
/// calls fails like a real provider's empty `end_turn`.
fn silent_agent(steps: &str) -> (Agent, RecordingSession) {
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

fn from_agent(text: &str, answer_optional: bool) -> PluginInput {
    let mut input = PluginInput::new(text, Vec::new());
    input.origin = Some(MessageOrigin::Agent);
    input.answer_optional = answer_optional;
    input
}

const SILENT: &str = r#"{"usage":{"input":58906,"output":2}}"#;
const SILENT_THOUGHT: &str =
    r#"{"reasoning":"thinking silently","usage":{"input":160252,"output":320,"reasoning":200}}"#;

/// Silence emits no final response: it does not unsay a final already given
/// in the turn (#108).
fn assert_silent_completion(events: &[Event], previous: &str) {
    let finals: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            Event::FinalResponse { text } => Some(text.as_deref()),
            _ => None,
        })
        .collect();
    assert_eq!(finals, [Some(previous)], "{events:?}");
    assert_quiet_completion(events);
}

fn assert_quiet_completion(events: &[Event]) {
    assert!(
        !events.iter().any(|event| {
            matches!(event, Event::Error(_) | Event::Retry { .. })
                || matches!(event, Event::Notice { source, .. } if source == "model")
        }),
        "{events:?}"
    );
}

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
async fn silence_answers_a_reply_while_others_are_due() {
    let (mut a, recorded) = silent_agent(&format!(
        r#"{{"text":"both are running"}},{SILENT},{{"text":"both replied"}}"#
    ));
    let (tx, rx) = crate::event::channel();
    a.run("delegate to two agents", &tx).await.unwrap();

    a.inbox()
        .push_plugin(from_agent("[reply from fast]\nfast verdict", true));
    assert!(a.run_pending(&tx).await.unwrap(), "the reply ran a step");

    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "assistant", "user"]);
    assert_eq!(a.cost().steps, 2, "the silent step is accounted");
    assert_eq!(recorded.0.lock().unwrap().usage[1].input, 58_906);
    assert_silent_completion(&drain(rx), "both are running");

    a.inbox()
        .push_plugin(from_agent("[reply from slow]\nslow verdict", true));
    assert!(a.run_pending(&tx).await.unwrap());
    assert_eq!(
        kinds(a.items()),
        ["user", "assistant", "user", "user", "assistant"],
        "both replies reach the model that answers them"
    );
}

#[tokio::test]
async fn post_tool_empty_completion_retries_without_committing_empty_turn_and_continues_loop() {
    let (mut a, recorded) = silent_agent(&format!(
        r#"{{"calls":[{{"id":"rm","name":"ping","args":"{{}}"}}]}},{SILENT_THOUGHT},{{"calls":[{{"id":"next","name":"ping","args":"{{}}"}}]}},{{"text":"finished wave"}}"#
    ));
    let (tx, rx) = crate::event::channel();

    a.run("clean scaffold and continue", &tx).await.unwrap();

    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(
        kinds(a.items()),
        ["user", "call", "result", "call", "result", "assistant"],
        "the empty/reasoning-only post-tool attempt must not enter history"
    );
    assert_eq!(a.cost().steps, 4, "all four round trips are accounted");
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    assert_eq!(recorded.0.lock().unwrap().usage[1].input, 160_252);
    assert_eq!(recorded.0.lock().unwrap().usage[1].output, 320);
    let events = drain(rx);
    assert_eq!(retry_events(&events), vec![(1, 2, true)]);
    assert!(matches!(
        events
            .iter()
            .rev()
            .find(|event| matches!(event, Event::FinalResponse { .. })),
        Some(Event::FinalResponse { text: Some(text) }) if text == "finished wave"
    ));
}

#[tokio::test]
async fn exhausted_post_tool_empty_completions_surface_explicit_failure() {
    let (mut a, recorded) = silent_agent(&format!(
        r#"{{"calls":[{{"id":"rm","name":"ping","args":"{{}}"}}]}},{SILENT_THOUGHT},{SILENT},{SILENT}"#
    ));
    let (tx, rx) = crate::event::channel();

    let error = a.run("clean scaffold and continue", &tx).await.unwrap_err();

    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_silent());
    let formatted = crate::diagnostics::diagnostic_error(&error);
    assert!(
        formatted.contains("model returned an empty response after 2 retries"),
        "{formatted}"
    );
    assert!(formatted.contains("without usable output"), "{formatted}");
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "call", "result"]);
    assert_eq!(a.cost().steps, 4);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    let events = drain(rx);
    assert_eq!(retry_events(&events), vec![(1, 2, true), (2, 2, true)]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::FinalResponse { .. }))
    );
}

#[tokio::test]
async fn silence_to_the_human_retries_and_fails_when_exhausted() {
    let (mut a, recorded) = silent_agent(&format!("{SILENT},{SILENT},{SILENT}"));
    let (tx, rx) = crate::event::channel();

    let error = a.run("a question", &tx).await.unwrap_err();

    let formatted = crate::diagnostics::diagnostic_error(&error);
    assert!(
        formatted.contains("model returned an empty response after 2 retries"),
        "{formatted}"
    );
    assert!(formatted.contains("without usable output"), "{formatted}");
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
async fn silence_to_a_request_retries_and_fails_when_exhausted() {
    let (mut a, recorded) =
        silent_agent(&format!(r#"{{"text":"ready"}},{SILENT},{SILENT},{SILENT}"#));
    let (tx, rx) = crate::event::channel();
    a.run("hello", &tx).await.unwrap();
    let _ = drain(rx);

    let (tx, rx) = crate::event::channel();
    a.inbox()
        .push_plugin(from_agent("[request #1 from root]\nreview this", false));
    let error = a.run_pending(&tx).await.unwrap_err();

    assert!(
        crate::diagnostics::diagnostic_error(&error)
            .contains("model returned an empty response after 2 retries"),
        "{error:#}"
    );
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "assistant", "user"]);
    assert_eq!(a.cost().steps, 4);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    let events = drain(rx);
    assert_eq!(retry_events(&events), vec![(1, 2, true), (2, 2, true)]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::FinalResponse { .. }))
    );
}

#[tokio::test]
async fn silence_after_tool_results_on_unowed_reply_still_owes_the_tool_loop() {
    let (mut a, recorded) = silent_agent(&format!(
        r#"{{"text":"waiting"}},{{"calls":[{{"id":"p","name":"ping","args":"{{}}"}}]}},{SILENT},{{"text":"inspected reply"}}"#
    ));
    let (tx, rx) = crate::event::channel();
    a.run("delegate", &tx).await.unwrap();

    a.inbox()
        .push_plugin(from_agent("[reply from fast]\nfast verdict", true));
    assert!(a.run_pending(&tx).await.unwrap());

    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(
        kinds(a.items()),
        ["user", "assistant", "user", "call", "result", "assistant"]
    );
    assert_eq!(a.cost().steps, 4);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true)]);
}

#[tokio::test]
async fn silence_to_a_reply_does_not_excuse_an_unanswered_question() {
    let (mut a, recorded) = silent_agent(&format!(
        r#"{{"error":"overloaded"}},{SILENT},{SILENT},{SILENT}"#
    ));
    let (tx, _rx) = crate::event::channel();
    a.run("a question", &tx).await.unwrap_err();

    let (tx, rx) = crate::event::channel();
    a.inbox()
        .push_plugin(from_agent("[reply from fast]\nfast verdict", true));
    let error = a.run_pending(&tx).await.unwrap_err();

    assert!(
        crate::diagnostics::diagnostic_error(&error).contains("without usable output"),
        "{error:#}"
    );
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "user"]);
    assert_eq!(
        a.cost().steps,
        3,
        "only the measured completions are accounted"
    );
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 3);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true), (2, 2, true)]);
}

/// Records committed by a waking control; it keeps no projection of its own.
struct Facts;
impl crate::plugin::SessionPlugin for Facts {
    fn on_record(&mut self, _: &SessionRecord, _: &mut crate::plugin::SessionCx<'_>) -> Result<()> {
        Ok(())
    }
}

/// Middleware that waits before the provider leaf of every step after the
/// first, so a control can arrive while the request is being prepared.
struct HoldBeforeLeaf {
    steps: usize,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
#[async_trait]
impl ModelInterceptor for HoldBeforeLeaf {
    async fn intercept(
        &mut self,
        call: ModelCall,
        next: &mut dyn ModelNext,
        _: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        self.steps += 1;
        if self.steps == 2 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        next.run(call).await
    }
}

fn waking_control(inbox: &Inbox) -> crate::plugin::PluginControl {
    let fact = crate::plugin::PluginRecord::new("facts", 1, serde_json::json!("woken"));
    let mut control = crate::plugin::PluginControl::new(vec![fact], true, "");
    control.owner = "facts".into();
    control.generation = inbox.generation();
    control
}

/// A control accepted while middleware prepares the request is carried by the
/// leaf, so the step owes it an answer just as one present at the start does.
#[tokio::test]
async fn silence_to_a_control_woken_during_preparation_is_still_an_error() {
    let (a, recorded) = silent_agent(&format!(
        r#"{{"text":"both are running"}},{SILENT},{SILENT},{SILENT}"#
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut a = a
        .with_plugin("facts", |host| {
            host.on_record(|| Facts)?;
            host.model_interceptor(HoldBeforeLeaf {
                steps: 0,
                entered: entered.clone(),
                release: release.clone(),
            });
            Ok(())
        })
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    a.run("delegate to two agents", &tx).await.unwrap();

    let (tx, rx) = crate::event::channel();
    let inbox = a.inbox();
    inbox.push_plugin(from_agent("[reply from fast]\nfast verdict", true));
    let (result, ()) = tokio::join!(a.run_pending(&tx), async {
        entered.notified().await;
        inbox.push_control(waking_control(&inbox));
        while !inbox.has_control_work() {
            tokio::task::yield_now().await;
        }
        release.notify_one();
    });

    let error = result.unwrap_err();
    assert!(
        crate::diagnostics::diagnostic_error(&error).contains("without usable output"),
        "{error:#}"
    );
    assert!(!inbox.has_control_work(), "the leaf carried the control");
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "assistant", "user"]);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true), (2, 2, true)]);
}

#[tokio::test]
async fn silence_to_a_reply_that_came_with_control_work_is_still_an_error() {
    let (a, recorded) = silent_agent(&format!(
        r#"{{"text":"both are running"}},{SILENT},{SILENT},{SILENT}"#
    ));
    let mut a = a
        .with_plugin("facts", |host| host.on_record(|| Facts))
        .unwrap();
    let (tx, _rx) = crate::event::channel();
    a.run("delegate to two agents", &tx).await.unwrap();

    let (tx, rx) = crate::event::channel();
    let inbox = a.inbox();
    inbox.push_plugin(from_agent("[reply from fast]\nfast verdict", true));
    inbox.push_control(waking_control(&inbox));
    let error = a.run_pending(&tx).await.unwrap_err();

    assert!(
        crate::diagnostics::diagnostic_error(&error).contains("without usable output"),
        "{error:#}"
    );
    assert_eq!(a.state.phase(), Phase::Idle);
    assert_eq!(kinds(a.items()), ["user", "assistant", "user"]);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 4);
    assert_eq!(retry_events(&drain(rx)), vec![(1, 2, true), (2, 2, true)]);
}

#[tokio::test]
async fn nonsilent_measured_failure_is_not_accepted_or_retried_as_silence() {
    let recorded = RecordingSession::default();
    let mut a = Agent::new(
        Arc::new(MeasuredFailureProvider { wrapped: false }),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_session(Box::new(recorded.clone()));
    let (tx, rx) = crate::event::channel();
    a.inbox()
        .push_plugin(from_agent("[reply from child]\nchecks complete", true));

    let error = a.run_pending(&tx).await.unwrap_err();

    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(!failure.is_silent());
    assert_eq!(failure.usage().input, 393_702);
    assert_eq!(a.cost().steps, 1);
    assert_eq!(recorded.0.lock().unwrap().usage.len(), 1);
    assert_eq!(kinds(a.items()), ["user"]);
    assert_eq!(a.state.phase(), Phase::Idle);
    let events = drain(rx);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::FinalResponse { .. }))
    );
    assert_quiet_completion(&events);
}
