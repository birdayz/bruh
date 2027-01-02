//! Output-limit stops in the native decoder, against a recorded stream: the
//! service cut a function call off at `max_output_tokens` (both transports
//! were recorded; this is the SSE one). Variants are deterministic edits of it.

use super::*;
use bruh_core::provider::ResponseFailure;

const MODEL: &str = "gpt-6.2-sol";
const CUTOFF: &str = include_str!("../../tests/fixtures/cutoff_tool.sse");

fn events() -> Vec<Value> {
    CUTOFF
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect()
}

fn replay(events: &[Value]) -> Result<Response> {
    let (tx, _rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    for event in events {
        acc.event(event, &tx)?;
    }
    acc.finish()
}

fn terminal(events: &mut [Value]) -> &mut Value {
    events
        .iter_mut()
        .rev()
        .find(|event| event["type"] == "response.incomplete")
        .expect("the recording ends incomplete")
}

fn failure(error: &anyhow::Error) -> Option<&ResponseFailure> {
    error.downcast_ref::<ResponseFailure>()
}

#[test]
fn the_recording_is_a_cut_off_function_call() {
    // Pin what the service sent, so the tests below test that contract.
    let events = events();
    let done: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["item"]["type"], "function_call");
    assert_eq!(done[0]["item"]["status"], "incomplete");
    let arguments = done[0]["item"]["arguments"].as_str().unwrap();
    assert!(
        serde_json::from_str::<Value>(arguments).is_err(),
        "arguments are cut off mid-JSON"
    );
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(
        last["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(last["response"]["max_output_tokens"], 300);
    assert_eq!(last["response"]["usage"]["output_tokens"], 300);
}

#[test]
fn a_recorded_output_limit_stop_is_a_measured_truncation() {
    let error = replay(&events()).err().expect("must fail");
    let failure = failure(&error).expect("measured");
    assert!(failure.is_truncated(), "{error:#}");
    assert!(!failure.is_silent());
    assert_eq!(failure.usage().input, 164);
    assert_eq!(failure.usage().output, 300);
    assert!(
        failure.ttft().is_some(),
        "function-call argument deltas are output"
    );
    assert!(error.to_string().contains("max_output_tokens"), "{error:#}");
}

#[test]
fn only_a_measured_valid_output_limit_stop_is_a_truncation() {
    // Another reason.
    let mut other = events();
    terminal(&mut other)["response"]["incomplete_details"]["reason"] = json!("content_filter");
    let error = replay(&other).err().expect("must fail");
    assert!(
        !failure(&error).expect("still measured").is_truncated(),
        "{error:#}"
    );
    assert!(error.to_string().contains("content_filter"), "{error:#}");

    // No reason at all.
    let mut none = events();
    terminal(&mut none)["response"]["incomplete_details"] = Value::Null;
    let error = replay(&none).err().expect("must fail");
    assert!(
        !failure(&error).expect("still measured").is_truncated(),
        "{error:#}"
    );

    // No usage: nothing was measured, so nothing to account or resample.
    let mut unmeasured = events();
    terminal(&mut unmeasured)["response"]["usage"] = Value::Null;
    let error = replay(&unmeasured).err().expect("must fail");
    assert!(failure(&error).is_none(), "{error:#}");

    // Malformed usage is not a measurement either.
    let mut malformed = events();
    terminal(&mut malformed)["response"]["usage"]["output_tokens_details"]["reasoning_tokens"] =
        json!(301);
    let error = replay(&malformed).err().expect("must fail");
    assert!(
        failure(&error).is_none_or(|failure| !failure.is_truncated()),
        "{error:#}"
    );

    // A malformed terminal response is not a confirmed stop.
    let mut invalid = events();
    terminal(&mut invalid)["response"]["status"] = json!("completed");
    let error = replay(&invalid).err().expect("must fail");
    assert!(
        failure(&error).is_none_or(|failure| !failure.is_truncated()),
        "{error:#}"
    );
}

#[test]
fn a_cut_off_item_never_becomes_output() {
    // The stream ends after the cut-off item, before any terminal event.
    let mut events = events();
    events.pop();
    let error = replay(&events).err().expect("must fail");
    assert!(failure(&error).is_none(), "{error:#}");
    assert!(
        error.to_string().contains("before response.completed"),
        "{error:#}"
    );

    // A completed terminal cannot adopt an item the service marked incomplete.
    let mut completed = super::cutoff_tests::events();
    let last = terminal(&mut completed);
    last["type"] = json!("response.completed");
    last["response"]["status"] = json!("completed");
    last["response"]["incomplete_details"] = Value::Null;
    // Recorded completions often carry no terminal output to re-check.
    last["response"]["output"] = json!([]);
    let error = replay(&completed).err().expect("must fail");
    assert!(
        failure(&error).is_none_or(|failure| !failure.is_truncated() && !failure.is_silent()),
        "{error:#}"
    );
    assert!(
        error.to_string().contains("incomplete output item"),
        "{error:#}"
    );
}

#[test]
fn other_unfinished_item_statuses_still_fail_at_once() {
    let mut events = events();
    let done = events
        .iter_mut()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap();
    done["item"]["status"] = json!("in_progress");
    let (tx, _rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    let error = events
        .iter()
        .find_map(|event| acc.event(event, &tx).err())
        .expect("an unfinished completed item is malformed");
    assert!(
        error
            .to_string()
            .contains("incomplete completed output item status"),
        "{error:#}"
    );
}

/// What the service sent in a field report: an unmeasured `response.failed`
/// with an empty id after 14.9 MB of stream. The official client retries every
/// failure except a fixed set of final codes.
fn upstream_ended(code: Option<&str>, usage: Value) -> Value {
    let mut error = json!({"message": "the upstream ended the stream before it finished"});
    if let Some(code) = code {
        error["code"] = json!(code);
    }
    json!({"type": "response.failed", "response": {"id": "", "status": "failed",
        "error": error, "usage": usage}})
}

fn interrupted(error: &anyhow::Error) -> Option<bool> {
    error
        .downcast_ref::<bruh_core::provider::Interrupted>()
        .map(|interrupted| interrupted.retryable)
}

#[test]
fn an_unmeasured_transient_failure_is_retryable_like_the_official_client() {
    for code in [
        None,
        Some("server_error"),
        Some("server_is_overloaded"),
        Some("rate_limit_exceeded"),
    ] {
        let error = replay(&[upstream_ended(code, Value::Null)])
            .err()
            .expect("must fail");
        assert_eq!(interrupted(&error), Some(true), "{code:?}: {error:#}");
        assert!(failure(&error).is_none(), "{code:?}");
        let text = format!("{error:#}");
        assert!(text.contains("the upstream ended the stream"), "{text}");
        assert!(!text.contains("response  failed"), "no empty id: {text}");
        assert!(
            !text.contains("malformed"),
            "a failure needs no success fields: {text}"
        );
        let expected = format!("({})", code.unwrap_or("no error code"));
        assert!(text.contains(&expected), "the code is shown: {text}");
    }
    // An `error` event without a terminal is the same.
    let error = replay(&[json!({"type": "error", "error": {"message": "boom"}})])
        .err()
        .expect("must fail");
    assert_eq!(interrupted(&error), Some(true), "{error:#}");
}

#[test]
fn final_codes_and_measured_failures_are_not_retried() {
    for code in [
        "context_length_exceeded",
        "insufficient_quota",
        "usage_not_included",
        "cyber_policy",
        "invalid_prompt",
        "flex_unavailable",
    ] {
        let error = replay(&[upstream_ended(Some(code), Value::Null)])
            .err()
            .expect("must fail");
        assert_eq!(interrupted(&error), None, "{code}: {error:#}");
    }
    let usage = json!({"input_tokens": 10, "output_tokens": 5});
    let error = replay(&[upstream_ended(None, usage)])
        .err()
        .expect("must fail");
    assert_eq!(interrupted(&error), None, "{error:#}");
    assert!(failure(&error).is_some_and(|failure| failure.usage().output == 5));
}
