//! The `generateContent` contract against chunks shaped like the live
//! endpoint's (signatures truncated, still valid base64), served locally.

use bruh_core::event::Event;
use bruh_core::item::{Image, Item, Opaque, Role};
use bruh_core::provider::{
    OutputOptions, Provider, Request, ResponseFailure, ToolChoice, ToolSpec,
    is_retryable_interrupted,
};
use serde_json::{Value, json};

use crate::test_server::{Reply, Requests, serve};
use crate::{API_KEY_PROVIDER, Api, GoogleAi, generate};

const SIG_CALL: &str = "Et4CCtsCAWkUfROH5SxXBgsP";
const SIG_TEXT: &str = "Es8KCswKAWkUfRNkTU24eSaE";
const PNG: &str = "iVBORw0KGgo=";
const HYDROGEN: &str = "gemini-4-hydrogen";
const PRO: &str = "gemini-3.5-pro";

fn chunk(data: Value) -> String {
    format!("data: {data}\r\n\r\n")
}

fn usage() -> Value {
    json!({ "promptTokenCount": 50, "cachedContentTokenCount": 20, "candidatesTokenCount": 6, "thoughtsTokenCount": 546, "totalTokenCount": 602 })
}

/// A streamed thought summary, streamed text, then the signature on an empty
/// final text part with the finish reason.
fn text_turn(finish: &str) -> String {
    [
        chunk(json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "**Listing Primes**\n\n", "thought": true }] } }] })),
        chunk(json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "1" }] } }] })),
        chunk(json!({ "candidates": [{ "content": { "role": "model", "parts": [{ "text": "7" }] } }] })),
        chunk(json!({
            "candidates": [{ "content": { "role": "model", "parts": [{ "text": "", "thoughtSignature": SIG_TEXT }] }, "finishReason": finish }],
            "usageMetadata": usage(),
        })),
    ]
    .concat()
}

/// Two parallel calls; only the first is signed, as Gemini does.
fn call_turn() -> String {
    [
        chunk(json!({ "candidates": [{ "content": { "role": "model", "parts": [
            { "functionCall": { "name": "read_file", "args": { "path": "src/auth.py" } }, "thoughtSignature": SIG_CALL },
            { "functionCall": { "name": "read_file", "args": { "path": "src/main.py" } } },
        ] } }] })),
        chunk(json!({ "candidates": [{ "content": { "role": "model", "parts": [] }, "finishReason": "STOP" }], "usageMetadata": usage() })),
    ]
    .concat()
}

fn read_file() -> Vec<ToolSpec> {
    vec![ToolSpec {
        name: "read_file".into(),
        description: "Reads a workspace file.".into(),
        parameters: json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false,
        }),
    }]
}

fn user(text: &str) -> Item {
    Item::Message {
        role: Role::User,
        text: text.into(),
        origin: None,
        opaque: None,
    }
}

fn result(id: &str, output: &str, is_error: bool, images: Vec<Image>) -> Item {
    Item::ToolResult {
        id: id.into(),
        output: output.into(),
        output_kind: Default::default(),
        metadata: Default::default(),
        elapsed: None,
        is_error,
        presentation: None,
        synthetic: None,
        images,
    }
}

fn request<'a>(
    model: &'a str,
    items: &'a [Item],
    tools: &'a [ToolSpec],
    effort: Option<&'a str>,
) -> Request<'a> {
    Request {
        conversation_id: None,
        model,
        effort,
        system: "You are a software engineering agent.",
        items,
        tools,
        output: OutputOptions::default(),
    }
}

#[test]
fn summaries_go_out_with_or_without_a_level_and_never_alone_as_an_empty_config() {
    let items = [Item::user("hi")];
    let body = |level, summaries| {
        crate::generate::request_body(
            &request("gemini-2.5-pro", &items, &[], None),
            "gemini",
            level,
            summaries,
        )
    };
    assert_eq!(
        body(None, true)["generationConfig"],
        json!({ "thinkingConfig": { "includeThoughts": true } })
    );
    assert!(body(None, false).get("generationConfig").is_none());
}

async fn generating(reply: impl Fn() -> Reply + Send + Sync + 'static) -> (GoogleAi, Requests) {
    let (origin, requests) = serve(move |_, _| reply()).await;
    let provider = GoogleAi::api_key_for_test("AIza-test", &origin).with_api(Api::GenerateContent);
    (provider, requests)
}

async fn run(
    provider: &GoogleAi,
    req: Request<'_>,
) -> (anyhow::Result<bruh_core::provider::Response>, Vec<Event>) {
    let (tx, mut rx) = bruh_core::event::channel();
    let result = provider.stream(req, &tx).await;
    drop(tx);
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    (result, events)
}

#[test]
fn the_api_setting_defaults_to_interactions_and_takes_generate_content() {
    assert_eq!(crate::ApiKeySettings::default().api, Api::Interactions);
    let settings: crate::ApiKeySettings =
        serde_json::from_value(json!({ "api": "generate_content" })).unwrap();
    assert_eq!(settings.api, Api::GenerateContent);
    assert!(serde_json::from_value::<crate::ApiKeySettings>(json!({ "api": "chat" })).is_err());
    assert!(
        serde_json::from_value::<crate::Settings>(json!({ "api": "generate_content" })).is_err()
    );
}

#[tokio::test]
async fn mixed_history_replays_as_merged_contents() {
    let (provider, requests) = generating(|| Reply::sse(text_turn("STOP"))).await;
    let items = vec![
        user("Look at this"),
        Item::Reasoning {
            text: "Reading the file first.".into(),
            opaque: Some(Opaque::new(
                API_KEY_PROVIDER,
                HYDROGEN,
                json!({ "signature": SIG_CALL }),
            )),
        },
        Item::ToolCall {
            id: "call_1".into(),
            name: "read_file".into(),
            args: "{\"path\":\"src/auth.py\"}".into(),
            opaque: None,
        },
        result("call_1", "def f(): ...", false, Vec::new()),
        // This model's unsigned thought is dropped.
        Item::Reasoning {
            text: "Hmm.".into(),
            opaque: Some(Opaque::new(API_KEY_PROVIDER, HYDROGEN, json!({}))),
        },
        Item::Message {
            role: Role::Assistant,
            text: "It defines f.".into(),
            origin: None,
            opaque: Some(Opaque::new(
                API_KEY_PROVIDER,
                HYDROGEN,
                json!({ "signature": SIG_TEXT }),
            )),
        },
        user("And the screenshot?"),
        // A Claude turn: its reasoning degrades to prose, its first call gets the sentinel.
        Item::Reasoning {
            text: "Check the screenshot.".into(),
            opaque: Some(Opaque::new(
                "anthropic",
                "claude-opus-5-5",
                json!("anthropic-sig"),
            )),
        },
        Item::ToolCall {
            id: "toolu_2".into(),
            name: "read_file".into(),
            args: "{\"path\":\"shot.png\"}".into(),
            opaque: None,
        },
        Item::ToolCall {
            id: "toolu_3".into(),
            name: "read_file".into(),
            args: "not json".into(),
            opaque: None,
        },
        result(
            "toolu_2",
            "binary file",
            true,
            vec![Image {
                media_type: "image/png".into(),
                data: PNG.into(),
            }],
        ),
        result("toolu_3", "missing", true, Vec::new()),
        result("orphan", "dropped", false, Vec::new()),
    ];
    let tools = read_file();
    let mut req = request(HYDROGEN, &items, &tools, Some("xhigh"));
    req.output.tool_choice = ToolChoice::None;
    run(&provider, req).await.0.unwrap();

    let requests = requests.lock().unwrap();
    let sent = &requests[0];
    assert_eq!(
        sent.path,
        "/models/gemini-4-hydrogen:streamGenerateContent?alt=sse"
    );
    assert_eq!(sent.header("x-goog-api-key"), Some("AIza-test"));
    assert!(sent.header("authorization").is_none());
    let body = sent.json();
    assert_eq!(
        body["systemInstruction"],
        json!({ "parts": [{ "text": "You are a software engineering agent." }] })
    );
    assert_eq!(
        body["generationConfig"],
        json!({ "thinkingConfig": { "thinkingLevel": "xhigh", "includeThoughts": true } })
    );
    assert_eq!(
        body["tools"],
        json!([{ "functionDeclarations": [{
            "name": "read_file",
            "description": "Reads a workspace file.",
            "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] },
        }] }])
    );
    assert_eq!(
        body["toolConfig"],
        json!({ "functionCallingConfig": { "mode": "NONE" } })
    );
    assert_eq!(
        body["contents"],
        json!([
            { "role": "user", "parts": [{ "text": "Look at this" }] },
            { "role": "model", "parts": [
                { "text": "Reading the file first.", "thought": true, "thoughtSignature": SIG_CALL },
                { "functionCall": { "name": "read_file", "args": { "path": "src/auth.py" } } },
            ] },
            { "role": "user", "parts": [
                { "functionResponse": { "name": "read_file", "response": { "output": "def f(): ..." } } },
            ] },
            { "role": "model", "parts": [{ "text": "It defines f.", "thoughtSignature": SIG_TEXT }] },
            { "role": "user", "parts": [{ "text": "And the screenshot?" }] },
            { "role": "model", "parts": [
                { "text": "Check the screenshot." },
                { "functionCall": { "name": "read_file", "args": { "path": "shot.png" } }, "thoughtSignature": "skip_thought_signature_validator" },
                { "functionCall": { "name": "read_file", "args": {} } },
            ] },
            { "role": "user", "parts": [
                { "functionResponse": { "name": "read_file", "response": { "error": "binary file" } } },
                { "inlineData": { "mimeType": "image/png", "data": PNG } },
                { "functionResponse": { "name": "read_file", "response": { "error": "missing" } } },
            ] },
        ])
    );
}

#[tokio::test]
async fn a_model_outside_the_plan_table_sends_no_thinking_config() {
    let (provider, requests) = generating(|| Reply::sse(text_turn("STOP"))).await;
    let items = [user("hi")];
    run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .unwrap();
    // The model is not in the catalog either, so nothing says it thinks.
    let requests = requests.lock().unwrap();
    let body = requests
        .iter()
        .find(|r| r.path.contains(":streamGenerateContent"))
        .unwrap()
        .json();
    assert!(body.get("generationConfig").is_none());
    assert!(body.get("tools").is_none());
    assert!(body.get("toolConfig").is_none());
}

#[tokio::test]
async fn streamed_thoughts_and_text_fold_with_the_signature_on_the_text() {
    let (provider, _) = generating(|| Reply::sse(text_turn("STOP"))).await;
    let items = [user("A prime?")];
    let (result, events) = run(&provider, request(HYDROGEN, &items, &[], None)).await;
    let response = result.unwrap();
    assert_eq!(
        response.items,
        vec![
            Item::Reasoning {
                text: "**Listing Primes**\n\n".into(),
                opaque: Some(Opaque::new(API_KEY_PROVIDER, HYDROGEN, json!({}))),
            },
            Item::Message {
                role: Role::Assistant,
                text: "17".into(),
                origin: None,
                opaque: Some(Opaque::new(
                    API_KEY_PROVIDER,
                    HYDROGEN,
                    json!({ "signature": SIG_TEXT }),
                )),
            },
        ]
    );
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            Event::ReasoningDelta(text) => Some(format!("r:{text}")),
            Event::TextDelta(text) => Some(format!("t:{text}")),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["r:**Listing Primes**\n\n", "t:1", "t:7"]);
    assert_eq!(response.usage.input, 50);
    assert_eq!(response.usage.cached_input, 20);
    assert_eq!(response.usage.output, 552);
    assert_eq!(response.usage.reasoning, 546);
    assert!(response.ttft.is_some());

    // The signed text replays on the same part.
    let contents = generate::contents(&response.items, API_KEY_PROVIDER, HYDROGEN);
    assert_eq!(
        json!(contents),
        json!([{ "role": "model", "parts": [{ "text": "17", "thoughtSignature": SIG_TEXT }] }])
    );
}

#[tokio::test]
async fn parallel_calls_keep_their_signatures_and_replay_verbatim() {
    let (provider, _) = generating(|| Reply::sse(call_turn())).await;
    let items = [user("Read both")];
    let tools = read_file();
    let response = run(&provider, request(HYDROGEN, &items, &tools, None))
        .await
        .0
        .unwrap();
    let [
        Item::ToolCall {
            id: first,
            name,
            args,
            opaque: Some(opaque),
        },
        Item::ToolCall {
            id: second,
            opaque: None,
            ..
        },
    ] = response.items.as_slice()
    else {
        panic!("{:?}", response.items);
    };
    assert_eq!(name, "read_file");
    assert_eq!(args, "{\"path\":\"src/auth.py\"}");
    assert_eq!(opaque.value, json!({ "signature": SIG_CALL }));
    assert_ne!(first, second);

    let mut history = response.items.clone();
    // The second call returned first. Native responses still match by position.
    history.push(result(
        second,
        "b",
        false,
        vec![Image { media_type: "image/png".into(), data: "AQ==".into() }],
    ));
    history.push(result(first, "a", false, Vec::new()));
    assert_eq!(
        json!(generate::contents(&history, API_KEY_PROVIDER, HYDROGEN)),
        json!([
            { "role": "model", "parts": [
                { "functionCall": { "name": "read_file", "args": { "path": "src/auth.py" } }, "thoughtSignature": SIG_CALL },
                { "functionCall": { "name": "read_file", "args": { "path": "src/main.py" } } },
            ] },
            { "role": "user", "parts": [
                { "functionResponse": { "name": "read_file", "response": { "output": "a" } } },
                { "functionResponse": { "name": "read_file", "response": { "output": "b" } } },
                { "inlineData": { "mimeType": "image/png", "data": "AQ==" } },
            ] },
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn stop_finishes_before_late_events_or_transport_idle() {
    use futures_util::{StreamExt, stream};

    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    let (tx, _rx) = bruh_core::event::channel();
    for (suffix, stall) in [(call_turn(), false), (String::new(), true)] {
        let bytes = bytes::Bytes::from(text_turn("STOP") + &suffix);
        let body = stream::iter([Ok(bytes)]).chain(stream::pending().take(usize::from(stall)));
        let (items, usage, _) = provider
            .generation(
                &request(PRO, &[], &[], None),
                std::time::Instant::now(),
                body,
                &tx,
            )
            .await
            .unwrap();
        assert_eq!(usage.input, 50);
        assert_eq!(usage.output, 552);
        assert!(matches!(items.last(), Some(Item::Message { text, .. }) if text == "17"));
        assert!(
            items
                .iter()
                .all(|item| !matches!(item, Item::ToolCall { .. }))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_empty_finish_reason_is_not_terminal_and_a_usage_trailer_is_optional() {
    use futures_util::{StreamExt, stream};

    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    let (tx, _rx) = bruh_core::event::channel();
    let preamble = chunk(json!({"candidates":[{"content":{"parts":[{"text":"1"}]},"finishReason":""}]}));
    let stop = chunk(json!({"candidates":[{"content":{"parts":[{"text":"7"}]},"finishReason":"STOP"}]}));
    for suffix in [Some(chunk(json!({"candidates":[],"usageMetadata":usage()}))), None] {
        let expect_usage = suffix.is_some();
        let parts = [Some(preamble.clone()), Some(stop.clone()), suffix];
        let body = stream::iter(parts.into_iter().flatten().map(|s| Ok(bytes::Bytes::from(s))))
            .chain(stream::pending());
        let started = tokio::time::Instant::now();
        let (items, usage, _) = provider
            .generation(&request(PRO, &[], &[], None), std::time::Instant::now(), body, &tx)
            .await
            .unwrap();
        let expected = if expect_usage {
            std::time::Duration::ZERO
        } else {
            std::time::Duration::from_secs(1)
        };
        assert_eq!(started.elapsed(), expected);
        assert!(matches!(&items[..], [Item::Message { text, .. }] if text == "17"));
        assert_eq!(usage.input, if expect_usage { 50 } else { 0 });
    }
}

#[tokio::test]
async fn generate_content_only_classifies_measured_empty_stops_as_silent() {
    for (metadata, expected) in [
        (None, None),
        (Some(json!({})), None),
        (Some(json!({"promptTokenCount":0})), Some((0, 0))),
        (Some(json!({"thoughtsTokenCount":12})), Some((0, 12))),
        (Some(usage()), Some((50, 546))),
    ] {
        let (provider, _) = generating(move || {
            let mut end = json!({"candidates":[{"finishReason":"STOP"}]});
            if let Some(metadata) = &metadata {
                end["usageMetadata"] = metadata.clone();
            }
            Reply::sse(chunk(end))
        }).await;
        let error = run(&provider, request(PRO, &[], &[], None))
            .await.0.err().expect("an empty response cannot succeed");
        let failure = error.downcast_ref::<ResponseFailure>();
        assert_eq!(failure.is_some_and(ResponseFailure::is_silent), expected.is_some());
        assert_eq!(failure.map(|f| (f.usage().input, f.usage().reasoning)), expected);
    }
}

#[tokio::test]
async fn generate_content_silence_preserves_separate_measurements() {
    let measurement = chunk(json!({"usageMetadata":{"promptTokenCount":50}}));
    let empty_metadata = chunk(json!({"usageMetadata":{}}));
    let stop = chunk(json!({"candidates":[{"finishReason":"STOP"}]}));
    let stop_with_empty_metadata = chunk(json!({"candidates":[{"finishReason":"STOP"}],"usageMetadata":{}}));
    for reply in [
        stop.clone() + &measurement,
        stop_with_empty_metadata.clone() + &measurement,
        measurement.clone() + &stop + &empty_metadata,
        measurement.clone() + &stop_with_empty_metadata,
    ] {
        let (provider, _) = generating(move || Reply::sse(reply.clone())).await;
        let error = run(&provider, request(PRO, &[], &[], None))
            .await.0.err().expect("an empty response cannot succeed");
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert!(failure.is_silent());
        assert_eq!(failure.usage().input, 50);
    }
}

#[tokio::test]
async fn malformed_generate_content_calls_fail_beside_valid_text() {
    for (call, trailer) in [(json!({"args":{}}), false), (json!({"name":" ","args":{}}), false), (json!({"name":"read_file","args":123}), true)] {
        let mut response = json!({"candidates":[{"content":{"parts":[{"text":"ok"},{"functionCall":call},{"text":"ignored"}]},"finishReason":"STOP"}]});
        let reply = if trailer {
            chunk(response) + &chunk(json!({"usageMetadata":usage()}))
        } else {
            response["usageMetadata"] = usage();
            chunk(response)
        };
        let (provider, _) = generating(move || Reply::sse(reply.clone())).await;
        let (result, events) = run(&provider, request(PRO, &[], &[], None)).await;
        let error = result.err().expect("malformed calls must not execute");
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert_eq!((failure.usage().input, failure.usage().output), (50, 552));
        assert!(format!("{error:#}").contains("malformed function_call"));
        assert!(!is_retryable_interrupted(&error));
        assert!(!events.iter().any(|event| matches!(event, Event::TextDelta(text) if text == "ignored")));
    }
}

#[tokio::test(start_paused = true)]
async fn an_unterminated_malformed_call_returns_its_validation_error() {
    use futures_util::{StreamExt, stream};

    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    let (tx, _rx) = bruh_core::event::channel();
    let reply = chunk(json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read_file","args":123}}]}}]}));
    let body = stream::iter([Ok(bytes::Bytes::from(reply))]).chain(stream::pending());
    let started = tokio::time::Instant::now();
    let error = provider
        .generation(&request(PRO, &[], &[], None), std::time::Instant::now(), body, &tx)
        .await.unwrap_err();
    assert!(error.to_string().contains("malformed function_call"));
    assert!(!is_retryable_interrupted(&error));
    assert_eq!(started.elapsed(), std::time::Duration::from_secs(1));
}

#[tokio::test]
async fn truncated_refused_blocked_and_error_streams_fail() {
    let items = [user("hi")];

    let (provider, _) = generating(|| Reply::sse(text_turn("MAX_TOKENS"))).await;
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(error.to_string().contains("output limit"), "{error:#}");
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_truncated() && failure.usage().output > 0);

    let (provider, _) = generating(|| {
        Reply::sse(chunk(json!({"candidates":[{"finishReason":"MAX_TOKENS"}]})))
    }).await;
    let error = run(&provider, request(PRO, &items, &[], None)).await.0.err().unwrap();
    assert!(!error.downcast_ref::<ResponseFailure>().unwrap().is_resample());

    let (provider, _) = generating(|| Reply::sse(text_turn("SAFETY"))).await;
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(error.to_string().contains("SAFETY"), "{error:#}");

    let (provider, _) = generating(|| {
        Reply::sse(chunk(json!({ "promptFeedback": { "blockReason": "PROHIBITED_CONTENT" }, "usageMetadata": { "promptTokenCount": 4 } })))
    })
    .await;
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("PROHIBITED_CONTENT"),
        "{error:#}"
    );

    let (provider, _) = generating(|| {
        Reply::sse(chunk(
            json!({ "candidates": [{ "content": { "parts": [{ "text": "par" }] } }] }),
        ))
    })
    .await;
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(is_retryable_interrupted(&error), "{error:#}");

    let (provider, _) = generating(|| {
        Reply::sse(chunk(json!({ "error": { "code": 503, "message": "The model is overloaded.", "status": "UNAVAILABLE" } })))
    })
    .await;
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(is_retryable_interrupted(&error), "{error:#}");
}

#[tokio::test]
async fn a_refused_request_is_classified_like_interactions() {
    let (provider, _) = generating(|| {
        Reply::json(
            400,
            json!({ "error": { "code": 400, "message": "API key not valid. Please pass a valid API key.", "status": "INVALID_ARGUMENT" } }),
        )
    })
    .await;
    let items = [user("hi")];
    let error = run(&provider, request(PRO, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(error.to_string().contains("API key not valid"), "{error:#}");
    assert!(!is_retryable_interrupted(&error));
}

fn header_settings(pairs: &[(&str, &str)], base_url: &str) -> crate::ApiKeySettings {
    crate::ApiKeySettings {
        api_key: Some("AIza-test".into()),
        base_url: Some(base_url.into()),
        extra_headers: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..crate::ApiKeySettings::default()
    }
}

async fn sent_headers(
    api: Api,
    conversation_id: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let (origin, requests) = serve(|_, _| Reply::sse(text_turn("STOP"))).await;
    let mut settings = header_settings(
        &[
            ("X-Claude-Code-Session-Id", "{conversation_id}"),
            ("X-Team", "core"),
        ],
        &origin,
    );
    settings.api = api;
    let mut provider = GoogleAi::api_key_from_settings(settings).unwrap();
    provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let items = [user("hi")];
    let mut req = request(HYDROGEN, &items, &[], None);
    req.conversation_id = conversation_id;
    let _ = run(&provider, req).await;
    requests.lock().unwrap()[0].headers.clone()
}

#[tokio::test]
async fn extra_headers_carry_the_conversation_id_and_are_omitted_without_one() {
    for api in [Api::Interactions, Api::GenerateContent] {
        let sent = sent_headers(api, Some("session-1")).await;
        assert_eq!(sent["x-claude-code-session-id"], "session-1");
        assert_eq!(sent["x-team"], "core");
        assert_eq!(sent["x-goog-api-key"], "AIza-test");
        let sent = sent_headers(api, None).await;
        assert!(!sent.contains_key("x-claude-code-session-id"));
        assert_eq!(sent["x-team"], "core");
    }
}

#[test]
fn extra_headers_reject_unknown_variables_and_reserved_names_for_both_types() {
    for pairs in [
        &[("X-A", "{session}")][..],
        &[("X-Goog-Api-Key", "k")][..],
        &[("Authorization", "Bearer x")][..],
        &[("DPoP", "proof")][..],
        &[("User-Agent", "x")][..],
    ] {
        let error = GoogleAi::api_key_from_settings(header_settings(pairs, "http://127.0.0.1:9"))
            .err()
            .expect("must fail");
        assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
        let settings = crate::Settings {
            extra_headers: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..crate::Settings::default()
        };
        let error = GoogleAi::plan_from_settings(settings)
            .err()
            .expect("must fail");
        assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
    }
}

#[tokio::test]
async fn generate_content_deduplicates_an_identical_call_id_replay() {
    for conflict in [false, true] {
        let first = json!({"functionCall":{"id":"stable","name":"read_file","args":{"path":"example"}},"thoughtSignature":"===="});
        let mut second = first.clone();
        second.as_object_mut().unwrap().remove("thoughtSignature");
        if conflict {
            second["functionCall"]["args"]["path"] = json!("different");
        }
        let reply = [
            chunk(json!({"candidates":[{"content":{"parts":[first]}}]})),
            chunk(json!({"candidates":[{"content":{"parts":[second]}}]})),
            chunk(json!({"candidates":[{"content":{"parts":[{"thoughtSignature":SIG_CALL}]},"finishReason":"STOP"}],"usageMetadata":usage()})),
        ].concat();
        let (provider, _) = generating(move || Reply::sse(reply.clone())).await;
        let (response, _) = run(&provider, request(PRO, &[], &[], None)).await;
        if conflict {
            let error = response.err().expect("conflicting reuse should fail");
            assert!(error.to_string().contains("conflicting"));
            let failure = error.downcast_ref::<ResponseFailure>().unwrap();
            assert_eq!(failure.usage().input, 50);
        } else {
            let items = response.unwrap().items;
            assert!(matches!(&items[..], [Item::ToolCall { id, name, args, .. }]
                if id == "stable" && name == "read_file" && args == r#"{"path":"example"}"#));
            let history = generate::contents(&items, API_KEY_PROVIDER, PRO);
            assert_eq!(history[0]["parts"][0]["thoughtSignature"], SIG_CALL);
        }
    }
}

#[test]
fn two_responses_to_the_same_request_mint_distinct_call_ids() {
    let items = [user("Read both")];
    let tools = read_file();
    let req = request(HYDROGEN, &items, &tools, None);
    let (tx, _rx) = bruh_core::event::channel();
    let call = json!({ "functionCall": { "name": "read_file", "args": {} } });
    let mint = || -> Vec<String> {
        let mut fold = generate::Fold::new(API_KEY_PROVIDER, &req, std::time::Instant::now());
        fold.event(
            &json!({ "candidates": [{ "content": { "role": "model", "parts": [call, call] } }] }),
            &tx,
        )
        .unwrap();
        fold.finish()
            .unwrap()
            .into_iter()
            .filter_map(|item| match item {
                Item::ToolCall { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    };
    let (first, second) = (mint(), mint());
    assert_eq!((first.len(), second.len()), (2, 2));
    assert_ne!(first[0], first[1]);
    // Nothing in the request tells them apart, and compaction may shorten it:
    // the ids are unique by construction.
    assert!(
        first.iter().all(|id| !second.contains(id)),
        "{first:?} {second:?}"
    );
}
