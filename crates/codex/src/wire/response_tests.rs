//! Response-reconciliation regressions. Fixture variants below are deterministic
//! transformations of recorded streams, not additional live-service recordings.

use super::*;

const MODEL: &str = "gpt-5.6-sol";
const TEXT: &str = include_str!("../../tests/fixtures/text_reasoning.sse");
const REASONING: &str = include_str!("../../tests/fixtures/reasoning.sse");
const TOOL: &str = include_str!("../../tests/fixtures/tool_call.sse");

fn fixture_events(fixture: &str) -> Vec<Value> {
    fixture
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|payload| serde_json::from_str(payload).expect("recorded SSE must contain valid JSON"))
        .collect()
}

fn kind(event: &Value) -> &str {
    event["type"].as_str().expect("fixture event has a type")
}

fn without_deltas(events: Vec<Value>) -> Vec<Value> {
    events
        .into_iter()
        .filter(|event| !kind(event).ends_with(".delta"))
        .collect()
}

fn completed_items(events: &[Value]) -> Vec<Value> {
    events
        .iter()
        .filter(|event| kind(event) == "response.output_item.done")
        .map(|event| event["item"].clone())
        .collect()
}

fn replay(events: &[Value]) -> Result<(Response, Vec<Event>)> {
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    for event in events {
        acc.event(event, &tx)?;
    }
    let response = acc.finish()?;
    let mut displayed = Vec::new();
    while let Ok(event) = rx.try_recv() {
        displayed.push(event);
    }
    Ok((response, displayed))
}

fn assert_serving_model_provenance(response: &Response, serving_model: &str) {
    assert_eq!(response.items.len(), 2);
    for item in &response.items {
        let opaque = item
            .opaque()
            .expect("recorded reasoning/message must keep native metadata");
        assert_eq!(opaque.model, serving_model);
        assert_eq!(to_wire(item, serving_model).unwrap(), opaque.value);
        if serving_model != MODEL {
            let degraded = to_wire(item, MODEL).unwrap();
            assert_ne!(
                degraded, opaque.value,
                "requested alias must not authorize native replay"
            );
            assert_eq!(degraded["type"], "message");
            assert!(degraded.get("encrypted_content").is_none());
            assert!(degraded.get("id").is_none());
            assert!(degraded.get("phase").is_none());
        }
    }
}

fn expect_failure<T>(result: Result<T>, message: &str) -> anyhow::Error {
    match result {
        Err(error) => error,
        Ok(_) => panic!("{message}"),
    }
}

fn displayed_text(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn assert_seventeen(response: &Response) {
    assert_eq!(response.items.len(), 1);
    let Item::Message {
        role: Role::Assistant,
        text,
        opaque: Some(opaque),
        ..
    } = &response.items[0]
    else {
        panic!("expected a native assistant message: {:?}", response.items);
    };
    assert_eq!(text, "seventeen");
    assert_eq!(opaque.provider, PROVIDER);
    assert_eq!(opaque.model, MODEL);
    let recorded = completed_items(&fixture_events(TEXT));
    assert_eq!(opaque.value["id"], recorded[0]["id"]);
    assert_eq!(opaque.value["phase"], recorded[0]["phase"]);
    assert_eq!(opaque.value["content"][0]["text"], "seventeen");
}

#[test]
fn transformed_recorded_streams_without_deltas_keep_and_display_completed_text() {
    for fixture in [TEXT, REASONING] {
        let recorded = fixture_events(fixture);
        let (expected, _) = replay(&recorded).unwrap();
        let (response, displayed) = replay(&without_deltas(recorded)).unwrap();
        assert_eq!(response.items, expected.items);
        assert_eq!(response.usage, expected.usage);
        let text = response
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Message { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(displayed_text(&displayed), text);
    }
}

#[test]
fn transformed_recorded_output_text_done_recovers_an_empty_message_snapshot() {
    let mut events = without_deltas(fixture_events(TEXT));
    events.retain(|event| kind(event) != "response.content_part.done");
    for event in &mut events {
        if kind(event) == "response.output_item.done" {
            event["item"]["content"] = json!([]);
        }
    }
    let (response, displayed) = replay(&events).unwrap();
    assert_seventeen(&response);
    assert_eq!(displayed_text(&displayed), "seventeen");
}

#[test]
fn transformed_recorded_content_part_done_recovers_an_empty_message_snapshot() {
    let mut events = without_deltas(fixture_events(TEXT));
    events.retain(|event| kind(event) != "response.output_text.done");
    for event in &mut events {
        if kind(event) == "response.output_item.done" {
            event["item"]["content"] = json!([]);
        }
    }
    let (response, displayed) = replay(&events).unwrap();
    assert_seventeen(&response);
    assert_eq!(displayed_text(&displayed), "seventeen");
}

#[test]
fn transformed_recorded_terminal_output_recovers_missing_done_items() {
    for fixture in [TEXT, REASONING, TOOL] {
        let recorded = fixture_events(fixture);
        let completed = completed_items(&recorded);
        let (expected, _) = replay(&recorded).unwrap();
        let mut events = without_deltas(recorded);
        events.retain(|event| kind(event) != "response.output_item.done");
        for event in &mut events {
            if kind(event) == "response.completed" {
                event["response"]["output"] = json!(completed);
            }
        }
        let (response, _) = replay(&events).unwrap();
        assert_eq!(response.items, expected.items);
        assert_eq!(response.usage, expected.usage);
    }
}

#[test]
fn transformed_recorded_overlapping_snapshots_are_deduplicated_in_output_order() {
    let mut events = without_deltas(fixture_events(REASONING));
    let mut completed = completed_items(&events);
    let tool = completed_items(&fixture_events(TOOL)).remove(0);
    completed.push(tool.clone());
    let terminal = events.pop().expect("fixture ends with completion");
    assert_eq!(kind(&terminal), "response.completed");
    events.push(json!({
        "type": "response.output_item.done",
        "output_index": 2,
        "item": tool,
    }));
    // Identical repeated item snapshots and the terminal response.output all
    // describe the same items; none is another executable tool invocation.
    let repeated = events
        .iter()
        .filter(|event| kind(event) == "response.output_item.done")
        .cloned()
        .collect::<Vec<_>>();
    events.extend(repeated);
    let mut terminal = terminal;
    terminal["response"]["output"] = json!(completed);
    events.push(terminal);

    let (response, displayed) = replay(&events).unwrap();
    assert_eq!(response.items.len(), 3);
    let Item::Reasoning {
        opaque: Some(reasoning),
        ..
    } = &response.items[0]
    else {
        panic!("native reasoning must precede its message");
    };
    assert_eq!(reasoning.value, completed[0]);
    let Item::Message {
        opaque: Some(message),
        text,
        ..
    } = &response.items[1]
    else {
        panic!("expected the native assistant message");
    };
    assert_eq!(message.value["id"], completed[1]["id"]);
    assert_eq!(message.value["phase"], completed[1]["phase"]);
    assert_eq!(displayed_text(&displayed), *text);
    let Item::ToolCall { id, name, args, .. } = &response.items[2] else {
        panic!("expected exactly one tool call after the message");
    };
    assert_eq!(id, completed[2]["call_id"].as_str().unwrap());
    assert_eq!(name, completed[2]["name"].as_str().unwrap());
    assert_eq!(args, completed[2]["arguments"].as_str().unwrap());
}

#[test]
fn a_completed_refusal_is_visible_assistant_output_not_a_generic_empty_error() {
    let item = json!({
        "type": "message", "id": "msg_refusal", "role": "assistant",
        "status": "completed", "phase": "final_answer",
        "content": [{"type": "refusal", "refusal": "I cannot help with that request."}],
    });
    let events = [
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        json!({"type": "response.completed", "response": {
            "id": "resp_refusal", "usage": {"input_tokens": 100, "output_tokens": 12},
        }}),
    ];
    let (response, displayed) = replay(&events).unwrap();
    assert!(matches!(
        &response.items[..],
        [Item::Message { role: Role::Assistant, text, opaque: Some(opaque), .. }]
            if text == "I cannot help with that request." && opaque.value == item
    ));
    assert_eq!(
        displayed_text(&displayed),
        "I cannot help with that request."
    );
}

#[test]
fn malformed_completed_message_content_is_not_silently_dropped_beside_valid_prose() {
    for content in [
        Value::Null,
        json!({"type": "output_text", "text": "not an array"}),
        json!([{"type": "output_text"}]),
        json!([{"type": "output_text", "text": null}]),
        json!([{"type": "output_text", "text": 7}]),
        json!([{"type": "refusal"}]),
        json!([{"type": "refusal", "refusal": null}]),
    ] {
        let events = [
            json!({"type": "response.output_item.done", "output_index": 0, "item": {
                "type": "message", "id": "msg_good", "role": "assistant",
                "content": [{"type": "output_text", "text": "Valid prose"}],
            }}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": {
                "type": "message", "id": "msg_bad", "role": "assistant", "content": content,
            }}),
            json!({"type": "response.completed", "response": {"id": "resp_bad"}}),
        ];
        let error = expect_failure(
            replay(&events),
            "malformed known message content was accepted",
        );
        assert!(error.to_string().contains("malformed"), "{error:#}");
        assert!(
            !error.to_string().contains("without usable output"),
            "{error:#}"
        );
    }
}

#[test]
fn transformed_recorded_truly_empty_text_still_fails_with_bounded_wire_shapes() {
    let mut events = without_deltas(fixture_events(REASONING));
    for event in &mut events {
        match kind(event) {
            "response.output_text.done" => event["text"] = json!(""),
            "response.content_part.done" => event["part"]["text"] = json!(""),
            "response.output_item.done" if event["item"]["type"] == "message" => {
                event["item"]["content"][0]["text"] = json!("");
            }
            _ => {}
        }
    }
    let error = expect_failure(
        replay(&events),
        "reasoning plus genuinely empty text was accepted",
    );
    let message = error.to_string();
    assert!(message.contains("without usable output"), "{message}");
    assert!(message.contains("response.output_text.done=1"), "{message}");
    assert!(message.contains("message=1"), "{message}");
    assert!(message.contains("reasoning=1"), "{message}");
    assert!(
        message.contains("text deltas: 0 events/0 chars"),
        "{message}"
    );
    let failure = error
        .downcast_ref::<bruh_core::provider::ResponseFailure>()
        .expect("empty terminal response must preserve measured usage");
    assert_eq!(failure.usage().input, 60);
    assert_eq!(failure.usage().output, 112);
    assert!(failure.is_silent(), "reasoning, then nothing said");
    assert_eq!(failure.usage().reasoning, 65);
}

#[test]
fn transformed_recorded_complete_snapshots_without_terminal_success_are_rejected() {
    for fixture in [TEXT, REASONING, TOOL] {
        let mut events = without_deltas(fixture_events(fixture));
        events.retain(|event| kind(event) != "response.completed");
        let error = expect_failure(
            replay(&events),
            "completed item snapshots are not terminal response success",
        );
        assert!(
            error.to_string().contains("before response.completed"),
            "{error:#}"
        );
    }
}

fn terminal(output: Vec<Value>) -> Value {
    json!({"type": "response.completed", "response": {
        "id": "resp_adversarial", "status": "completed", "output": output,
        "usage": {"input_tokens": 100, "output_tokens": 12,
            "output_tokens_details": {"reasoning_tokens": 3}},
    }})
}

fn text_item(id: &str, text: &str) -> Value {
    json!({"type": "message", "id": id, "role": "assistant",
        "phase": "final_answer", "status": "completed",
        "content": [{"type": "output_text", "text": text}],
    })
}

#[test]
fn content_snapshot_identity_must_match_the_item_at_its_output_index() {
    for before_item in [false, true] {
        for event_kind in ["response.output_text.done", "response.content_part.done"] {
            let mut item = text_item("msg_expected", "");
            item["content"] = json!([]);
            let done = json!({"type": "response.output_item.done", "output_index": 0,
                "item": item});
            let part = if event_kind == "response.output_text.done" {
                json!({"type": event_kind, "output_index": 0, "content_index": 0,
                    "item_id": "msg_wrong", "text": "Injected answer"})
            } else {
                json!({"type": event_kind, "output_index": 0, "content_index": 0,
                    "item_id": "msg_wrong",
                    "part": {"type": "output_text", "text": "Injected answer"}})
            };
            let mut events = if before_item {
                vec![part, done]
            } else {
                vec![done, part]
            };
            events.push(terminal(vec![]));
            assert!(
                replay(&events).is_err(),
                "content from a different item_id was attached by index"
            );
        }
    }
}

#[test]
fn streamed_text_identity_must_match_the_completed_item_at_its_output_index() {
    let events = [
        json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_wrong", "delta": "se"}),
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_expected", "seventeen")}),
        terminal(vec![]),
    ];
    assert!(
        replay(&events).is_err(),
        "a different item's delta became the displayed prefix"
    );
}

#[test]
fn orphan_completed_content_is_not_silently_discarded_beside_an_answer() {
    let events = [
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_good", "Valid answer")}),
        json!({"type": "response.output_text.done", "output_index": 1,
            "content_index": 0, "item_id": "msg_missing", "text": "Lost answer"}),
        terminal(vec![]),
    ];
    assert!(
        replay(&events).is_err(),
        "completed text with no matching item silently disappeared"
    );
}

#[test]
fn duplicate_call_ids_on_distinct_items_cannot_become_two_executable_calls() {
    let first = json!({"type": "function_call", "id": "fc_first", "call_id": "call_same",
        "name": "bash", "arguments": "{}", "status": "completed"});
    let mut second = first.clone();
    second["id"] = json!("fc_second");
    for different_args in [false, true] {
        if different_args {
            second["arguments"] = json!("{\"command\":\"touch marker\"}");
        }
        let events = [
            json!({"type": "response.output_item.done", "output_index": 0, "item": first}),
            json!({"type": "response.output_item.done", "output_index": 1, "item": second}),
            terminal(vec![]),
        ];
        assert!(
            replay(&events).is_err(),
            "distinct wire items reused one executable call_id"
        );
    }
}

#[test]
fn conflicting_streamed_prefixes_are_measured_terminal_failures_without_fallback_display() {
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    for event in [
        json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_conflict", "delta": "wrong"}),
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_conflict", "right")}),
        json!({"type": "response.output_item.done", "output_index": 1,
            "item": text_item("msg_other", "Must not display")}),
    ] {
        acc.event(&event, &tx).unwrap();
    }
    let error = expect_failure(
        acc.event(&terminal(vec![]), &tx),
        "conflicting stream was accepted",
    );
    let failure = error
        .downcast_ref::<bruh_core::provider::ResponseFailure>()
        .expect("terminal reconciliation failure lost its usage");
    assert_eq!(failure.usage().input, 100);
    let mut displayed = Vec::new();
    while let Ok(event) = rx.try_recv() {
        displayed.push(event);
    }
    assert_eq!(displayed_text(&displayed), "wrong");
}

#[test]
fn streamed_content_indices_must_exist_in_the_completed_message() {
    let events = [
        json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 1, "item_id": "msg_content", "delta": "Lost prefix"}),
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_content", "Different part")}),
        terminal(vec![]),
    ];
    assert!(
        replay(&events).is_err(),
        "an unmatched streamed content part disappeared from truth"
    );
}

#[test]
fn completed_parts_may_arrive_after_repeated_empty_item_snapshots_out_of_order() {
    let mut item = completed_items(&fixture_events(TEXT)).remove(0);
    let text = item["content"][0].clone();
    item["content"] = json!([]);
    let item_id = item["id"].clone();
    let done = json!({"type": "response.output_item.done", "output_index": 0, "item": item});
    let events = [
        done.clone(),
        json!({"type": "response.content_part.done", "output_index": 0,
            "content_index": 1, "item_id": item_id,
            "part": {"type": "output_text", "text": "!"}}),
        done,
        json!({"type": "response.content_part.done", "output_index": 0,
            "content_index": 0, "item_id": item_id, "part": text}),
        terminal(vec![]),
    ];
    let (response, displayed) = replay(&events).unwrap();
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen!"));
    assert_eq!(displayed_text(&displayed), "seventeen!");
}

#[test]
fn transformed_recorded_done_items_are_sorted_and_repeated_before_terminal_without_early_display() {
    let completed = completed_items(&fixture_events(REASONING));
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    for (index, item) in [(1, &completed[1]), (0, &completed[0]), (1, &completed[1])] {
        acc.event(
            &json!({"type": "response.output_item.done", "output_index": index,
            "item": item}),
            &tx,
        )
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "snapshot fallback escaped before terminal success"
        );
    }
    acc.event(&terminal(completed.clone()), &tx).unwrap();
    let response = acc.finish().unwrap();
    assert_eq!(response.items.len(), 2);
    assert!(
        matches!(&response.items[0], Item::Reasoning { opaque: Some(opaque), .. }
        if opaque.value == completed[0])
    );
    assert!(
        matches!(&response.items[1], Item::Message { opaque: Some(opaque), .. }
        if opaque.value == completed[1])
    );
}

#[test]
fn malformed_known_delta_payloads_cannot_be_ignored_beside_valid_output() {
    for event_kind in [
        "response.output_text.delta",
        "response.refusal.delta",
        "response.reasoning_text.delta",
        "response.reasoning_summary_text.delta",
        "response.function_call_arguments.delta",
    ] {
        for delta in [None, Some(Value::Null), Some(json!(7)), Some(json!({}))] {
            let mut event = json!({"type": event_kind, "output_index": 0,
                "content_index": 0, "item_id": "msg_good"});
            if let Some(delta) = delta {
                event["delta"] = delta;
            }
            let events = [event, terminal(vec![text_item("msg_good", "Valid answer")])];
            assert!(
                replay(&events).is_err(),
                "malformed {event_kind} silently disappeared"
            );
        }
    }
}

#[test]
fn malformed_native_reasoning_payloads_are_not_saved_for_replay() {
    let recorded = completed_items(&fixture_events(REASONING));
    for encrypted in [json!(7), json!(false), json!({}), json!([])] {
        let mut reasoning = recorded[0].clone();
        reasoning["encrypted_content"] = encrypted;
        let events = [terminal(vec![reasoning, recorded[1].clone()])];
        assert!(
            replay(&events).is_err(),
            "a non-string encrypted_content was kept for native replay"
        );
    }
    for summary in [
        Value::Null,
        json!({}),
        json!([{"type": "summary_text", "text": null}]),
    ] {
        let mut reasoning = recorded[0].clone();
        reasoning["summary"] = summary;
        let events = [terminal(vec![reasoning, recorded[1].clone()])];
        assert!(
            replay(&events).is_err(),
            "a malformed native reasoning summary was kept"
        );
    }
}

#[test]
fn completed_item_snapshots_cannot_carry_explicit_noncompleted_status() {
    let message = text_item("msg_incomplete", "Partial answer");
    let call = completed_items(&fixture_events(TOOL)).remove(0);
    for item in [message, call] {
        for status in [json!("in_progress"), json!("incomplete"), json!(7)] {
            let mut item = item.clone();
            item["status"] = status;
            let events = [terminal(vec![item])];
            assert!(
                replay(&events).is_err(),
                "terminal success promoted an incomplete item to usable output"
            );
        }
    }
}

#[test]
fn malformed_terminal_output_arrays_preserve_measured_failure() {
    for output in [Value::Null, json!(7), json!({})] {
        let mut completed = terminal(vec![]);
        completed["response"]["output"] = output;
        let error = expect_failure(
            replay(&[completed]),
            "non-array terminal output was accepted",
        );
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("malformed measured terminal output lost usage");
        assert_eq!(failure.usage().input, 100);
        assert_eq!(failure.usage().output, 12);
    }
}

#[test]
fn malformed_terminal_output_entries_are_not_ignored_beside_valid_prose() {
    for malformed in [
        Value::Null,
        json!(7),
        json!("item"),
        json!({}),
        json!({"type": null}),
    ] {
        let events = [terminal(vec![
            text_item("msg_good", "Valid answer"),
            malformed,
        ])];
        assert!(
            replay(&events).is_err(),
            "an untyped malformed terminal item was ignored beside prose"
        );
    }
}

#[test]
fn terminal_reconciliation_failures_preserve_the_response_id() {
    let mut completed = terminal(vec![]);
    completed["response"]["output"] = json!(7);
    let error = expect_failure(replay(&[completed]), "malformed terminal was accepted");
    assert!(
        format!("{error:#}").contains("resp_adversarial"),
        "terminal failure lost its response id: {error:#}"
    );
}

#[test]
fn mixed_streamed_and_snapshot_only_messages_display_only_each_missing_suffix() {
    let first = text_item("msg_first", "First");
    let second = text_item("msg_second", "Second");
    let events = [
        json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_first", "delta": "Fi"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": first}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": second}),
        terminal(vec![first, second]),
    ];
    let (response, displayed) = replay(&events).unwrap();
    assert_eq!(response.items.len(), 2);
    assert_eq!(displayed_text(&displayed), "FirstSecond");
    assert!(matches!(&response.items[0], Item::Message { text, .. } if text == "First"));
    assert!(matches!(&response.items[1], Item::Message { text, .. } if text == "Second"));
}

#[test]
fn mixed_streamed_and_snapshot_only_content_parts_display_without_duplicate_prefixes() {
    let mut item = text_item("msg_parts", "seventeen");
    item["content"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "output_text", "text": "!"}));
    let events = [
        json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_parts", "delta": "se"}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
        terminal(vec![item]),
    ];
    let (response, displayed) = replay(&events).unwrap();
    assert_eq!(displayed_text(&displayed), "seventeen!");
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen!"));
}

fn assert_out_of_order_fallback_rejected(earlier_prefix: Option<&str>) {
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    if let Some(prefix) = earlier_prefix {
        acc.event(
            &json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_first", "delta": prefix}),
            &tx,
        )
        .unwrap();
    }
    for event in [
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_first", "First")}),
        json!({"type": "response.output_text.delta", "output_index": 1,
            "content_index": 0, "item_id": "msg_second", "delta": "Second"}),
        json!({"type": "response.output_item.done", "output_index": 1,
            "item": text_item("msg_second", "Second")}),
        json!({"type": "response.output_item.done", "output_index": 2,
            "item": {"type": "function_call", "id": "fc_never_execute",
                "call_id": "call_never_execute", "name": "bash", "arguments": "{}"}}),
    ] {
        acc.event(&event, &tx).unwrap();
    }
    let error = expect_failure(
        acc.event(&terminal(vec![]), &tx),
        "terminal fallback would append earlier text after a later streamed answer",
    );
    let failure = error
        .downcast_ref::<bruh_core::provider::ResponseFailure>()
        .expect("unsafe display ordering must remain a measured terminal failure");
    assert_eq!(failure.usage().input, 100);
    assert_eq!(failure.usage().output, 12);
    let mut displayed = Vec::new();
    while let Ok(event) = rx.try_recv() {
        displayed.push(event);
    }
    assert_eq!(
        displayed_text(&displayed),
        format!("{}Second", earlier_prefix.unwrap_or(""))
    );
    assert!(
        acc.finish().is_err(),
        "rejected terminal exposed executable tool calls"
    );
}

#[test]
fn snapshot_only_earlier_text_cannot_be_appended_after_later_streamed_text() {
    assert_out_of_order_fallback_rejected(None);
}

#[test]
fn earlier_missing_suffix_cannot_be_appended_after_later_streamed_text() {
    assert_out_of_order_fallback_rejected(Some("Fi"));
}

#[test]
fn malformed_terminal_envelopes_cannot_authorize_snapshot_fallback_display() {
    let mut cases = vec![
        json!({"type": "response.completed"}),
        json!({"type": "response.completed", "response": null}),
        json!({"type": "response.completed", "response": []}),
        json!({"type": "response.completed", "response": {}}),
        json!({"type": "response.completed", "response": {"id": 7}}),
        json!({"type": "response.completed", "response": {"id": ""}}),
    ];
    for (field, value) in [
        ("status", json!("in_progress")),
        ("status", Value::Null),
        ("usage", json!({})),
        ("usage", json!([])),
        ("usage", json!({"input_tokens": 100, "output_tokens": "12"})),
        (
            "usage",
            json!({"input_tokens": 100, "output_tokens": 12,
            "output_tokens_details": {"reasoning_tokens": 13}}),
        ),
    ] {
        let mut event = terminal(vec![]);
        event["response"][field] = value;
        cases.push(event);
    }
    for event in cases {
        let (tx, mut rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);
        acc.event(
            &json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_good", "Must not display")}),
            &tx,
        )
        .unwrap();
        assert!(
            acc.event(&event, &tx).is_err(),
            "malformed terminal authorized output: {event}"
        );
        assert!(
            rx.try_recv().is_err(),
            "snapshot fallback displayed despite malformed terminal"
        );
        assert!(
            acc.finish().is_err(),
            "rejected terminal left a successful response behind"
        );
    }
}

#[test]
fn malformed_failure_usage_cannot_become_a_measured_zero_response_failure() {
    for event_kind in ["response.failed", "response.incomplete"] {
        for bad_usage in [
            json!({}),
            json!([]),
            json!({"input_tokens": 100, "output_tokens": "12"}),
            json!({"input_tokens": 100, "output_tokens": 12,
                "input_tokens_details": {"cached_tokens": 101}}),
        ] {
            let (tx, _rx) = bruh_core::event::channel();
            let mut acc = Accumulator::new(MODEL);
            let event = json!({"type": event_kind, "response": {
                "id": "resp_failure", "usage": bad_usage,
                "error": {"message": "Backend failure"},
                "incomplete_details": {"reason": "max_output_tokens"},
            }});
            let error =
                expect_failure(acc.event(&event, &tx), "wire terminal failure was accepted");
            assert!(
                error
                    .downcast_ref::<bruh_core::provider::ResponseFailure>()
                    .is_none(),
                "malformed usage was converted into plausible measured accounting: {error:#}"
            );
        }
    }
}

#[test]
fn missing_text_and_refusal_delta_coordinates_cannot_hide_terminal_output() {
    for event_kind in ["response.output_text.delta", "response.refusal.delta"] {
        for missing in ["output_index", "content_index"] {
            let mut item = text_item("msg_good", "seventeen");
            if event_kind == "response.refusal.delta" {
                item["content"] = json!([{"type": "refusal", "refusal": "seventeen"}]);
            }
            let mut delta = json!({"type": event_kind, "output_index": 0,
                "content_index": 0, "item_id": "msg_good", "delta": "se"});
            delta.as_object_mut().unwrap().remove(missing);
            let events = [
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                delta,
                terminal(vec![]),
            ];
            assert!(
                replay(&events).is_err(),
                "missing {missing} in {event_kind} suppressed terminal fallback"
            );
        }
    }
}

#[test]
fn malformed_present_delta_coordinates_are_not_unkeyed_legacy_events() {
    for (field, value) in [
        ("item_id", json!(7)),
        ("item_id", json!({})),
        ("output_index", json!("0")),
        ("output_index", json!(-1)),
        ("content_index", json!("0")),
        ("content_index", json!(-1)),
    ] {
        let mut delta = json!({"type": "response.output_text.delta", "output_index": 0,
            "content_index": 0, "item_id": "msg_good", "delta": "se"});
        delta[field] = value;
        let events = [delta, terminal(vec![text_item("msg_good", "seventeen")])];
        assert!(
            replay(&events).is_err(),
            "malformed present {field} was treated as absent legacy metadata"
        );
    }
}

#[test]
fn malformed_present_completed_content_coordinates_cannot_fall_back_to_another_field() {
    for event_kind in ["response.output_text.done", "response.content_part.done"] {
        for (field, value) in [("item_id", json!(7)), ("output_index", json!("0"))] {
            let mut item = text_item("msg_good", "");
            item["content"] = json!([]);
            let mut part = json!({"type": event_kind, "output_index": 0,
                "content_index": 0, "item_id": "msg_good", "text": "seventeen",
                "part": {"type": "output_text", "text": "seventeen"}});
            part[field] = value;
            let events = [
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                part,
                terminal(vec![]),
            ];
            assert!(
                replay(&events).is_err(),
                "malformed present {field} in completed content was ignored"
            );
        }
    }
}

#[test]
fn completed_text_cannot_bind_to_nonmessage_items() {
    let call = completed_items(&fixture_events(TOOL)).remove(0);
    let events = [
        json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
        json!({"type": "response.output_text.done", "output_index": 0,
            "content_index": 0, "item_id": call["id"], "text": "Lost output"}),
        terminal(vec![]),
    ];
    assert!(
        replay(&events).is_err(),
        "output_text was silently discarded because its item was a call"
    );
}

#[test]
fn reserved_tool_names_are_distinct_in_advertisement_history_and_reverse_dispatch() {
    let escaped = wire_tool_name("server.tool");
    let escaped_again = wire_tool_name(&escaped);
    let names = [
        "server.tool".to_string(),
        escaped,
        escaped_again,
        "long🦀.ü.tool-".repeat(20),
    ];
    let tools = names
        .iter()
        .map(|name| bruh_core::provider::ToolSpec {
            name: name.clone(),
            description: "test tool".into(),
            parameters: json!({"type": "object"}),
        })
        .collect::<Vec<_>>();
    let history = names
        .iter()
        .enumerate()
        .map(|(index, name)| Item::ToolCall {
            id: format!("call_{index}"),
            name: name.clone(),
            args: "{}".into(),
            opaque: None,
        })
        .collect::<Vec<_>>();
    let body = request_body(
        &Request {
            conversation_id: None,
            model: MODEL,
            effort: None,
            system: "test",
            items: &history,
            tools: &tools,
            output: Default::default(),
        },
        "low",
    );
    let advertised = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    assert_eq!(
        advertised
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        names.len(),
        "a literal safe name must not hijack another name's escaped mapping"
    );
    for (index, name) in names.iter().enumerate() {
        assert_eq!(advertised[index], wire_tool_name(name));
        assert!(advertised[index].is_ascii());
        assert!(advertised[index].len() <= 64);
        assert_eq!(body["input"][index]["name"], advertised[index]);
    }

    let (tx, _rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL).with_tool_names(names.iter().map(String::as_str));
    for (index, wire_name) in advertised.iter().enumerate() {
        acc.event(
            &json!({"type": "response.output_item.done", "output_index": index,
                "item": {"type": "function_call", "id": format!("fc_{index}"),
                    "call_id": format!("call_{index}"), "name": wire_name,
                    "arguments": "{}", "status": "completed"}}),
            &tx,
        )
        .unwrap();
    }
    acc.event(&terminal(vec![]), &tx).unwrap();
    let response = acc.finish().unwrap();
    assert_eq!(response.items.len(), names.len());
    for (index, item) in response.items.iter().enumerate() {
        assert!(matches!(item, Item::ToolCall { id, name, args, .. }
            if *id == format!("call_{index}") && *name == names[index] && args == "{}"));
    }
}

#[test]
fn transformed_recorded_serving_model_controls_provenance_and_native_replay() {
    let serving_model = "gpt-serving-actual";
    let mut events = without_deltas(fixture_events(REASONING));
    for event in &mut events {
        if event.get("response").is_some() {
            event["response"]["model"] = json!(serving_model);
        }
    }
    let (response, _) = replay(&events).unwrap();
    assert_serving_model_provenance(&response, serving_model);
}

#[test]
fn transformed_recorded_terminal_serving_model_overrides_earlier_request_alias() {
    let serving_model = "gpt-serving-final";
    let mut events = without_deltas(fixture_events(REASONING));
    for event in &mut events {
        if kind(event) == "response.completed" {
            event["response"]["model"] = json!(serving_model);
        }
    }
    let (response, _) = replay(&events).unwrap();
    assert_serving_model_provenance(&response, serving_model);
}

#[test]
fn transformed_recorded_missing_model_metadata_retains_requested_model_fallback() {
    let mut events = without_deltas(fixture_events(REASONING));
    for event in &mut events {
        if let Some(response) = event.get_mut("response").and_then(Value::as_object_mut) {
            response.remove("model");
        }
    }
    let (response, _) = replay(&events).unwrap();
    assert_serving_model_provenance(&response, MODEL);
}

#[test]
fn malformed_terminal_serving_model_is_a_measured_failure_before_fallback_display() {
    for model in [json!(7), json!(false), json!({}), json!([])] {
        let mut events = without_deltas(fixture_events(REASONING));
        let terminal = events.last_mut().unwrap();
        assert_eq!(kind(terminal), "response.completed");
        terminal["response"]["model"] = model;
        let (tx, mut rx) = bruh_core::event::channel();
        let mut acc = Accumulator::new(MODEL);
        let terminal = events.pop().unwrap();
        for event in events {
            acc.event(&event, &tx).unwrap();
        }
        let error = expect_failure(
            acc.event(&terminal, &tx),
            "malformed serving model was accepted",
        );
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("malformed terminal serving model lost measured usage");
        assert_eq!(failure.usage().input, 60);
        assert_eq!(failure.usage().output, 112);
        assert_eq!(failure.usage().reasoning, 65);
        assert!(
            rx.try_recv().is_err(),
            "invalid model metadata authorized snapshot fallback"
        );
        assert!(acc.finish().is_err());
    }
}

#[test]
fn invisible_auxiliary_reversed_order_does_not_advance_the_delivery_watermark() {
    let (tx, rx) = bruh_core::event::channel();
    drop(rx);
    let mut acc = Accumulator::new(MODEL);
    for event in [
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_first", "First")}),
        json!({"type": "response.output_text.delta", "output_index": 1,
            "content_index": 0, "item_id": "msg_second", "delta": "Second"}),
        json!({"type": "response.output_item.done", "output_index": 1,
            "item": text_item("msg_second", "Second")}),
        terminal(vec![]),
    ] {
        acc.event(&event, &tx).unwrap();
    }
    let response = acc.finish().unwrap();
    assert!(
        matches!(&response.items[..], [Item::Message { text: first, .. }, Item::Message { text: second, .. }]
        if first == "First" && second == "Second")
    );
}

#[test]
fn earlier_snapshot_text_cannot_be_appended_after_later_displayed_reasoning() {
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL);
    for event in [
        json!({"type": "response.output_item.done", "output_index": 0,
            "item": text_item("msg_first", "First")}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 1,
            "summary_index": 0, "item_id": "rs_later", "delta": "Thinking"}),
        json!({"type": "response.output_item.done", "output_index": 1,
            "item": {"type": "reasoning", "id": "rs_later",
                "summary": [{"type": "summary_text", "text": "Thinking"}],
                "encrypted_content": "opaque"}}),
        json!({"type": "response.output_item.done", "output_index": 2,
            "item": text_item("msg_last", "Last")}),
    ] {
        acc.event(&event, &tx).unwrap();
    }
    let error = expect_failure(
        acc.event(&terminal(vec![]), &tx),
        "earlier snapshot text was appended after later displayed reasoning",
    );
    assert!(
        error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .is_some()
    );
    assert!(matches!(rx.try_recv().unwrap(), Event::ReasoningDelta(text) if text == "Thinking"));
    assert!(
        rx.try_recv().is_err(),
        "terminal failure emitted fallback text"
    );
    assert!(acc.finish().is_err());
}

#[test]
fn history_only_escaped_tool_names_are_reverse_mapped_to_neutral_names() {
    let history = [
        Item::ToolCall {
            id: "call_hist".into(),
            name: "server.tool".into(),
            args: "{}".into(),
            opaque: None,
        },
        Item::ToolResult {
            id: "call_hist".into(),
            output: "ok".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        },
    ];
    let req = Request {
        conversation_id: None,
        model: MODEL,
        effort: None,
        system: "test",
        items: &history,
        tools: &[],
        output: Default::default(),
    };
    let wire_name = wire_tool_name("server.tool");
    assert_ne!(wire_name, "server.tool");

    let (tx, _rx) = bruh_core::event::channel();
    let mut acc = Accumulator::new(MODEL).with_request_tools(&req);
    acc.event(
        &json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "type": "function_call",
                "id": "fc_next",
                "call_id": "call_next",
                "name": wire_name,
                "arguments": "{}",
                "status": "completed"
            }
        }),
        &tx,
    )
    .unwrap();
    acc.event(&terminal(vec![]), &tx).unwrap();
    let response = acc.finish().unwrap();
    assert!(matches!(
        &response.items[..],
        [Item::ToolCall { id, name, args, .. }]
            if id == "call_next" && name == "server.tool" && args == "{}"
    ));
}
