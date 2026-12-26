//! Synthetic protocol regressions; the recorded fixture stays in wire.rs.
use super::*;
use bruh_core::event::{EventRx, channel};
use bruh_core::provider::ToolSpec;

const MODEL: &str = "claude-sonnet-4-6";

fn start() -> Value {
    json!({"type":"message_start","message":{
        "id":"msg_protocol","type":"message","role":"assistant","model":MODEL,
        "content":[],"stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":11,"output_tokens":1}
    }})
}

fn delta(reason: Value) -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":{"output_tokens":8}})
}

fn block(index: u64, content: Value) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":content})
}

fn stopped(index: u64) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn text(index: u64) -> Vec<Value> {
    vec![
        block(index, json!({"type":"text","text":"answer"})),
        stopped(index),
    ]
}

fn tool(index: u64, id: &str) -> Vec<Value> {
    vec![
        block(
            index,
            json!({"type":"tool_use","id":id,"name":"bash","input":{}}),
        ),
        stopped(index),
    ]
}

fn replay(events: Vec<Value>) -> Result<Response> {
    let (tx, _rx) = channel();
    let mut acc = Accumulator::new(MODEL);
    for event in events {
        acc.event(&event, &tx)?;
    }
    acc.finish()
}

fn complete(mut blocks: Vec<Value>, reason: Value) -> Vec<Value> {
    let mut events = vec![start()];
    events.append(&mut blocks);
    events.extend([delta(reason), json!({"type":"message_stop"})]);
    events
}

fn measured_failure(events: Vec<Value>, detail: &str) {
    let expected_id = events[0]
        .pointer("/message/id")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let error = replay(events)
        .err()
        .expect("malformed/incomplete wire must not succeed");
    assert!(error.to_string().contains(detail), "{error}");
    assert!(
        error
            .to_string()
            .contains(&format!("response {expected_id}")),
        "{error}"
    );
    let failure = error
        .downcast_ref::<ResponseFailure>()
        .expect("failure keeps measured usage");
    assert_eq!(failure.usage().input, 11);
    // Broken wire and refusals are failures, never the model saying nothing.
    assert!(!failure.is_silent() && !failure.is_resample(), "{error}");
}

#[test]
fn message_lifecycle_and_required_envelopes_are_validated() {
    let mut missing_start = text(0);
    missing_start.extend([delta(json!("end_turn")), json!({"type":"message_stop"})]);
    assert!(
        replay(missing_start)
            .err()
            .expect("expected response failure")
            .to_string()
            .contains("before message_start")
    );
    measured_failure(vec![start(), start()], "duplicate message_start");
    let mut missing_delta = vec![start()];
    missing_delta.extend(text(0));
    missing_delta.push(json!({"type":"message_stop"}));
    measured_failure(missing_delta, "without message_delta");
    let mut missing_stop = vec![start()];
    missing_stop.extend(text(0));
    missing_stop.push(delta(json!("end_turn")));
    measured_failure(missing_stop, "before message_stop");
    let mut after_stop = complete(text(0), json!("end_turn"));
    after_stop.push(stopped(0));
    measured_failure(after_stop, "after message_stop");
    for key in ["id", "type", "role", "model", "content"] {
        let mut malformed = start();
        malformed["message"].as_object_mut().unwrap().remove(key);
        measured_failure(vec![malformed], "malformed message_start");
    }
    let mut events = vec![start()];
    events.extend(text(0));
    events.push(json!({"type":"message_delta","usage":{"output_tokens":8}}));
    measured_failure(events, "expected delta object");
}

#[test]
fn malformed_known_indices_and_payloads_cannot_disappear_beside_prose() {
    for index in [Value::Null, json!("1"), json!(-1), json!(1.5), json!(true)] {
        let mut malformed = block(
            1,
            json!({"type":"tool_use","id":"t1","name":"bash","input":{}}),
        );
        malformed["index"] = index;
        let mut events = vec![start()];
        events.extend(text(0));
        events.push(malformed);
        measured_failure(events, "integer index");
    }
    for kind in [
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
    ] {
        measured_failure(vec![start(), json!({"type":kind})], "integer index");
    }
    for content in [
        Value::Null,
        json!(7),
        json!({}),
        json!({"type":"text"}),
        json!({"type":"text","text":7}),
    ] {
        measured_failure(vec![start(), block(0, content)], "malformed");
    }
    for (content, delta_kind, field) in [
        (json!({"type":"text","text":""}), "text_delta", "text"),
        (
            json!({"type":"thinking","thinking":"","signature":""}),
            "thinking_delta",
            "thinking",
        ),
        (
            json!({"type":"thinking","thinking":"","signature":""}),
            "signature_delta",
            "signature",
        ),
        (
            json!({"type":"tool_use","id":"t1","name":"bash","input":{}}),
            "input_json_delta",
            "partial_json",
        ),
    ] {
        for value in [None, Some(Value::Null), Some(json!(7))] {
            let mut payload = json!({"type":delta_kind});
            if let Some(value) = value {
                payload[field] = value;
            }
            measured_failure(
                vec![
                    start(),
                    block(0, content.clone()),
                    json!({"type":"content_block_delta","index":0,"delta":payload}),
                ],
                "expected string",
            );
        }
    }
}

#[test]
fn indices_cannot_be_overwritten_reused_or_misrouted() {
    let text_block = block(0, json!({"type":"text","text":"first"}));
    measured_failure(
        vec![start(), text_block.clone(), text_block.clone()],
        "duplicate content block",
    );
    measured_failure(
        vec![start(), text_block.clone(), stopped(0), text_block.clone()],
        "duplicate content block",
    );
    measured_failure(vec![start(), stopped(0)], "absent or closed");
    measured_failure(
        vec![start(), text_block.clone(), stopped(0), stopped(0)],
        "absent or closed",
    );
    for events in [vec![start()], vec![start(), text_block.clone(), stopped(0)]] {
        let mut events = events;
        events.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lost"}}));
        measured_failure(events, "absent or closed");
    }
    measured_failure(
        vec![
            start(),
            text_block,
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        ],
        "does not match",
    );
    measured_failure(complete(text(1), json!("end_turn")), "noncontiguous");
    let mut duplicate_id = tool(0, "t1");
    duplicate_id.extend(tool(1, "t1"));
    measured_failure(
        complete(duplicate_id, json!("tool_use")),
        "duplicate tool-use ID",
    );
}

#[test]
fn overlapping_blocks_preserve_content_index_order_and_unknown_lifecycle() {
    let mut blocks = vec![
        block(
            0,
            json!({"type":"thinking","thinking":"thought","signature":"sig"}),
        ),
        block(1, json!({"type":"text","text":"answer"})),
        block(2, json!({"type":"future_block","private":7})),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"future_delta","private":true}}),
        json!({"type":"future_event","private":true}),
        stopped(2),
        stopped(1),
        stopped(0),
    ];
    let response = replay(complete(blocks.clone(), json!("end_turn"))).unwrap();
    assert!(matches!(response.items[0], Item::Reasoning { .. }));
    assert!(matches!(response.items[1], Item::Message { .. }));
    blocks.remove(5);
    measured_failure(
        complete(blocks, json!("end_turn")),
        "unfinished content block",
    );
}

#[test]
fn thinking_signatures_are_complete_snapshots_and_native_fields_survive() {
    let native = json!({"type":"thinking","thinking":"héllo \n","signature":"initial","future":{"signed":"unchanged"}});
    let mut blocks = vec![
        block(0, native.clone()),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"世界"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"older"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":" final\n"}}),
        stopped(0),
    ];
    blocks.extend(text(1));
    let response = replay(complete(blocks, json!("end_turn"))).unwrap();
    let Item::Reasoning {
        opaque: Some(opaque),
        ..
    } = &response.items[0]
    else {
        panic!("missing signed thinking")
    };
    let mut expected = native;
    expected["thinking"] = json!("héllo \n世界");
    expected["signature"] = json!(" final\n");
    assert_eq!(opaque.value, expected);
    assert_eq!(messages(&response.items, MODEL)[0]["content"][0], expected);
    for bad in [
        json!({"type":"thinking","thinking":"t"}),
        json!({"type":"thinking","thinking":1,"signature":"sig"}),
        json!({"type":"thinking","thinking":"t","signature":1}),
    ] {
        measured_failure(vec![start(), block(0, bad)], "expected string");
    }
    let mut unsigned = vec![
        block(0, json!({"type":"thinking","thinking":"t","signature":""})),
        stopped(0),
    ];
    unsigned.extend(text(1));
    let response = replay(complete(unsigned, json!("end_turn"))).unwrap();
    assert!(
        matches!(&response.items[0], Item::Reasoning { text, opaque: None } if text == "t"),
        "{:?}",
        response.items
    );
    assert!(response.items[0].own_opaque(PROVIDER, MODEL).is_none());
    let mut initial = vec![
        block(
            0,
            json!({"type":"thinking","thinking":"","signature":"initial"}),
        ),
        stopped(0),
    ];
    initial.extend(text(1));
    let response = replay(complete(initial, json!("end_turn"))).unwrap();
    assert_eq!(
        response.items[0].own_opaque(PROVIDER, MODEL).unwrap()["signature"],
        "initial"
    );
}

#[test]
fn redacted_blocks_require_valid_data_and_a_stop() {
    for data in [Value::Null, json!(1), json!([])] {
        measured_failure(
            vec![
                start(),
                block(0, json!({"type":"redacted_thinking","data":data})),
            ],
            "expected string data",
        );
    }
    let native = json!({"type":"redacted_thinking","data":"opaque\n","future":"keep"});
    let mut blocks = vec![block(0, native.clone())];
    blocks.extend(text(1));
    measured_failure(
        complete(blocks.clone(), json!("end_turn")),
        "unfinished content block",
    );
    blocks.push(stopped(0));
    let response = replay(complete(blocks, json!("end_turn"))).unwrap();
    assert_eq!(
        response.items[0].own_opaque(PROVIDER, MODEL).unwrap(),
        &native
    );
}

#[test]
fn structural_tool_input_errors_fail_but_argument_strings_stay_verbatim() {
    for input in [Value::Null, json!("{}"), json!([]), json!(4)] {
        measured_failure(
            vec![
                start(),
                block(
                    0,
                    json!({"type":"tool_use","id":"t1","name":"bash","input":input}),
                ),
            ],
            "object input",
        );
    }
    let blocks = vec![
        block(
            0,
            json!({"type":"tool_use","id":"t1","name":"bash","input":{}}),
        ),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"not json\n"}}),
        stopped(0),
    ];
    let response = replay(complete(blocks, json!("tool_use"))).unwrap();
    assert!(matches!(&response.items[0], Item::ToolCall { args, .. } if args == "not json\n"));
}

#[test]
fn terminal_stop_policy_cannot_execute_truncated_or_unauthorized_calls() {
    for reason in [
        "model_context_window_exceeded",
        "pause_turn",
        "unknown_future_reason",
        "",
    ] {
        for blocks in [text(0), tool(0, "t1")] {
            let error = replay(complete(blocks, json!(reason)))
                .err()
                .expect("expected response failure");
            assert!(error.downcast_ref::<ResponseFailure>().is_some(), "{error}");
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
    measured_failure(complete(text(0), Value::Null), "missing stop reason");
    for reason in ["end_turn", "stop_sequence", "refusal"] {
        measured_failure(
            complete(tool(0, "t1"), json!(reason)),
            "authorizing client calls",
        );
    }
    measured_failure(complete(text(0), json!("tool_use")), "without client calls");
    for reason in ["end_turn", "stop_sequence", "refusal"] {
        assert!(replay(complete(text(0), json!(reason))).is_ok());
    }
    assert!(replay(complete(tool(0, "t1"), json!("tool_use"))).is_ok());
    for first in ["max_tokens", "pause_turn", "refusal"] {
        let mut events = vec![start()];
        events.extend(tool(0, "t1"));
        events.extend([
            delta(json!(first)),
            delta(json!("tool_use")),
            json!({"type":"message_stop"}),
        ]);
        measured_failure(events, "conflicting terminal stop reasons");
    }
    let mut events = vec![start(), delta(json!("end_turn"))];
    events.extend(tool(0, "t1"));
    measured_failure(events, "after terminal stop reason");
    let mut events = complete(text(0), json!("end_turn"));
    events.insert(events.len() - 1, delta(Value::Null));
    assert!(replay(events).is_ok());
}

#[test]
fn max_tokens_can_discard_an_unfinished_block_but_not_mask_a_sparse_index() {
    let mut blocks = tool(0, "t1");
    blocks.pop();
    let error = replay(complete(blocks.clone(), json!("max_tokens")))
        .err()
        .expect("a truncated response must not return items");
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_resample() && !failure.is_silent(), "{error}");
    assert!(error.to_string().contains("max_tokens"));
    assert_eq!(failure.usage().output, 8);

    measured_failure(
        complete(blocks.clone(), json!("tool_use")),
        "unfinished content block",
    );
    blocks[0]["index"] = json!(1);
    measured_failure(complete(blocks, json!("max_tokens")), "noncontiguous");
}

#[test]
fn a_refusal_without_model_text_is_reported_as_a_refusal() {
    let refusal = |details: Value| {
        vec![
            start(),
            block(0, json!({"type":"text","text":""})),
            stopped(0),
            json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":details},"usage":{"output_tokens":8}}),
            json!({"type":"message_stop"}),
        ]
    };
    for (details, expected) in [
        (
            json!({"type":"refusal","category":"cyber","explanation":"  Actual provider refusal.\n"}),
            "The model refused this request (category: cyber): Actual provider refusal.",
        ),
        (
            json!({"type":"refusal","explanation":"Actual provider refusal."}),
            "The model refused this request: Actual provider refusal.",
        ),
        (Value::Null, "The model refused this request."),
    ] {
        let response = replay(refusal(details)).unwrap();
        assert!(
            matches!(&response.items[..], [Item::Message { text, .. }] if text == expected),
            "{:?}",
            response.items
        );
    }
    // The model's own refusal prose stands as it is.
    let response = replay(complete(text(0), json!("refusal"))).unwrap();
    assert!(
        !matches!(&response.items[0], Item::Message { text, .. } if text.starts_with("The model refused"))
    );
}

#[test]
fn explicit_wire_errors_keep_usage_and_response_identity() {
    measured_failure(
        vec![
            start(),
            json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        ],
        "overloaded_error: Overloaded",
    );
    measured_failure(
        vec![
            start(),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"answer"}}),
            json!({"type":"error","error":{"type":"api_error","message":"failed"}}),
        ],
        "api_error: failed",
    );
    for event in [json!({}), json!([]), json!({"type":5})] {
        measured_failure(vec![start(), event], "string type");
    }
}

#[test]
fn reasoning_provenance_belongs_to_reported_model_not_requested_route() {
    let actual_model = "claude-opus-4-7";
    let native = json!({"type":"thinking","thinking":"actual-model thought\n","signature":"signature\n","future":{"signed":"unchanged"}});
    let mut message_start = start();
    message_start["message"]["model"] = json!(actual_model);
    let mut blocks = vec![block(0, native.clone()), stopped(0)];
    blocks.extend(text(1));
    let mut events = complete(blocks, json!("end_turn"));
    events[0] = message_start;
    // replay() requests Sonnet, but the serving model reports Opus.
    let response = replay(events).unwrap();
    let Item::Reasoning {
        opaque: Some(opaque),
        ..
    } = &response.items[0]
    else {
        panic!("missing native reasoning")
    };
    assert_eq!(opaque.model, actual_model);
    assert_eq!(opaque.value, native);
    assert_eq!(
        messages(&response.items, actual_model)[0]["content"][0],
        native
    );
    let requested = messages(&response.items, MODEL);
    assert_eq!(
        requested[0]["content"][0],
        json!({"type":"text","text":"actual-model thought"})
    );
    assert!(
        !requested[0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["type"] == "thinking" || block["type"] == "redacted_thinking")
    );

    let mut message_start = start();
    message_start["message"]["model"] = json!(actual_model);
    let redacted = json!({"type":"redacted_thinking","data":"opaque\n","future":"keep"});
    let mut events = vec![message_start, block(0, redacted.clone()), stopped(0)];
    events.extend(text(1));
    events.extend([delta(json!("end_turn")), json!({"type":"message_stop"})]);
    let response = replay(events).unwrap();
    assert_eq!(
        response.items[0]
            .own_opaque(PROVIDER, actual_model)
            .unwrap(),
        &redacted
    );
    assert!(response.items[0].own_opaque(PROVIDER, MODEL).is_none());
    assert_eq!(
        messages(&response.items, actual_model)[0]["content"][0],
        redacted
    );
    assert_eq!(
        messages(&response.items, MODEL)[0]["content"][0]["type"],
        "text"
    );
}

#[test]
fn escaped_name_namespace_is_reserved_and_reverse_routing_stays_deterministic() {
    let imitation = to_wire_tool_name("server.tool");
    // Before namespace reservation, both these neutral names advertised the
    // exact same wire name and the reverse map silently selected the latter.
    let names = ["server.tool".to_string(), imitation];
    let tools: Vec<ToolSpec> = names
        .iter()
        .map(|name| ToolSpec {
            name: name.clone(),
            description: "tool".into(),
            parameters: json!({"type":"object"}),
        })
        .collect();
    let req = Request {
        conversation_id: None,
        model: MODEL,
        effort: None,
        system: "",
        items: &[],
        tools: &tools,
        output: Default::default(),
    };
    let body = request_body(&req, Thinking::Off, 1024);
    assert_ne!(body["tools"][0]["name"], body["tools"][1]["name"]);
    for (index, name) in names.iter().enumerate() {
        let wire_name = body["tools"][index]["name"].as_str().unwrap();
        assert!(valid_tool_identifier(wire_name));
        let (tx, _rx): (_, EventRx) = channel();
        let mut acc = Accumulator::new(MODEL).with_tool_names(names.iter().map(String::as_str));
        for event in complete(
            vec![
                block(
                    0,
                    json!({"type":"tool_use","id":"t1","name":wire_name,"input":{}}),
                ),
                stopped(0),
            ],
            json!("tool_use"),
        ) {
            acc.event(&event, &tx).unwrap();
        }
        let response = acc.finish().unwrap();
        assert!(
            matches!(&response.items[0], Item::ToolCall { name: decoded, .. } if decoded == name)
        );
        assert_eq!(
            messages(&response.items, MODEL)[0]["content"][0]["name"],
            wire_name
        );
        assert_eq!(to_wire_tool_name(name), wire_name);
    }
}
