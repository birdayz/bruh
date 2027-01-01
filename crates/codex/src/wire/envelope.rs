//! Validate terminal Responses envelopes before promoting output or accounting.
//!
//! `openai/codex` 9f3d25588b3f0bdf452d4eda919f2c2365a89bba uses a
//! required response ID and optional usage (`codex-api/src/sse/responses.rs`).
//! Absent usage is not a measured zero. Known present counts must be unsigned
//! integers; malformed data must not be repaired into plausible measurements.

use anyhow::{Context, Result, ensure};
use bruh_core::item::Usage;
use serde_json::Value;

pub(super) fn validate_terminal(event: &Value) -> Result<Option<Usage>> {
    let expected_status = match event.get("type").and_then(Value::as_str) {
        Some("response.completed") => "completed",
        Some("response.failed") => "failed",
        Some("response.incomplete") => "incomplete",
        _ => anyhow::bail!("codex: malformed terminal event type"),
    };
    let response = event
        .get("response")
        .filter(|value| value.is_object())
        .context("codex: malformed terminal response: expected response object")?;
    let id = response
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .context("codex: malformed terminal response: expected nonempty string id")?;
    if let Some(status) = response.get("status") {
        ensure!(
            status.as_str() == Some(expected_status),
            "codex: response {id} terminal event carried invalid status (expected {expected_status})"
        );
    }
    validate_usage(response.get("usage"))
        .with_context(|| format!("codex: response {id} has malformed usage"))
}

pub(super) fn validate_usage(raw: Option<&Value>) -> Result<Option<Usage>> {
    let Some(raw) = raw.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    ensure!(raw.is_object(), "expected usage object");
    let input = count(raw, "input_tokens")?;
    let output = count(raw, "output_tokens")?;
    // This unused aggregate is optional for compatible recordings, but a
    // present value must not be mistaken for valid accounting if malformed.
    if raw.get("total_tokens").is_some() {
        count(raw, "total_tokens")?;
    }
    let (cached_input, cache_write) = match details(raw, "input_tokens_details")? {
        Some(details) => (
            optional_count(details, "cached_tokens")?,
            optional_count(details, "cache_write_tokens")?,
        ),
        None => (0, 0),
    };
    let reasoning = match details(raw, "output_tokens_details")? {
        Some(details) => optional_count(details, "reasoning_tokens")?,
        None => 0,
    };
    ensure!(
        cached_input
            .checked_add(cache_write)
            .is_some_and(|cached| cached <= input),
        "cached and cache-write input exceed input_tokens"
    );
    ensure!(reasoning <= output, "reasoning_tokens exceed output_tokens");
    Ok(Some(Usage {
        input,
        output,
        cached_input,
        cache_write,
        reasoning,
    }))
}

fn count(raw: &Value, name: &str) -> Result<u64> {
    raw.get(name)
        .and_then(Value::as_u64)
        .with_context(|| format!("expected unsigned integer {name}"))
}

fn optional_count(raw: &Value, name: &str) -> Result<u64> {
    if raw.get(name).is_none() {
        Ok(0)
    } else {
        count(raw, name)
    }
}

fn details<'a>(raw: &'a Value, name: &str) -> Result<Option<&'a Value>> {
    let Some(details) = raw.get(name).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    ensure!(details.is_object(), "expected {name} object");
    Ok(Some(details))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn completed() -> Value {
        json!({"type":"response.completed","response":{"id":"resp_test","status":"completed","usage":{
            "input_tokens":100,"output_tokens":40,"total_tokens":140,
            "input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10},
            "output_tokens_details":{"reasoning_tokens":30}
        }}})
    }

    #[test]
    fn valid_measured_counts_map_without_adding_cache_or_reasoning_twice() {
        assert_eq!(
            validate_terminal(&completed()).unwrap(),
            Some(Usage {
                input: 100,
                output: 40,
                cached_input: 60,
                cache_write: 10,
                reasoning: 30,
            })
        );
    }

    #[test]
    fn absent_null_usage_and_absent_status_are_compatible_not_measurements() {
        for response in [
            json!({"id":"resp_test"}),
            json!({"id":"resp_test","usage":null}),
        ] {
            assert_eq!(
                validate_terminal(&json!({"type":"response.completed","response":response}))
                    .unwrap(),
                None
            );
        }
        let mut event = completed();
        event["response"].as_object_mut().unwrap().remove("status");
        assert!(validate_terminal(&event).unwrap().is_some());
        event["response"]["usage"]["input_tokens_details"] = Value::Null;
        event["response"]["usage"]["output_tokens_details"] = Value::Null;
        let measured = validate_terminal(&event).unwrap().unwrap();
        assert_eq!(measured.cached_input, 0);
        assert_eq!(measured.reasoning, 0);
    }

    #[test]
    fn missing_or_malformed_terminal_envelopes_cannot_authorize_output() {
        for event in [
            json!({"type":"response.completed"}),
            json!({"type":"response.completed","response":null}),
            json!({"type":"response.completed","response":[]}),
            json!({"type":"response.completed","response":{}}),
            json!({"type":"response.completed","response":{"id":17}}),
            json!({"type":"response.completed","response":{"id":""}}),
            json!({"type":"response.completed","response":{"id":"r","status":"in_progress"}}),
            json!({"type":"response.completed","response":{"id":"r","status":null}}),
        ] {
            assert!(validate_terminal(&event).is_err(), "accepted {event}");
        }
    }

    #[test]
    fn malformed_present_usage_never_becomes_measured_zero() {
        for bad in [
            json!({}),
            json!([]),
            json!(17),
            json!({"input_tokens":"100","output_tokens":40}),
            json!({"input_tokens":100,"output_tokens":-1}),
            json!({"input_tokens":100.5,"output_tokens":40}),
        ] {
            let mut event = completed();
            event["response"]["usage"] = bad;
            assert!(validate_terminal(&event).is_err(), "accepted {event}");
        }
        for pointer in [
            "/response/usage/total_tokens",
            "/response/usage/input_tokens_details/cached_tokens",
            "/response/usage/input_tokens_details/cache_write_tokens",
            "/response/usage/output_tokens_details/reasoning_tokens",
        ] {
            let mut event = completed();
            *event.pointer_mut(pointer).unwrap() = json!("bad");
            let error = validate_terminal(&event).unwrap_err();
            assert!(format!("{error:#}").contains("resp_test"));
        }
        for key in ["input_tokens_details", "output_tokens_details"] {
            let mut event = completed();
            event["response"]["usage"][key] = json!([]);
            assert!(validate_terminal(&event).is_err());
        }
    }

    #[test]
    fn impossible_usage_subsets_and_overflow_are_rejected() {
        for (cached, written, reasoning) in [(90, 20, 30), (60, 10, 41), (u64::MAX, 1, 0)] {
            let mut event = completed();
            event["response"]["usage"]["input_tokens_details"] =
                json!({"cached_tokens":cached,"cache_write_tokens":written});
            event["response"]["usage"]["output_tokens_details"] =
                json!({"reasoning_tokens":reasoning});
            assert!(validate_terminal(&event).is_err());
        }
    }

    #[test]
    fn failure_terminal_statuses_are_validated_without_losing_their_usage() {
        for kind in ["failed", "incomplete"] {
            let mut event = completed();
            event["type"] = json!(format!("response.{kind}"));
            event["response"]["status"] = json!(kind);
            assert!(validate_terminal(&event).unwrap().is_some());
        }
    }
}
