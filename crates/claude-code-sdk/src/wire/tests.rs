use super::*;
use bruh_core::event;
use bruh_core::item::Image;
use bruh_core::provider::{JsonSchema, OutputOptions, ToolSpec};

fn request<'a>(items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
    Request {
        conversation_id: Some("conversation"),
        model: "alias",
        effort: Some("high"),
        system: "exact system\n",
        items,
        tools,
        output: OutputOptions::default(),
    }
}

fn spec(name: &str) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: "description".into(),
        parameters: json!({"type":"object", "properties":{"value":{"anyOf":[{"const":"x"},{"type":"object", "properties":{"inner":{"type":"string"}}}]}}, "required":["value"], "additionalProperties":false}),
    }
}

fn call(id: &str, name: &str, args: &str) -> Item {
    Item::ToolCall {
        id: id.into(),
        name: name.into(),
        args: args.into(),
        opaque: None,
    }
}

fn result(id: &str) -> Item {
    Item::ToolResult {
        output_kind: Default::default(),
        metadata: Default::default(),
        id: id.into(),
        output: "result text".into(),
        elapsed: None,
        is_error: false,
        presentation: None,
        synthetic: None,
        images: Vec::new(),
    }
}

fn start() -> Value {
    json!({"type":"message_start", "message":{
        "type":"message", "role":"assistant", "id":"msg_1", "model":"resolved-model", "content":[],
        "usage":{"input_tokens":7, "cache_read_input_tokens":10, "cache_creation_input_tokens":3, "output_tokens":1}
    }})
}

fn block_start(index: u64, block: Value) -> Value {
    json!({"type":"content_block_start", "index":index, "content_block":block})
}

fn delta(index: u64, delta: Value) -> Value {
    json!({"type":"content_block_delta", "index":index, "delta":delta})
}

fn block_stop(index: u64) -> Value {
    json!({"type":"content_block_stop", "index":index})
}

fn terminal(reason: &str) -> [Value; 2] {
    [
        json!({"type":"message_delta", "delta":{"stop_reason":reason}, "usage":{"output_tokens":9,"output_tokens_details":{"thinking_tokens":2}}}),
        json!({"type":"message_stop"}),
    ]
}

fn accumulated(events: &[Value], names: &HashMap<String, String>) -> Result<Response> {
    let (tx, _rx) = event::channel();
    let mut acc = Accumulator::new("alias", names);
    for event in events {
        acc.push(event, &tx)?;
    }
    acc.finish()
}

#[test]
fn encodes_exact_prompt_nested_schemas_and_collision_safe_names() {
    let tools = [
        spec("server.tool"),
        spec("server_tool"),
        spec("a very long 名称"),
        spec(&"x".repeat(200)),
    ];
    let items = [Item::user("/not-a-command @not-a-file\n")];
    let encoded = encode(&request(&items, &tools), "resolved-model").unwrap();
    assert_eq!(encoded.config["system"], "exact system\n");
    assert_eq!(encoded.config["model"], "resolved-model");
    assert_eq!(encoded.config["effort"], "high");
    assert_eq!(encoded.config["tool_choice"], "auto");
    assert_eq!(
        encoded.messages[0]["content"][0]["text"],
        "/not-a-command @not-a-file\n"
    );
    assert_eq!(encoded.names.len(), tools.len());
    for (index, tool) in tools.iter().enumerate() {
        let native = encoded.config["tools"][index]["name"].as_str().unwrap();
        assert_eq!(encoded.names[native], tool.name);
        assert!(native.len() + MCP_PREFIX.len() <= 64);
        assert_eq!(
            encoded.config["tools"][index]["parameters"],
            tool.parameters
        );
    }
    let again = encode(&request(&items, &tools), "resolved-model").unwrap();
    assert_eq!(encoded.config, again.config);
}

#[test]
fn none_withholds_tools_but_retains_historical_calls() {
    let tools = [spec("read")];
    let items = [Item::user("read"), call("one", "read", "{}"), result("one")];
    let mut req = request(&items, &tools);
    req.output.tool_choice = ToolChoice::None;
    let encoded = encode(&req, "resolved-model").unwrap();
    assert_eq!(encoded.config["tools"], json!([]));
    assert_eq!(encoded.config["tool_choice"], "none");
    assert!(encoded.names.is_empty());
    assert_eq!(encoded.messages[1]["content"][0]["type"], "tool_use");
}

#[test]
fn rejects_structured_output_and_duplicate_tool_definitions() {
    let items = [Item::user("hello")];
    let mut req = request(&items, &[]);
    req.output.json_schema = Some(JsonSchema {
        name: "schema".into(),
        schema: json!({"type":"object"}),
    });
    assert!(encode(&req, "resolved-model").is_err());
    let duplicate = [spec("read"), spec("read")];
    assert!(encode(&request(&items, &duplicate), "resolved-model").is_err());
}

#[test]
fn encodes_complete_parallel_exchange_images_and_deterministic_ids() {
    let mut image_result = result("invalid.id:1");
    if let Item::ToolResult { images, .. } = &mut image_result {
        images.push(Image {
            media_type: "image/png".into(),
            data: "exact base64 bytes".into(),
        });
    }
    let items = [
        Item::user("look"),
        Item::assistant("checking"),
        call("invalid.id:1", "browser.screenshot", "{\"x\":1}"),
        call("toolu_2", "read", ""),
        image_result,
        result("toolu_2"),
        Item::user("and continue"),
    ];
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    assert_eq!(encoded.messages.len(), 3);
    let calls = encoded.messages[1]["content"].as_array().unwrap();
    let results = encoded.messages[2]["content"].as_array().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(results.len(), 3);
    assert!(valid_id(calls[1]["id"].as_str().unwrap()));
    assert_eq!(calls[1]["id"], results[0]["tool_use_id"]);
    assert_eq!(calls[2]["id"], "toolu_2");
    assert_eq!(calls[2]["input"], json!({}));
    assert_eq!(
        results[0]["content"][1]["source"]["data"],
        "exact base64 bytes"
    );
    assert_eq!(results[2]["text"], "and continue");
}

#[test]
fn a_fresh_query_is_prompted_with_user_text_that_follows_tool_results() {
    let mut failed = result("toolu_1");
    if let Item::ToolResult {
        is_error, images, ..
    } = &mut failed
    {
        *is_error = true;
        images.push(Image {
            media_type: "image/png".into(),
            data: "error image".into(),
        });
    }
    let items = [
        Item::user("look"),
        call("toolu_1", "read", "{}"),
        failed,
        Item::user("summarize"),
        Item::user("only the summary"),
    ];
    let mut encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    assert_eq!(
        encoded.messages.len(),
        3,
        "continuations keep the merged message"
    );
    assert_eq!(encoded.messages[2]["content"].as_array().unwrap().len(), 5);
    let messages = encoded.start_messages();
    assert_eq!(messages.len(), 4);
    let results = messages[2]["content"].as_array().unwrap();
    assert_eq!(
        results.len(),
        3,
        "error images stay with their result batch"
    );
    assert_eq!(results[0]["type"], "tool_result");
    assert_eq!(results[2]["source"]["data"], "error image");
    assert_eq!(
        messages[3],
        json!({"role":"user", "content":[
            {"type":"text", "text":"summarize"}, {"type":"text", "text":"only the summary"}
        ]})
    );

    for items in [
        vec![
            Item::user("look"),
            call("toolu_1", "read", "{}"),
            result("toolu_1"),
        ],
        vec![
            Item::user("look"),
            call("toolu_1", "read", "{}"),
            result("toolu_1"),
            Item::user("between"),
            Item::assistant("done"),
            Item::user("next"),
        ],
    ] {
        let mut encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
        let merged = encoded.messages.clone();
        assert_eq!(encoded.start_messages(), merged);
    }
}

#[test]
fn failures_name_the_provider_once() {
    let acc = Accumulator::new("alias", &HashMap::new());
    for reason in [
        format!("{PROVIDER}: SDK query failed"),
        "SDK query failed".into(),
    ] {
        assert_eq!(
            acc.failure(reason).to_string(),
            "claude-code-sdk: SDK query failed (model=alias, message=unknown)"
        );
    }
}

#[test]
fn empty_results_have_no_empty_image_caption_and_a_stable_text_only_projection() {
    for output in ["", " \n"] {
        for with_image in [false, true] {
            let mut answer = result("one");
            if let Item::ToolResult {
                output: text,
                images,
                ..
            } = &mut answer
            {
                *text = output.into();
                if with_image {
                    images.push(Image {
                        media_type: "image/png".into(),
                        data: "image-bytes".into(),
                    });
                }
            }
            let items = [Item::user("look"), call("one", "read", "{}"), answer];
            let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
            let content = encoded.messages[2]["content"][0]["content"]
                .as_array()
                .unwrap();
            assert_eq!(content.len(), 1);
            if with_image {
                assert_eq!(content[0]["type"], "image");
                assert_eq!(content[0]["source"]["data"], "image-bytes");
            } else {
                assert_eq!(
                    content[0],
                    json!({"type":"text", "text":"(empty tool result)"})
                );
            }
            assert!(
                matches!(&items[2], Item::ToolResult { output: original, .. } if original == output)
            );
        }
    }
}

#[test]
fn ttft_uses_lifecycle_request_start_including_prior_waiting() {
    let (tx, _rx) = event::channel();
    let mut acc =
        Accumulator::new("alias", &HashMap::new()).since(Instant::now() - Duration::from_secs(2));
    for event in [
        start(),
        block_start(0, json!({"type":"text", "text":"answer"})),
        block_stop(0),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    {
        acc.push(&event, &tx).unwrap();
    }
    assert!(acc.finish().unwrap().ttft.unwrap() >= Duration::from_secs(2));
}

#[test]
fn malformed_or_incomplete_history_fails_before_runtime() {
    for items in [
        vec![result("missing")],
        vec![call("one", "read", "{}")],
        vec![
            call("one", "read", "{}"),
            Item::user("interruption"),
            result("one"),
        ],
        vec![
            call("one", "read", "{}"),
            call("two", "read", "{}"),
            result("one"),
            Item::assistant("too soon"),
            result("two"),
        ],
        vec![call("one", "read", "{}"), result("one"), result("one")],
        vec![
            call("one", "read", "{}"),
            result("one"),
            call("one", "read", "{}"),
            result("one"),
        ],
        vec![call("", "read", "{}"), result("")],
    ] {
        assert!(
            encode(&request(&items, &[]), "resolved-model").is_err(),
            "accepted {items:?}"
        );
    }
}

#[test]
fn malformed_historical_arguments_have_an_explicit_lossless_projection() {
    let native = json!({"type":"thinking", "thinking":"unchanged\n", "signature":"signed bytes\n"});
    for args in ["{", "[]", "null", "12", "not JSON\n", "\"a string\""] {
        let mut answer = result("one");
        if let Item::ToolResult { is_error, .. } = &mut answer {
            *is_error = true;
        }
        let items = [
            Item::user("read"),
            Item::Reasoning {
                text: "unchanged\n".into(),
                opaque: Some(Opaque::new(PROVIDER, "resolved-model", native.clone())),
            },
            call("one", "read", args),
            answer,
        ];
        let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
        let content = encoded.messages[1]["content"].as_array().unwrap();
        assert_eq!(content[0], native, "projection modified signed reasoning");
        let explanation = content[1]["text"].as_str().unwrap();
        assert!(explanation.contains("tool call one"));
        assert!(explanation.contains("cannot be represented as a native JSON object"));
        assert!(
            explanation.ends_with(&format!("\n{args}")),
            "lost raw arguments: {explanation}"
        );
        assert_eq!(content[2]["type"], "tool_use");
        assert_eq!(content[2]["input"], json!({}));
        assert_eq!(
            content[2]["id"],
            encoded.messages[2]["content"][0]["tool_use_id"]
        );
        assert_eq!(encoded.messages[2]["content"][0]["is_error"], true);
        assert!(matches!(&items[2], Item::ToolCall { args: original, .. } if original == args));
    }
    for args in ["", " \n"] {
        let items = [call("one", "read", args), result("one")];
        let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
        assert_eq!(encoded.messages[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(encoded.messages[0]["content"][0]["input"], json!({}));
    }
}

#[test]
fn error_result_images_follow_the_entire_parallel_result_batch() {
    let mut results = [result("error_a"), result("success_b"), result("error_c")];
    for (index, result) in results.iter_mut().enumerate() {
        if let Item::ToolResult {
            images, is_error, ..
        } = result
        {
            *is_error = index != 1;
            images.push(Image {
                media_type: "image/png".into(),
                data: format!("image-{index}"),
            });
        }
    }
    let mut items = vec![
        Item::user("look"),
        call("error_a", "read", "{}"),
        call("success_b", "read", "{}"),
        call("error_c", "read", "{}"),
    ];
    items.extend(results);
    items.push(Item::user("continue"));
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    let blocks = encoded.messages[2]["content"].as_array().unwrap();
    assert_eq!(
        blocks
            .iter()
            .map(|block| block["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "tool_result",
            "tool_result",
            "tool_result",
            "text",
            "image",
            "text",
            "image",
            "text"
        ]
    );
    for (index, id) in ["error_a", "success_b", "error_c"].iter().enumerate() {
        assert_eq!(blocks[index]["tool_use_id"], *id);
        assert_eq!(blocks[index]["is_error"], index != 1);
        assert_eq!(blocks[index]["content"][0]["text"], "result text");
        assert_eq!(
            blocks[index]["content"].as_array().unwrap().len(),
            if index == 1 { 2 } else { 1 }
        );
    }
    assert!(blocks[3]["text"].as_str().unwrap().contains("error_a"));
    assert_eq!(blocks[4]["source"]["data"], "image-0");
    assert!(blocks[5]["text"].as_str().unwrap().contains("error_c"));
    assert_eq!(blocks[6]["source"]["data"], "image-2");
    assert_eq!(blocks[1]["content"][1]["source"]["data"], "image-1");
    assert_eq!(blocks[7]["text"], "continue");
}

fn image_history(count: u64, is_error: bool) -> Vec<Item> {
    let mut items = vec![Item::user("inspect these images")];
    for index in 0..count {
        let id = format!("image_{index}");
        items.push(call(&id, "read", "{}"));
        let mut answer = result(&id);
        if let Item::ToolResult {
            images,
            is_error: error,
            ..
        } = &mut answer
        {
            *error = is_error;
            images.push(Image {
                media_type: "image/png".into(),
                data: format!("image-{index}"),
            });
        }
        items.push(answer);
    }
    items
}

fn encoded_images(value: &Value) -> Vec<&str> {
    match value {
        Value::Object(object) if object.get("type").is_some_and(|kind| kind == "image") => {
            vec![value["source"]["data"].as_str().unwrap()]
        }
        Value::Object(object) => object.values().flat_map(encoded_images).collect(),
        Value::Array(array) => array.iter().flat_map(encoded_images).collect(),
        _ => Vec::new(),
    }
}

#[test]
fn image_budget_preserves_forty_complete_exchanges_and_rejects_forty_one() {
    let items = image_history(MAX_IMAGES, false);
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    let messages = Value::Array(encoded.messages);
    let expected: Vec<_> = (0..MAX_IMAGES)
        .map(|index| format!("image-{index}"))
        .collect();
    assert_eq!(encoded_images(&messages), expected);
    let over = image_history(MAX_IMAGES + 1, false);
    let error = encode(&request(&over, &[]), "resolved-model")
        .err()
        .unwrap();
    assert!(
        error
            .to_string()
            .contains("conservative 40-image provider budget")
    );
}

#[test]
fn moved_error_images_count_once_toward_the_same_request_budget() {
    let items = image_history(MAX_IMAGES, true);
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    let messages = Value::Array(encoded.messages);
    let expected: Vec<_> = (0..MAX_IMAGES)
        .map(|index| format!("image-{index}"))
        .collect();
    assert_eq!(encoded_images(&messages), expected);
    assert!(
        encode(
            &request(&image_history(MAX_IMAGES + 1, true), &[]),
            "resolved-model"
        )
        .is_err()
    );
}

#[test]
fn empty_error_image_result_keeps_a_valid_result_and_labeled_image() {
    let mut answer = result("foreign.id");
    if let Item::ToolResult {
        output,
        is_error,
        images,
        ..
    } = &mut answer
    {
        output.clear();
        *is_error = true;
        images.push(Image {
            media_type: "image/png".into(),
            data: "image".into(),
        });
    }
    let items = [call("foreign.id", "read", "{}"), answer];
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    let blocks = encoded.messages[1]["content"].as_array().unwrap();
    assert_eq!(blocks[0]["is_error"], true);
    assert_eq!(
        blocks[0]["content"],
        json!([{"type":"text","text":"(empty tool result)"}])
    );
    assert!(
        blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains(&tool_id("foreign.id").unwrap())
    );
    assert_eq!(blocks[2]["type"], "image");
}

#[test]
fn native_id_collision_with_sanitized_foreign_id_is_rejected() {
    let native = tool_id("foreign.call").unwrap();
    let items = [
        call("foreign.call", "read", "{}"),
        call(&native, "read", "{}"),
        result("foreign.call"),
        result(&native),
    ];
    assert!(encode(&request(&items, &[]), "resolved-model").is_err());
}

#[test]
fn reasoning_replay_requires_namespace_model_and_valid_native_shape() {
    let native = json!({"type":"thinking", "thinking":"native\n", "signature":"signature\n"});
    let items = [
        Item::Reasoning {
            text: "display".into(),
            opaque: Some(Opaque::new(PROVIDER, "resolved-model", native.clone())),
        },
        Item::Reasoning {
            text: " different model\n".into(),
            opaque: Some(Opaque::new(PROVIDER, "other-model", native.clone())),
        },
        Item::Reasoning {
            text: " foreign\n".into(),
            opaque: Some(Opaque::new("foreign", "resolved-model", native.clone())),
        },
        Item::Reasoning {
            text: " malformed\n".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "resolved-model",
                json!({"type":"thinking", "thinking":"x", "signature":12}),
            )),
        },
        Item::Reasoning {
            text: " unsigned\n".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "resolved-model",
                json!({"type":"thinking", "thinking":"x", "signature":""}),
            )),
        },
        Item::user("next"),
    ];
    let encoded = encode(&request(&items, &[]), "resolved-model").unwrap();
    let content = encoded.messages[0]["content"].as_array().unwrap();
    assert_eq!(content[0], native);
    for (index, text) in ["different model", "foreign", "malformed", "unsigned"]
        .iter()
        .enumerate()
    {
        assert_eq!(content[index + 1], json!({"type":"text", "text":text}));
    }
}

#[test]
fn decodes_text_and_per_step_usage_without_double_counting_thinking() {
    let (tx, mut rx) = event::channel();
    let mut acc = Accumulator::new("alias", &HashMap::new());
    let events = [
        start(),
        block_start(0, json!({"type":"text", "text":"hello "})),
        delta(0, json!({"type":"text_delta", "text":"world"})),
        block_stop(0),
    ];
    for event in events.into_iter().chain(terminal("end_turn")) {
        acc.push(&event, &tx).unwrap();
    }
    assert!(acc.is_complete());
    assert!(!acc.has_tool_calls());
    let response = acc.finish().unwrap();
    assert_eq!(response.items, [Item::assistant("hello world")]);
    assert_eq!(
        response.usage,
        Usage {
            input: 20,
            cached_input: 10,
            cache_write: 3,
            output: 9,
            reasoning: 2
        }
    );
    assert!(response.ttft.is_some());
    assert!(matches!(rx.try_recv().unwrap(), Event::TextDelta(s) if s == "hello "));
    assert!(matches!(rx.try_recv().unwrap(), Event::TextDelta(s) if s == "world"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn null_optional_delta_counts_keep_the_initial_usage() {
    let [mut delta, stop] = terminal("end_turn");
    delta["usage"] = json!({
        "input_tokens": null, "cache_read_input_tokens": null,
        "cache_creation_input_tokens": null, "output_tokens": 9,
        "output_tokens_details": null,
    });
    let events = [
        start(),
        block_start(0, json!({"type":"text", "text":"hello"})),
        block_stop(0),
        delta,
        stop,
    ];
    let response = accumulated(&events, &HashMap::new()).unwrap();
    assert_eq!(
        response.usage,
        Usage {
            input: 20,
            cached_input: 10,
            cache_write: 3,
            output: 9,
            reasoning: 0
        }
    );
}

#[test]
fn decodes_signed_reasoning_using_actual_response_model() {
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"thinking", "thinking":"raw\n", "signature":"a"}),
        ),
        delta(0, json!({"type":"thinking_delta", "thinking":"thought\n"})),
        delta(0, json!({"type":"signature_delta", "signature":"b\n"})),
        block_stop(0),
        block_start(1, json!({"type":"text", "text":"answer"})),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    .collect();
    let response = accumulated(&events, &HashMap::new()).unwrap();
    assert_eq!(
        response.items[0],
        Item::Reasoning {
            text: "raw\nthought\n".into(),
            opaque: Some(Opaque::new(
                PROVIDER,
                "resolved-model",
                json!({"type":"thinking", "thinking":"raw\nthought\n", "signature":"ab\n"})
            )),
        }
    );
}

#[test]
fn redacted_reasoning_round_trips_without_inventing_visible_text() {
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"redacted_thinking", "data":"private bytes"}),
        ),
        block_stop(0),
        block_start(1, json!({"type":"text", "text":"answer"})),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    .collect();
    let response = accumulated(&events, &HashMap::new()).unwrap();
    let encoded = encode(&request(&response.items, &[]), "resolved-model").unwrap();
    assert_eq!(
        encoded.messages[0]["content"][0],
        json!({"type":"redacted_thinking", "data":"private bytes"})
    );
}

#[test]
fn parallel_tools_preserve_initial_input_and_streamed_argument_bytes() {
    let names = HashMap::from([("wire".into(), "actual.tool".into())]);
    let args = "{ \"value\": \"x\" }";
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"tool_use", "id":"one", "name":"wire", "input":{"value":"initial"}}),
        ),
        block_stop(0),
        block_start(
            1,
            json!({"type":"tool_use", "id":"two", "name":"mcp__bruh__wire", "input":{}}),
        ),
        delta(1, json!({"type":"input_json_delta", "partial_json":args})),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("tool_use"))
    .collect();
    let response = accumulated(&events, &names).unwrap();
    assert_eq!(
        response.items,
        [
            call("one", "actual.tool", "{\"value\":\"initial\"}"),
            call("two", "actual.tool", args)
        ]
    );
}

/// A model reaching for a native CLI tool (here `Write`) or inventing one gets
/// the call back as data under its own name, for core to reject; with tools
/// withheld there is nothing to reject it against, so it still fails.
#[test]
fn native_and_invented_tools_return_to_core_under_their_own_names() {
    let names = HashMap::from([("wire".into(), "actual.tool".into())]);
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"tool_use", "id":"native", "name":"Write", "input":{"file_path":"/x"}}),
        ),
        block_stop(0),
        block_start(
            1,
            json!({"type":"tool_use", "id":"invented", "name":"mcp__bruh__t_nothing", "input":{}}),
        ),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("tool_use"))
    .collect();
    let response = accumulated(&events, &names).unwrap();
    assert_eq!(
        response.items,
        [
            call("native", "Write", "{\"file_path\":\"/x\"}"),
            call("invented", "t_nothing", "{}")
        ]
    );
    let error = accumulated(&events, &HashMap::new()).err().unwrap();
    assert!(
        error.to_string().contains("unadvertised tool Write"),
        "{error:#}"
    );
}

#[test]
fn malformed_streams_and_unadvertised_tools_fail_closed() {
    let names = HashMap::from([("wire".into(), "actual.tool".into())]);
    for event in [
        block_start(1, json!({"type":"text", "text":"wrong index"})),
        block_start(0, json!({"type":"text"})),
        block_start(
            0,
            json!({"type":"tool_use", "id":"bad.id", "name":"wire", "input":{}}),
        ),
        block_start(
            0,
            json!({"type":"tool_use", "id":"id", "name":"not a wire name", "input":{}}),
        ),
        block_start(0, json!({"type":"tool_use", "id":"id", "name":"wire"})),
        delta(0, json!({"type":"text_delta", "text":"no block"})),
        block_stop(0),
        json!({"type":"message_stop"}),
        start(),
        json!({"type":"invented"}),
        json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"}, "usage":{"output_tokens":null}}),
        json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"}, "usage":{"output_tokens":-1}}),
        json!({"type":"message_delta", "delta":{"stop_reason":"end_turn"}, "usage":{}}),
    ] {
        let error = accumulated(&[start(), event.clone()], &names)
            .err()
            .unwrap_or_else(|| panic!("accepted {event}"));
        assert!(
            error.downcast_ref::<ResponseFailure>().is_some(),
            "lost measured usage: {error}"
        );
    }
}

#[test]
fn malformed_initial_usage_is_not_invented() {
    for value in [json!(-1), json!(1.5), Value::Null, json!("12")] {
        let mut event = start();
        event["message"]["usage"]["input_tokens"] = value;
        let error = accumulated(&[event], &HashMap::new()).err().unwrap();
        assert!(error.downcast_ref::<ResponseFailure>().is_none());
    }
}

#[test]
fn malformed_header_retains_valid_usage() {
    let mut event = start();
    event["message"]["role"] = json!("user");
    let error = accumulated(&[event], &HashMap::new()).err().unwrap();
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert_eq!(failure.usage().input, 20);
    assert!(error.to_string().contains("msg_1"));
}

#[test]
fn result_id_cannot_alias_another_calls_hashed_id() {
    let native = tool_id("foreign.call").unwrap();
    let items = [call("foreign.call", "read", "{}"), result(&native)];
    assert!(encode(&request(&items, &[]), "resolved-model").is_err());
}

#[test]
fn malformed_or_nonobject_arguments_are_returned_verbatim_for_core_validation() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    for args in ["{", "[]", "null", "12", "", " ", "not json\n", "{\"x\":1}"] {
        let events: Vec<_> = [
            start(),
            block_start(
                0,
                json!({"type":"tool_use", "id":"one", "name":"wire", "input":{"initial":true}}),
            ),
            delta(0, json!({"type":"input_json_delta", "partial_json":args})),
            block_stop(0),
        ]
        .into_iter()
        .chain(terminal("tool_use"))
        .collect();
        let response = accumulated(&events, &names).unwrap();
        assert_eq!(response.items, [call("one", "read", args)]);
    }
}

fn wrapper(thinking: &str, signature: &str) -> Value {
    json!({"type":"assistant_thinking", "thinking":thinking, "signature":signature})
}

fn answer() -> impl Iterator<Item = Value> {
    [
        block_start(1, json!({"type":"text", "text":"answer"})),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
}

fn signed(text: &str, signature: &str) -> Item {
    Item::Reasoning {
        text: text.into(),
        opaque: Some(Opaque::new(
            PROVIDER,
            "resolved-model",
            json!({"type":"thinking", "thinking":text, "signature":signature}),
        )),
    }
}

#[test]
fn unsigned_thinking_emits_a_notice_instead_of_printing() {
    let (tx, mut rx) = event::channel();
    let mut acc = Accumulator::new("alias", &HashMap::new());
    for event in [
        start(),
        block_start(0, json!({"type":"thinking", "thinking":"private"})),
        block_stop(0),
    ] {
        acc.push(&event, &tx).unwrap();
    }
    assert!(matches!(rx.try_recv().unwrap(), Event::ReasoningDelta(_)));
    assert!(
        matches!(rx.try_recv().unwrap(), Event::Notice { source, message }
        if source == PROVIDER && message.contains("without a signature") && !message.contains("private"))
    );
}

#[test]
fn unsigned_thinking_keeps_its_text_but_is_never_replayed_as_thinking() {
    for open in [
        json!({"type":"thinking", "thinking":"unsigned"}),
        json!({"type":"thinking", "thinking":"unsigned", "signature":""}),
    ] {
        let events: Vec<_> = [start(), block_start(0, open), block_stop(0)]
            .into_iter()
            .chain(answer())
            .collect();
        let response = accumulated(&events, &HashMap::new()).unwrap();
        assert_eq!(
            response.items,
            [
                Item::Reasoning {
                    text: "unsigned".into(),
                    opaque: None
                },
                Item::assistant("answer")
            ]
        );
        let mut history = response.items;
        history.push(Item::user("next"));
        let encoded = encode(&request(&history, &[]), "resolved-model").unwrap();
        let wire = encoded.messages[0]["content"].to_string();
        assert!(!wire.contains("signature"), "{wire}");
        assert!(!wire.contains("\"type\":\"thinking\""), "{wire}");
    }
}

#[test]
fn unsigned_empty_thinking_before_a_tool_call_does_not_fail_the_response() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    let events: Vec<_> = [
        start(),
        block_start(0, json!({"type":"thinking", "thinking":"", "signature":""})),
        delta(0, json!({"type":"signature_delta", "signature":""})),
        block_stop(0),
        block_start(
            1,
            json!({"type":"tool_use", "id":"one", "name":"wire", "input":{}}),
        ),
        delta(1, json!({"type":"input_json_delta", "partial_json":"{}"})),
        block_stop(1),
    ]
    .into_iter()
    .chain(terminal("tool_use"))
    .collect();
    let response = accumulated(&events, &names).unwrap();
    assert_eq!(response.items, [call("one", "read", "{}")]);
}

#[test]
fn signature_from_the_cli_message_fills_an_empty_stream_signature() {
    let open = block_start(0, json!({"type":"thinking", "thinking":"", "signature":""}));
    let thought = delta(0, json!({"type":"thinking_delta", "thinking":"hm"}));
    let before: Vec<_> = [
        start(),
        open.clone(),
        thought.clone(),
        wrapper("hm", "wrapped"),
        block_stop(0),
    ]
    .into_iter()
    .chain(answer())
    .collect();
    let after: Vec<_> = [
        start(),
        open,
        thought,
        block_stop(0),
        wrapper("hm", "wrapped"),
    ]
    .into_iter()
    .chain(answer())
    .collect();
    for events in [before, after] {
        let response = accumulated(&events, &HashMap::new()).unwrap();
        assert_eq!(response.items[0], signed("hm", "wrapped"));
    }
}

#[test]
fn stream_signature_wins_and_cli_signatures_match_blocks_in_order() {
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"thinking", "thinking":"a", "signature":"stream"}),
        ),
        block_stop(0),
        block_start(
            1,
            json!({"type":"thinking", "thinking":"b", "signature":""}),
        ),
        block_stop(1),
        wrapper("a", "first"),
        wrapper("b", "second"),
        block_start(2, json!({"type":"text", "text":"answer"})),
        block_stop(2),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    .collect();
    let response = accumulated(&events, &HashMap::new()).unwrap();
    assert_eq!(response.items[0], signed("a", "stream"));
    assert_eq!(response.items[1], signed("b", "second"));
}

#[test]
fn a_cli_signature_for_other_text_is_never_applied() {
    let open = block_start(
        0,
        json!({"type":"thinking", "thinking":"mine", "signature":""}),
    );
    let before: Vec<_> = [
        start(),
        open.clone(),
        wrapper("other", "sig"),
        block_stop(0),
    ]
    .into_iter()
    .chain(answer())
    .collect();
    let after: Vec<_> = [start(), open, block_stop(0), wrapper("other", "sig")]
        .into_iter()
        .chain(answer())
        .collect();
    for events in [before, after] {
        let response = accumulated(&events, &HashMap::new()).unwrap();
        assert_eq!(
            response.items[0],
            Item::Reasoning {
                text: "mine".into(),
                opaque: None
            }
        );
    }
}

#[test]
fn an_empty_cli_signature_leaves_the_block_unsigned() {
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"thinking", "thinking":"a", "signature":""}),
        ),
        block_stop(0),
        wrapper("a", ""),
    ]
    .into_iter()
    .chain(answer())
    .collect();
    let response = accumulated(&events, &HashMap::new()).unwrap();
    assert_eq!(
        response.items[0],
        Item::Reasoning {
            text: "a".into(),
            opaque: None
        }
    );
}

#[test]
fn initial_input_is_preserved_when_no_argument_delta_arrives() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    for input in [
        json!({"value":"initial"}),
        json!([]),
        Value::Null,
        json!(12),
        json!("invalid object"),
    ] {
        let events: Vec<_> = [
            start(),
            block_start(
                0,
                json!({"type":"tool_use", "id":"one", "name":"wire", "input":input}),
            ),
            block_stop(0),
        ]
        .into_iter()
        .chain(terminal("tool_use"))
        .collect();
        let response = accumulated(&events, &names).unwrap();
        assert_eq!(response.items, [call("one", "read", &input.to_string())]);
    }
}

#[test]
fn malformed_argument_delta_fields_remain_protocol_failures() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    for value in [Value::Null, json!([]), json!({}), json!(12)] {
        let events = [
            start(),
            block_start(
                0,
                json!({"type":"tool_use", "id":"one", "name":"wire", "input":{}}),
            ),
            delta(0, json!({"type":"input_json_delta", "partial_json":value})),
            block_stop(0),
        ];
        assert!(accumulated(&events, &names).is_err());
    }
}

#[test]
fn empty_reasoning_only_and_truncated_responses_are_measured_failures() {
    // Only an ordinary end_turn that said nothing is the model's silence.
    let cases = [
        (vec![start()], false),
        (
            [vec![start()], terminal("end_turn").to_vec()].concat(),
            true,
        ),
        (
            [
                vec![
                    start(),
                    block_start(0, json!({"type":"text", "text":" \n"})),
                    block_stop(0),
                ],
                terminal("end_turn").to_vec(),
            ]
            .concat(),
            true,
        ),
        (
            [
                vec![
                    start(),
                    block_start(
                        0,
                        json!({"type":"thinking", "thinking":"plan", "signature":"sig"}),
                    ),
                    block_stop(0),
                ],
                terminal("end_turn").to_vec(),
            ]
            .concat(),
            true,
        ),
        (
            [
                vec![
                    start(),
                    block_start(0, json!({"type":"text", "text":"partial"})),
                    block_stop(0),
                ],
                terminal("max_tokens").to_vec(),
            ]
            .concat(),
            false,
        ),
    ];
    for (events, silent) in cases {
        let error = accumulated(&events, &HashMap::new())
            .err()
            .expect("unusable success");
        let failure = error
            .downcast_ref::<ResponseFailure>()
            .expect("missing accounting");
        assert_eq!(failure.usage().input, 20);
        assert_eq!(failure.is_silent(), silent, "{error}");
    }
}

#[test]
fn stop_reason_must_agree_with_calls() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    let events: Vec<_> = [
        start(),
        block_start(
            0,
            json!({"type":"tool_use", "id":"one", "name":"wire", "input":{}}),
        ),
        block_stop(0),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    .collect();
    assert!(accumulated(&events, &names).is_err());
    let events: Vec<_> = [
        start(),
        block_start(0, json!({"type":"text", "text":"answer"})),
        block_stop(0),
    ]
    .into_iter()
    .chain(terminal("tool_use"))
    .collect();
    assert!(accumulated(&events, &names).is_err());
}

#[test]
fn refusals_name_their_cause_and_never_run_cut_calls() {
    let names = HashMap::from([("wire".into(), "read".into())]);
    let refusal = |details: Value| {
        [
            json!({"type":"message_delta", "delta":{"stop_reason":"refusal", "stop_details":details}, "usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ]
    };
    let cyber = json!({"type":"refusal", "category":"cyber",
        "explanation":"Cyber safeguards flagged\nthis message."});
    let call = [
        start(),
        block_start(
            0,
            json!({"type":"tool_use", "id":"one", "name":"wire", "input":{}}),
        ),
        delta(
            0,
            json!({"type":"input_json_delta", "partial_json":"{\"source\":\"cut"}),
        ),
        block_stop(0),
    ];
    let events: Vec<_> = call.iter().cloned().chain(refusal(cyber.clone())).collect();
    let (tx, _rx) = event::channel();
    let mut acc = Accumulator::new("alias", &names);
    for event in &events {
        acc.push(event, &tx).unwrap();
    }
    assert_eq!(acc.boundary(), "final");
    let error = acc
        .finish()
        .err()
        .expect("a refused call is no tool boundary");
    let failure = error
        .downcast_ref::<ResponseFailure>()
        .expect("missing accounting");
    assert!(!failure.is_silent());
    assert_eq!(failure.usage().input, 20);
    let message = error.to_string();
    for expected in [
        "stop_reason=refusal, category=cyber",
        "did not run",
        "Cyber safeguards flagged this message.",
        "message=msg_1",
    ] {
        assert!(message.contains(expected), "{message}");
    }

    let forged = json!({"category":"Cyber\nTOKEN=x", "explanation":"  "});
    let events: Vec<_> = call.iter().cloned().chain(refusal(forged)).collect();
    let message = accumulated(&events, &names).err().unwrap().to_string();
    assert!(message.contains("(stop_reason=refusal);"), "{message}");
    assert!(!message.contains("TOKEN"), "{message}");

    let events: Vec<_> = [start()]
        .into_iter()
        .chain(refusal(cyber.clone()))
        .collect();
    let response = accumulated(&events, &names).unwrap();
    assert_eq!(
        response.items,
        vec![Item::assistant("Cyber safeguards flagged\nthis message.")]
    );

    let events: Vec<_> = [
        start(),
        block_start(0, json!({"type":"text", "text":"partial"})),
        block_stop(0),
    ]
    .into_iter()
    .chain(refusal(cyber))
    .collect();
    let response = accumulated(&events, &names).unwrap();
    assert_eq!(response.items.len(), 1);
    assert!(matches!(&response.items[0], Item::Message { text, .. } if text == "partial"));

    let events: Vec<_> = [start()].into_iter().chain(refusal(json!(null))).collect();
    let error = accumulated(&events, &names).err().unwrap();
    assert!(!error.downcast_ref::<ResponseFailure>().unwrap().is_silent());
}

#[test]
fn message_boundaries_and_failures_are_sticky() {
    let (tx, _rx) = event::channel();
    let mut acc = Accumulator::new("alias", &HashMap::new());
    acc.push(&start(), &tx).unwrap();
    assert!(acc.push(&block_stop(0), &tx).is_err());
    assert!(
        acc.push(&block_start(0, json!({"type":"text", "text":"later"})), &tx)
            .is_err()
    );
    assert!(acc.finish().is_err());
    let events: Vec<_> = [
        start(),
        block_start(0, json!({"type":"text", "text":"answer"})),
        block_stop(0),
    ]
    .into_iter()
    .chain(terminal("end_turn"))
    .chain([start()])
    .collect();
    assert!(accumulated(&events, &HashMap::new()).is_err());
}

#[test]
fn terminal_wire_error_keeps_reason_id_and_measured_usage() {
    let error = accumulated(&[start(), json!({"type":"error", "error":{"type":"overloaded_error", "message":"service unavailable"}})], &HashMap::new()).err().unwrap();
    assert!(error.to_string().contains("overloaded_error"));
    assert!(error.to_string().contains("msg_1"));
    assert_eq!(
        error
            .downcast_ref::<ResponseFailure>()
            .unwrap()
            .usage()
            .input,
        20
    );
}
