//! The Interactions contract against frames shaped like the live endpoint's
//! (signatures truncated, still valid base64), served locally.

use std::path::Path;

use bruh_core::event::Event;
use bruh_core::item::{Image, Item, Opaque, Role};
use bruh_core::provider::quota::{QuotaApplicability, QuotaRefresh, QuotaStatus};
use bruh_core::provider::{
    OutputOptions, Provider, Request, ResponseFailure, ToolChoice, ToolSpec,
    is_retryable_interrupted,
};
use serde_json::{Value, json};

use crate::oauth::{self, Credentials};
use crate::test_server::{Reply, Requests, serve};
use crate::{GoogleAi, PLAN_PROVIDER, wire};

const SIG_CALL: &str = "Et4CCtsCAWkUfROH5SxXBgsP";
const SIG_SUMMARY: &str = "Es8KCswKAWkUfRNkTU24eSaE";
const PNG: &str = "iVBORw0KGgo=";
const HYDROGEN: &str = "gemini-4-hydrogen";

fn frame(kind: &str, mut data: Value) -> String {
    data["event_type"] = json!(kind);
    format!("event: {kind}\ndata: {data}\n\n")
}

fn completed(status: &str, usage: Value) -> String {
    frame(
        "interaction.completed",
        json!({ "interaction": { "id": "", "status": status, "usage": usage } }),
    )
}

const DONE: &str = "event: done\ndata: [DONE]\n\n";

/// A signature-only thought, then a streamed function call.
fn tool_call_turn() -> String {
    [
        frame("interaction.created", json!({ "interaction": { "status": "in_progress" } })),
        frame("step.start", json!({ "index": 0, "step": { "type": "thought" } })),
        frame(
            "step.delta",
            json!({ "index": 0, "delta": { "signature": SIG_CALL, "type": "thought_signature" } }),
        ),
        frame("step.stop", json!({ "index": 0 })),
        frame(
            "step.start",
            json!({ "index": 1, "step": { "id": "call_14541487277061560791", "type": "function_call", "name": "read_file", "arguments": {} } }),
        ),
        frame(
            "step.delta",
            json!({ "index": 1, "delta": { "arguments": "{\"path\":\"src/auth.py\"}", "type": "arguments_delta" } }),
        ),
        frame("step.stop", json!({ "index": 1 })),
        completed(
            "requires_action",
            json!({ "total_tokens": 184, "total_input_tokens": 110, "total_cached_tokens": 0, "total_output_tokens": 26, "total_thought_tokens": 48 }),
        ),
        DONE.into(),
    ]
    .concat()
}

/// A thought summary, its signature, then the answer.
fn summary_turn(status: &str) -> String {
    [
        frame("step.start", json!({ "index": 0, "step": { "type": "thought" } })),
        frame(
            "step.delta",
            json!({ "index": 0, "delta": { "content": { "text": "**Listing Prime Numbers**\n\n", "type": "text" }, "type": "thought_summary" } }),
        ),
        frame(
            "step.delta",
            json!({ "index": 0, "delta": { "signature": SIG_SUMMARY, "type": "thought_signature" } }),
        ),
        frame("step.stop", json!({ "index": 0 })),
        frame("step.start", json!({ "index": 1, "step": { "type": "model_output" } })),
        frame("step.delta", json!({ "index": 1, "delta": { "text": "17", "type": "text" } })),
        frame("step.stop", json!({ "index": 1 })),
        completed(
            status,
            json!({ "total_tokens": 602, "total_input_tokens": 50, "total_cached_tokens": 20, "total_output_tokens": 6, "total_thought_tokens": 546 }),
        ),
        DONE.into(),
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

/// A signed-in plan whose access token is fresh, so no refresh is needed.
fn signed_in(path: &Path) {
    oauth::save(
        path,
        &Credentials {
            access_token: "ya29.token".into(),
            refresh_token: "1//refresh".into(),
            expires_at: oauth::unix_millis() + 3_600_000,
            scope: Some(format!("openid {}", oauth::PLAN_SCOPE)),
            account_id: "sub".into(),
            email: Some("me@example.com".into()),
            refresh_expires_at: None,
            dpop_key: crate::dpop::DpopKey::generate().unwrap().pkcs8().into(),
            dpop_nonce: None,
            ended: None,
        },
    )
    .unwrap();
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    provider: GoogleAi,
    requests: Requests,
}

async fn plan<F>(respond: F) -> Fixture
where
    F: Fn(&crate::test_server::Recorded, usize) -> Reply + Send + Sync + 'static,
{
    plan_with(crate::ApiAuth::Bearer, respond).await
}

async fn plan_with<F>(api_auth: crate::ApiAuth, respond: F) -> Fixture
where
    F: Fn(&crate::test_server::Recorded, usize) -> Reply + Send + Sync + 'static,
{
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("google-ai-ultra.json");
    signed_in(&path);
    let (origin, requests) = serve(respond).await;
    let provider = GoogleAi::plan_for_test(path.clone(), &origin, &origin).with_api_auth(api_auth);
    Fixture {
        _dir: dir,
        path,
        provider,
        requests,
    }
}

async fn run(
    fixture: &Fixture,
    req: Request<'_>,
) -> (anyhow::Result<bruh_core::provider::Response>, Vec<Event>) {
    let (tx, mut rx) = bruh_core::event::channel();
    let result = fixture.provider.stream(req, &tx).await;
    drop(tx);
    let mut events = Vec::new();
    while let Some(event) = rx.recv().await {
        events.push(event);
    }
    (result, events)
}

#[test]
fn the_catalog_follows_the_plan_rules() {
    use crate::catalog::plan_model;
    let flash = plan_model("gemini-3.5-flash-lite").unwrap();
    assert_eq!(flash.efforts, ["minimal", "low", "medium", "high"]);
    assert_eq!(flash.default_effort, "low");
    assert!(!flash.efforts.contains(&"none"));
    assert_eq!(
        plan_model("gemini-4-carbon").unwrap().efforts,
        ["low", "medium", "high"]
    );
    assert_eq!(
        plan_model("gemini-4-carbon").unwrap().default_effort,
        "medium"
    );
    for id in ["gemini-4-hydrogen", "gemini-4-neon"] {
        let model = plan_model(id).unwrap();
        assert_eq!(model.efforts, ["low", "medium", "high", "xhigh"]);
        assert_eq!(model.default_effort, "high");
        assert_eq!(model.context_window, 1_048_576);
        assert_eq!(model.max_output_tokens, 65_536);
    }
    assert!(plan_model("gemini-flash-lite-latest").is_none());
}

#[tokio::test]
async fn mixed_history_replays_as_ordered_steps() {
    let fixture = plan(|_, _| Reply::sse(summary_turn("completed"))).await;
    let items = vec![
        user("Look at this"),
        Item::Reasoning {
            text: "Reading the file first.".into(),
            opaque: Some(Opaque::new(
                PLAN_PROVIDER,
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
        Item::ToolResult {
            id: "call_1".into(),
            output: "def f(): ...".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        },
        // A Claude turn: its reasoning degrades to prose, its call gets the skip sentinel.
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
        Item::ToolResult {
            id: "toolu_2".into(),
            output: "binary file".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: true,
            presentation: None,
            synthetic: None,
            images: vec![Image {
                media_type: "image/png".into(),
                data: PNG.into(),
            }],
        },
    ];
    let tools = read_file();
    let (result, _) = run(&fixture, request(HYDROGEN, &items, &tools, Some("xhigh"))).await;
    result.unwrap();

    let requests = fixture.requests.lock().unwrap();
    let sent = &requests[0];
    assert_eq!(sent.path, "/interactions:createPerUserQuota");
    // Bearer by default, as an approved client sends on v1beta.
    assert_eq!(sent.header("authorization"), Some("Bearer ya29.token"));
    assert!(sent.header("dpop").is_none());
    assert!(sent.header("user-agent").unwrap().starts_with("bruh/"));
    let body = sent.json();
    assert_eq!(body["model"], HYDROGEN);
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["system_instruction"],
        "You are a software engineering agent."
    );
    assert_eq!(
        body["generation_config"],
        json!({ "thinking_level": "xhigh", "thinking_summaries": "auto" })
    );
    assert_eq!(
        body["tools"],
        json!([{
            "type": "function",
            "name": "read_file",
            "description": "Reads a workspace file.",
            "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] },
        }])
    );
    let input = body["input"].as_array().unwrap();
    assert_eq!(
        input[0],
        json!({ "type": "user_input", "content": [{ "type": "text", "text": "Look at this" }] })
    );
    assert_eq!(
        input[1],
        json!({ "type": "thought", "signature": SIG_CALL, "summary": [{ "type": "text", "text": "Reading the file first." }] })
    );
    // Signed by the thought ahead of it: no sentinel.
    assert_eq!(
        input[2],
        json!({ "type": "function_call", "id": "call_1", "name": "read_file", "arguments": { "path": "src/auth.py" } })
    );
    assert_eq!(
        input[3],
        json!({ "type": "function_result", "call_id": "call_1", "name": "read_file", "result": "def f(): ...", "is_error": false })
    );
    assert_eq!(
        input[4],
        json!({ "type": "model_output", "content": [{ "type": "text", "text": "Check the screenshot." }] })
    );
    assert_eq!(input[5]["signature"], wire::SKIP_THOUGHT_SIGNATURE);
    assert_eq!(
        input[6]["result"],
        json!([
            { "type": "text", "text": "binary file" },
            { "type": "image", "mime_type": "image/png", "data": PNG },
        ])
    );
    assert_eq!(input[6]["is_error"], true);
    assert_eq!(input.len(), 7);
}

#[tokio::test]
async fn effort_defaults_per_model_and_unknown_levels_fail_before_a_request() {
    let fixture = plan(|_, _| Reply::sse(summary_turn("completed"))).await;
    let items = [user("hi")];
    let tools = read_file();
    let mut req = request("gemini-3.5-flash-lite", &items, &tools, None);
    req.output.tool_choice = ToolChoice::None;
    run(&fixture, req).await.0.unwrap();
    assert_eq!(
        fixture.requests.lock().unwrap()[0].json()["generation_config"],
        json!({ "thinking_level": "low", "thinking_summaries": "auto", "tool_choice": "none" })
    );
    let error = run(
        &fixture,
        request("gemini-3.5-flash-lite", &items, &[], Some("none")),
    )
    .await
    .0
    .err()
    .unwrap();
    assert!(error.to_string().contains("does not take effort"));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    let options = fixture.provider.effort_options("gemini-4-carbon").await;
    assert_eq!(options.levels, ["low", "medium", "high"]);
    assert_eq!(options.default.as_deref(), Some("medium"));
    assert_eq!(
        fixture.provider.context_window("gemini-4-neon").await,
        Some(1_048_576)
    );
    assert_eq!(
        fixture
            .provider
            .model_display_name("gemini-4-neon")
            .await
            .as_deref(),
        Some("Gemini 4 Neon")
    );
    assert_eq!(
        fixture.provider.models().await,
        [
            "gemini-4-neon",
            "gemini-4-hydrogen",
            "gemini-4-carbon",
            "gemini-3.5-flash-lite"
        ]
    );
}

#[tokio::test]
async fn a_signed_thought_and_streamed_call_become_a_replayable_tool_turn() {
    let fixture = plan(|_, _| Reply::sse(tool_call_turn())).await;
    let items = [user("What is in src/auth.py?")];
    let tools = read_file();
    let (result, _) = run(&fixture, request(HYDROGEN, &items, &tools, Some("low"))).await;
    let response = result.unwrap();
    assert_eq!(response.items.len(), 2);
    assert!(matches!(
        &response.items[0],
        Item::Reasoning { text, opaque: Some(opaque) }
            if text.is_empty() && opaque.is_mine(PLAN_PROVIDER, HYDROGEN) && opaque.value["signature"] == SIG_CALL
    ));
    assert!(matches!(
        &response.items[1],
        Item::ToolCall { id, name, args, .. }
            if id == "call_14541487277061560791" && name == "read_file" && args == "{\"path\":\"src/auth.py\"}"
    ));
    assert_eq!(response.usage.input, 110);
    assert_eq!(response.usage.output, 74);
    assert_eq!(response.usage.reasoning, 48);
    assert!(response.ttft.is_some());

    let mut history = items.to_vec();
    history.extend(response.items);
    let steps = wire::input_steps(&history, PLAN_PROVIDER, HYDROGEN);
    assert_eq!(
        steps[1],
        json!({ "type": "thought", "signature": SIG_CALL })
    );
    assert_eq!(
        steps[2],
        json!({ "type": "function_call", "id": "call_14541487277061560791", "name": "read_file", "arguments": { "path": "src/auth.py" } })
    );
    // Another model never receives this model's signature.
    let foreign = wire::input_steps(&history, PLAN_PROVIDER, "gemini-4-neon");
    assert_eq!(foreign.len(), 2);
    assert_eq!(foreign[1]["signature"], wire::SKIP_THOUGHT_SIGNATURE);
}

#[tokio::test]
async fn a_thought_summary_streams_as_reasoning_and_usage_counts_the_cache() {
    let fixture = plan(|_, _| Reply::sse(summary_turn("completed"))).await;
    let items = [user("prime?")];
    let (result, events) = run(&fixture, request(HYDROGEN, &items, &[], Some("high"))).await;
    let response = result.unwrap();
    let reasoning: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ReasoningDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, ["**Listing Prime Numbers**\n\n"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::TextDelta(t) if t == "17"))
    );
    assert!(matches!(&response.items[1], Item::Message { text, .. } if text == "17"));
    assert_eq!(response.usage.input, 50);
    assert_eq!(response.usage.cached_input, 20);
    assert_eq!(response.usage.output, 552);
    assert_eq!(response.usage.reasoning, 546);
}

#[tokio::test(start_paused = true)]
async fn completed_finishes_before_late_events_or_transport_idle() {
    use futures_util::{StreamExt, stream};

    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    let (tx, _rx) = bruh_core::event::channel();
    for (suffix, stall) in [(tool_call_turn(), false), (String::new(), true)] {
        let reply = summary_turn("completed");
        let bytes = bytes::Bytes::from(reply.strip_suffix(DONE).unwrap().to_owned() + &suffix);
        let body = stream::iter([Ok(bytes)]).chain(stream::pending().take(usize::from(stall)));
        let (items, usage, _) = provider
            .interaction(
                &request(HYDROGEN, &[], &[], None),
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

#[tokio::test]
async fn interactions_only_classifies_measured_empty_normal_completion_as_silent() {
    let (tx, _rx) = bruh_core::event::channel();
    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    for (status, usage, expected, silent) in [
        ("completed", Value::Null, None, false),
        ("completed", json!({}), None, false),
        ("completed", json!({"total_input_tokens":0}), Some((0, 0)), true),
        ("completed", json!({"total_thought_tokens":12}), Some((0, 12)), true),
        ("completed", json!({"total_input_tokens":13,"total_output_tokens":5}), Some((13, 0)), true),
        ("requires_action", json!({"total_input_tokens":13,"total_output_tokens":5}), Some((13, 0)), false),
    ] {
        let mut reply = String::new();
        if status == "requires_action" {
            reply += &frame("step.start", json!({"index":0,"step":{"type":"model_output","content":[{"text":"prose is not a call"}]}}));
        }
        reply += &completed(status, usage);
        let body = futures_util::stream::iter([Ok(bytes::Bytes::from(reply))]);
        let error = provider
            .interaction(&request(HYDROGEN, &[], &[], None), std::time::Instant::now(), body, &tx)
            .await.unwrap_err();
        let failure = error.downcast_ref::<ResponseFailure>();
        assert_eq!(failure.is_some_and(ResponseFailure::is_silent), silent, "{status}");
        assert_eq!(failure.map(|f| (f.usage().input, f.usage().reasoning)), expected);
    }
}

#[tokio::test]
async fn malformed_interactions_calls_fail_beside_valid_text() {
    let (tx, _rx) = bruh_core::event::channel();
    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    for (step, delta) in [
        (json!({"type":"function_call","arguments":{}}), None),
        (json!({"type":"function_call","name":42,"arguments":{}}), None),
        (json!({"type":"function_call","name":"read_file","arguments":"bad"}), None),
        (json!({"type":"function_call","name":"read_file","arguments":{}}), Some(json!(5))),
    ] {
        let mut bytes = frame("step.start", json!({"index":0,"step":{"type":"model_output","content":[{"text":"ok"}]}}));
        bytes += &frame("step.start", json!({"index":1,"step":step}));
        if let Some(args) = delta {
            bytes += &frame("step.delta", json!({"index":1,"delta":{"type":"arguments_delta","arguments":args}}));
        }
        bytes += &completed("requires_action", json!({"total_input_tokens":13,"total_output_tokens":5}));
        let body = futures_util::stream::iter([Ok(bytes::Bytes::from(bytes))]);
        let error = provider
            .interaction(&request(HYDROGEN, &[], &[], None), std::time::Instant::now(), body, &tx)
            .await.unwrap_err();
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert_eq!((failure.usage().input, failure.usage().output), (13, 5));
        assert!(format!("{error:#}").contains("malformed function_call"));
        assert!(!is_retryable_interrupted(&error));
    }
}

#[tokio::test]
async fn interactions_arguments_delta_requires_an_open_call() {
    let (tx, _rx) = bruh_core::event::channel();
    let provider = GoogleAi::api_key_for_test("test", "http://unused");
    for (index, reason) in [(0, "non-call step"), (1, "without an open call"), (2, "without an open call")] {
        let bytes = [
            frame("step.start", json!({"index":0,"step":{"type":"model_output","content":[{"text":"ok"}]}})),
            frame("step.start", json!({"index":1,"step":{"type":"function_call","name":"read_file","arguments":{}}})),
            frame("step.stop", json!({"index":1})),
            frame("step.delta", json!({"index":index,"delta":{"type":"arguments_delta","arguments":"{}"}})),
            completed("requires_action", json!({"total_input_tokens":13,"total_output_tokens":5})),
        ].concat();
        let body = futures_util::stream::iter([Ok(bytes::Bytes::from(bytes))]);
        let error = provider
            .interaction(&request(HYDROGEN, &[], &[], None), std::time::Instant::now(), body, &tx)
            .await.unwrap_err();
        assert!(format!("{error:#}").contains(reason));
    }
}

#[tokio::test]
async fn incomplete_failed_truncated_and_error_frame_streams_fail() {
    let items = [user("hi")];
    let incomplete = plan(|_, _| Reply::sse(summary_turn("incomplete"))).await;
    let error = run(&incomplete, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_truncated() && failure.usage().output > 0);
    assert!(error.to_string().contains("output limit"));

    let unmeasured = plan(|_, _| Reply::sse(completed("incomplete", json!({})))).await;
    let error = run(&unmeasured, request(HYDROGEN, &items, &[], None)).await.0.err().unwrap();
    assert!(!error.downcast_ref::<ResponseFailure>().unwrap().is_resample());

    let failed = plan(|_, _| Reply::sse(summary_turn("failed"))).await;
    let error = run(&failed, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(error.to_string().contains("failed"));

    let cut = tool_call_turn();
    let cut = cut[..cut.find("event: interaction.completed").unwrap()].to_string();
    let truncated = plan(move |_, _| Reply::sse(cut.clone())).await;
    let error = run(&truncated, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(is_retryable_interrupted(&error), "{error:#}");

    let frame = frame(
        "error",
        json!({ "error": { "message": "Function call is missing a thought_signature in functionCall parts.", "code": "invalid_request" } }),
    );
    let errored = plan(move |_, _| Reply::sse(frame.clone())).await;
    let error = run(&errored, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("missing a thought_signature"));
    assert!(!is_retryable_interrupted(&error));
}

fn json_error(status: u16, message: &str, code: &str) -> Reply {
    Reply::json(
        status,
        json!({ "error": { "message": message, "code": code } }),
    )
}

#[tokio::test]
async fn a_missing_plan_gets_upgrade_guidance_after_one_request() {
    let fixture = plan(|_, _| {
        json_error(
            403,
            "Using your Google AI plan in third-party apps requires an active Google AI Pro or Google AI Ultra subscription: https://one.google.com/ai.",
            "permission_denied",
        )
    })
    .await;
    let items = [user("hi")];
    let error = run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    let message = error.to_string();
    assert!(
        message.contains("requires an active Google AI Ultra subscription"),
        "{message}"
    );
    assert!(message.contains("https://one.google.com/ai"));
    assert!(!message.contains("https://one.google.com/ai."));
    assert!(!is_retryable_interrupted(&error));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_daily_cap_blocks_only_that_pool_and_shows_in_quota() {
    let fixture = plan(|_, _| {
        json_error(
            429,
            "Rate limit exceeded for model gemini-4-hydrogen (tokens per day). Please retry in 5h18m24s or upgrade your tier at https://ai.dev/rate-limit.",
            "too_many_requests",
        )
        .with_header("retry-after", "19104")
    })
    .await;
    let before = fixture.provider.quota(QuotaRefresh::IfStale).await;
    assert!(matches!(before.status, QuotaStatus::Unavailable(_)));
    assert!(before.validate().is_ok());

    let items = [user("hi")];
    let error = run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    let message = error.to_string();
    assert!(message.contains("resets in 5h18m"), "{message}");
    assert!(!message.contains("ai.dev/rate-limit"));
    assert!(!fixture.provider.is_retryable(&error));
    assert_eq!(fixture.requests.lock().unwrap().len(), 1);

    let report = fixture.provider.quota(QuotaRefresh::Refresh).await;
    assert!(report.validate().is_ok(), "{report:?}");
    let meters = &report.snapshot.as_ref().unwrap().meters;
    assert_eq!(meters.len(), 1);
    assert_eq!(meters[0].id.as_deref(), Some("daily:gemini-4-hydrogen"));
    assert_eq!(meters[0].limit_reached, Some(true));
    assert_eq!(
        meters[0].applicability,
        QuotaApplicability::Models(vec![HYDROGEN.into()])
    );
    assert!(meters[0].resets_at.is_some());
}

#[tokio::test]
async fn a_zero_daily_allowance_reads_as_a_model_refusal() {
    for reply in [
        || {
            json_error(
                429,
                "Rate limit exceeded for model gemini-4-neon (limit: 0 tokens per day). Please upgrade your tier at https://ai.dev/rate-limit.",
                "too_many_requests",
            )
        },
        || {
            Reply::json(
                429,
                json!({ "error": { "code": 429, "message": "Resource has been exhausted.", "status": "RESOURCE_EXHAUSTED",
            "details": [{ "@type": "type.googleapis.com/google.rpc.QuotaFailure", "violations": [{ "quotaId": "GenerateRequestsPerDayPerUser", "quotaValue": "0" }] }] } }),
            )
        },
    ] {
        let fixture = plan(move |_, _| reply()).await;
        let items = [user("hi")];
        let error = run(&fixture, request("gemini-4-neon", &items, &[], None))
            .await
            .0
            .err()
            .unwrap();
        assert!(error.to_string().contains("no daily allowance"), "{error}");
        assert!(!is_retryable_interrupted(&error));
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn a_per_minute_429_is_retryable_with_the_servers_advice() {
    let fixture = plan(|_, _| {
        json_error(
            429,
            "Too many requests, please slow down.",
            "too_many_requests",
        )
        .with_header("retry-after", "3")
    })
    .await;
    let items = [user("hi")];
    let error = run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(fixture.provider.is_retryable(&error));
    assert!(fixture.provider.retry_at(&error).is_some());
}

#[tokio::test]
async fn a_disabled_client_is_reported_without_refresh_or_upgrade_link() {
    for body in [
        json!({ "error": { "code": 403, "message": "Generative Language API has not been used in project 1234 before or it is disabled.", "status": "PERMISSION_DENIED",
            "details": [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED" }] } }),
        json!([{ "error": { "code": 403, "message": "Permission denied.", "details": [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED" }] } }]),
        json!({ "error": { "code": 403, "message": "The OAuth client is not authorized to use this API." } }),
    ] {
        let fixture = plan(move |_, _| Reply::json(403, body.clone())).await;
        let items = [user("hi")];
        let error = run(&fixture, request(HYDROGEN, &items, &[], None))
            .await
            .0
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(
            message.contains("turned off Gemini access for bruh's Google sign-in client"),
            "{message}"
        );
        assert!(message.contains("signing in again will not help"));
        assert!(!message.contains("one.google.com"));
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn missing_scopes_show_the_plan_off_keep_the_sign_in_and_force_consent() {
    let fixture = plan(|_, _| {
        Reply::json(403, json!({ "error": { "code": 403, "message": "Request had insufficient authentication scopes.", "status": "PERMISSION_DENIED",
            "details": [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT", "domain": "googleapis.com" }] } }))
    })
    .await;
    let items = [user("hi")];
    let error = run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    let message = error.to_string();
    assert!(message.contains("plan is off"), "{message}");
    assert!(message.starts_with("google-ai-ultra: "), "{message}");
    assert_eq!(message.matches("google-ai-ultra:").count(), 1, "{message}");
    assert!(message.contains("bruh providers google-ai-ultra/<name> login"));
    assert!(fixture.path.exists());
    // The next sign-in forces consent, without a login hint.
    assert_eq!(oauth::reconsent::read(&fixture.path), Some(None));
}

#[tokio::test]
async fn first_use_permission_propagation_is_waited_out_on_the_same_credential() {
    let fixture = plan(|_, index| {
        if index == 0 {
            json_error(
                403,
                "Caller does not have required permission to use project mimetic-rope-tkpm1. Propagation of the new permission may take a few minutes.",
                "permission_denied",
            )
        } else {
            Reply::sse(summary_turn("completed"))
        }
    })
    .await;
    let items = [user("hi")];
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_refused_token_is_refreshed_once_with_a_dpop_proof() {
    let fixture = plan(|request, index| match (request.path.as_str(), index) {
        ("/interactions:createPerUserQuota", 0) => json_error(
            401,
            "Request had invalid authentication credentials.",
            "UNAUTHENTICATED",
        ),
        ("/token", _) => {
            crate::dpop::verify_proof(request.header("dpop").unwrap()).unwrap();
            Reply::json(
                200,
                json!({ "access_token": "ya29.new", "expires_in": 3599 }),
            )
        }
        _ => Reply::sse(summary_turn("completed")),
    })
    .await;
    let items = [user("hi")];
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .unwrap();
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].path, "/token");
    assert_eq!(requests[2].header("authorization"), Some("Bearer ya29.new"));
}

/// The request carried a valid proof bound to `token` and to the stored key.
fn assert_dpop(request: &crate::test_server::Recorded, token: &str) -> Value {
    let (header, claims) =
        crate::dpop::verify_proof(request.header("dpop").expect("DPoP header")).unwrap();
    assert_eq!(claims["htm"], "POST");
    let htu = claims["htu"].as_str().unwrap();
    assert!(htu.ends_with(&request.path), "{htu} vs {}", request.path);
    assert!(!htu.contains('?'));
    assert_eq!(claims["ath"], crate::dpop::access_token_hash(token));
    assert!(claims["jti"].as_str().is_some_and(|jti| !jti.is_empty()));
    assert!(claims["iat"].is_i64());
    assert!(header["jwk"].is_object());
    claims
}

#[tokio::test]
async fn api_requests_are_dpop_bound_to_the_stored_key() {
    let fixture = plan_with(crate::ApiAuth::Dpop, |_, _| {
        Reply::sse(summary_turn("completed"))
    })
    .await;
    let items = [user("hi")];
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .unwrap();
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests[0].header("authorization"), Some("DPoP ya29.token"));
    assert_dpop(&requests[0], "ya29.token");
    let stored = oauth::load(&fixture.path).unwrap();
    let jwk = crate::dpop::DpopKey::from_pkcs8(&stored.dpop_key)
        .unwrap()
        .public_jwk();
    let (header, claims) = crate::dpop::verify_proof(requests[0].header("dpop").unwrap()).unwrap();
    assert_eq!(header["jwk"], jwk);
    assert!(claims.get("nonce").is_none());
}

#[tokio::test]
async fn an_api_nonce_challenge_is_answered_once_and_the_nonce_reused() {
    let fixture = plan_with(crate::ApiAuth::Dpop, |request, _| {
        let (_, claims) = crate::dpop::verify_proof(request.header("dpop").unwrap()).unwrap();
        if claims["nonce"] == "api-nonce" {
            Reply::sse(summary_turn("completed")).with_header("DPoP-Nonce", "api-nonce")
        } else {
            Reply::json(401, json!({ "error": "use_dpop_nonce" }))
                .with_header("WWW-Authenticate", "DPoP error=\"use_dpop_nonce\"")
                .with_header("DPoP-Nonce", "api-nonce")
        }
    })
    .await;
    let items = [user("hi")];
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
    // The next request starts from the nonce the API issued: no challenge.
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .unwrap();
    let requests = fixture.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        assert_dpop(&requests[2], "ya29.token")["nonce"],
        "api-nonce"
    );
}

#[tokio::test]
async fn a_persistent_nonce_challenge_is_retried_only_once() {
    let fixture = plan_with(crate::ApiAuth::Dpop, |_, index| {
        Reply::json(400, json!({ "error": "use_dpop_nonce" }))
            .with_header("DPoP-Nonce", &format!("n{index}"))
    })
    .await;
    let items = [user("hi")];
    run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert_eq!(fixture.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn an_unapproved_client_gets_one_clear_message_and_stays_signed_in() {
    for reply in [
        || json_error(404, "Method not found.", "NOT_FOUND"),
        || {
            Reply::json(
                403,
                json!({ "error": { "code": 403, "message": "Permission denied on the service.", "status": "PERMISSION_DENIED",
            "details": [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "ACCESS_DENIED", "domain": "googleapis.com" }] } }),
            )
        },
    ] {
        let fixture = plan(move |_, _| reply()).await;
        let items = [user("hi")];
        let error = run(&fixture, request(HYDROGEN, &items, &[], None))
            .await
            .0
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(
            message.contains("has not approved bruh's sign-in client"),
            "{message}"
        );
        assert!(!fixture.provider.is_retryable(&error));
        assert_eq!(fixture.requests.lock().unwrap().len(), 1);
        let stored = oauth::load(&fixture.path).unwrap();
        assert!(stored.ended.is_none());
        assert!(fixture.provider.ready().is_ok());
    }
    // An API key's 404 keeps Google's own text.
    let refusal = wire::classify(
        404,
        "{\"error\":{\"message\":\"Method not found.\"}}",
        None,
        HYDROGEN,
        false,
    );
    assert!(refusal.message.contains("Method not found"));
}

#[tokio::test]
async fn an_unrecognised_auth_scheme_keeps_the_grant_and_names_api_auth() {
    for scheme in [crate::ApiAuth::Bearer, crate::ApiAuth::Dpop] {
        let fixture = plan_with(scheme, |_, _| {
            Reply::json(401, json!({ "error": { "code": 401, "message": "Request is missing required authentication credential. Expected OAuth 2 access token, login cookie or other valid authentication credential.", "status": "UNAUTHENTICATED",
                "details": [{ "@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "CREDENTIALS_MISSING", "domain": "googleapis.com" }] } }))
        })
        .await;
        let items = [user("hi")];
        let error = run(&fixture, request(HYDROGEN, &items, &[], None))
            .await
            .0
            .err()
            .unwrap();
        let message = error.to_string();
        assert!(
            message.contains("did not accept this authentication scheme"),
            "{message}"
        );
        assert!(message.contains("api_auth"));
        assert!(!message.contains("sign in again"), "{message}");
        assert!(!message.contains("credential refused"), "{message}");
        assert!(!fixture.provider.is_retryable(&error));
        // No token refresh was spent on it, and the grant stays.
        let requests = fixture.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests.iter().all(|r| r.path != "/token"));
        assert!(oauth::load(&fixture.path).unwrap().ended.is_none());
        assert!(fixture.provider.ready().is_ok());
    }
}

#[test]
fn api_auth_defaults_to_bearer_and_accepts_dpop() {
    assert_eq!(crate::Settings::default().api_auth, crate::ApiAuth::Bearer);
    let settings: crate::Settings = serde_json::from_value(json!({ "api_auth": "dpop" })).unwrap();
    assert_eq!(settings.api_auth, crate::ApiAuth::Dpop);
    assert!(serde_json::from_value::<crate::Settings>(json!({ "api_auth": "mtls" })).is_err());
}

#[tokio::test]
async fn an_unsupported_region_is_named() {
    let fixture = plan(|_, _| {
        json_error(
            400,
            "User location is not supported for the API use.",
            "FAILED_PRECONDITION",
        )
    })
    .await;
    let items = [user("hi")];
    let error = run(&fixture, request(HYDROGEN, &items, &[], None))
        .await
        .0
        .err()
        .unwrap();
    assert!(error.to_string().contains("not available in your region"));
}

#[tokio::test]
async fn an_api_key_uses_the_standard_method_and_its_own_header() {
    let (origin, requests) = serve(|request, _| {
        if request.path.starts_with("/models") {
            Reply::json(200, json!({ "models": [
                { "name": "models/gemini-3.5-pro", "displayName": "Gemini 3.5 Pro", "inputTokenLimit": 1048576, "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/text-embedding-004", "supportedGenerationMethods": ["embedContent"] },
            ] }))
        } else {
            Reply::sse(summary_turn("completed"))
        }
    })
    .await;
    let provider = GoogleAi::api_key_for_test("AIza-test", &origin);
    assert_eq!(provider.name(), "gemini");
    assert!(provider.ready().is_ok());
    let items = [user("hi")];
    let (tx, _rx) = bruh_core::event::channel();
    provider
        .stream(request("gemini-3.5-pro", &items, &[], None), &tx)
        .await
        .unwrap();
    assert!(
        provider
            .models()
            .await
            .contains(&"gemini-3.5-pro".to_string())
    );
    assert_eq!(
        provider.context_window("gemini-3.5-pro").await,
        Some(1_048_576)
    );
    let requests = requests.lock().unwrap();
    let sent = requests.iter().find(|r| r.path == "/interactions").unwrap();
    assert_eq!(sent.header("x-goog-api-key"), Some("AIza-test"));
    assert!(sent.header("authorization").is_none());
    // A model outside the plan table sends no invented thinking level.
    assert!(
        sent.json()["generation_config"]
            .get("thinking_level")
            .is_none()
    );
}

#[tokio::test]
async fn a_thinking_catalog_model_without_a_level_still_asks_for_summaries() {
    // Summaries are off unless asked for. A model outside the plan table gets
    // no level, and once got no summaries either: no reasoning ever showed.
    let (origin, requests) = serve(|request, _| {
        if request.path.starts_with("/models") {
            Reply::json(200, json!({ "models": [
                { "name": "models/gemini-4-argon", "thinking": true, "supportedGenerationMethods": ["generateContent"] },
                { "name": "models/gemini-2.0-flash", "thinking": false, "supportedGenerationMethods": ["generateContent"] },
            ] }))
        } else {
            Reply::sse(summary_turn("completed"))
        }
    })
    .await;
    let provider = GoogleAi::api_key_for_test("AIza-test", &origin);
    let items = [user("hi")];
    for model in ["gemini-4-argon", "gemini-2.0-flash"] {
        let (tx, _rx) = bruh_core::event::channel();
        provider
            .stream(request(model, &items, &[], None), &tx)
            .await
            .unwrap();
    }
    let requests = requests.lock().unwrap();
    let sent: Vec<Value> = requests
        .iter()
        .filter(|r| r.path == "/interactions")
        .map(|r| r.json())
        .collect();
    assert_eq!(
        sent[0]["generation_config"],
        json!({ "thinking_summaries": "auto" })
    );
    assert!(
        sent[1]["generation_config"]
            .get("thinking_summaries")
            .is_none(),
        "{}",
        sent[1]
    );
}

#[test]
fn settings_validate_locally() {
    assert!(GoogleAi::plan_from_settings(crate::Settings::default()).is_ok());
    assert!(
        GoogleAi::plan_from_settings(crate::Settings {
            auth_path: Some("relative.json".into()),
            ..Default::default()
        })
        .is_err()
    );
    let half = GoogleAi::plan_from_settings(crate::Settings {
        client_id: Some("mine".into()),
        auth_path: Some("/nonexistent/auth.json".into()),
        ..Default::default()
    })
    .unwrap();
    assert!(
        half.ready()
            .unwrap_err()
            .to_string()
            .contains("client_secret")
    );
    let unsigned = GoogleAi::plan_from_settings(crate::Settings {
        auth_path: Some("/nonexistent/auth.json".into()),
        ..Default::default()
    })
    .unwrap();
    assert!(
        unsigned
            .ready()
            .unwrap_err()
            .to_string()
            .contains("not signed in")
    );
    assert!(serde_json::from_value::<crate::Settings>(json!({ "unknown": 1 })).is_err());
}

/// A plan instance carries the user's Google grant, so it only talks to
/// Google's Gemini API origin; other endpoints are for the API-key type.
#[test]
fn plan_requests_only_go_to_googles_gemini_origin() {
    let plan = |base_url: &str| {
        GoogleAi::plan_from_settings(crate::Settings {
            base_url: Some(base_url.into()),
            ..Default::default()
        })
    };
    for allowed in [
        "https://generativelanguage.googleapis.com/v1beta",
        "https://generativelanguage.googleapis.com/v1alpha/",
    ] {
        assert!(plan(allowed).is_ok(), "{allowed}");
    }
    for refused in [
        "http://generativelanguage.googleapis.com/v1beta",
        "https://generativelanguage.googleapis.com:8443/v1beta",
        "https://gateway.example/v1beta",
        "https://generativelanguage.googleapis.com.example/v1beta",
        "https://user@generativelanguage.googleapis.com/v1beta",
        "http://127.0.0.1:9/v1beta",
    ] {
        let error = plan(refused).err().unwrap().to_string();
        assert!(
            error.contains("must be on https://generativelanguage.googleapis.com"),
            "{refused}: {error}"
        );
    }
    assert!(
        GoogleAi::api_key_from_settings(crate::ApiKeySettings {
            api_key: Some("fixture".into()),
            base_url: Some("https://gateway.example/v1beta".into()),
            ..Default::default()
        })
        .is_ok()
    );
}

/// With bruh's built-in client, the picker says plan requests are not yet
/// enabled until Google has answered one.
#[tokio::test]
async fn the_built_in_client_is_unconfirmed_until_a_plan_request_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("google-ai-ultra.json");
    let plan = GoogleAi::plan_from_settings(crate::Settings {
        auth_path: Some(path.clone()),
        ..Default::default()
    })
    .unwrap();
    let model = crate::catalog::DEFAULT_PLAN_MODEL;
    let name = plan.model_display_name(model).await.unwrap();
    assert!(
        name.ends_with("(signed in; plan requests not yet enabled by Google)"),
        "{name}"
    );
    plan.confirm_plan();
    let name = plan.model_display_name(model).await.unwrap();
    assert!(!name.contains("not yet enabled"), "{name}");

    let own = GoogleAi::plan_from_settings(crate::Settings {
        auth_path: Some(dir.path().join("own.json")),
        client_id: Some("own-client".into()),
        client_secret: Some("own-secret".into()),
        ..Default::default()
    })
    .unwrap();
    let name = own.model_display_name(model).await.unwrap();
    assert!(!name.contains("not yet enabled"), "{name}");
}

#[test]
fn tool_schemas_are_projected_onto_what_gemini_takes() {
    let schema = json!({
        "$schema": "x",
        "type": "object",
        "$defs": { "Mode": { "type": "string", "enum": ["a", "b"] } },
        "properties": {
            "mode": { "$ref": "#/$defs/Mode" },
            "limit": { "type": ["integer", "null"] },
            "kind": { "const": "fixed" },
            "options": { "type": "object", "additionalProperties": { "type": "string" } },
            "either": { "oneOf": [{ "type": "string" }, { "type": "number" }] },
        },
    });
    assert_eq!(
        wire::parameters(&schema),
        json!({
            "type": "object",
            "properties": {
                "mode": { "type": "string", "enum": ["a", "b"] },
                "limit": { "type": "integer", "nullable": true },
                "kind": { "type": "string", "enum": ["fixed"] },
                "options": { "type": "object", "properties": {} },
                "either": { "anyOf": [{ "type": "string" }, { "type": "number" }] },
            },
        })
    );
}

#[test]
fn retry_hints_parse_from_googles_text() {
    assert_eq!(
        wire::retry_in("Please retry in 5h18m24s or upgrade")
            .unwrap()
            .as_secs(),
        5 * 3600 + 18 * 60 + 24
    );
    assert_eq!(
        wire::retry_in("retry in 30.5s.").unwrap().as_millis(),
        30_500
    );
    assert_eq!(wire::retry_in("retry in 250ms").unwrap().as_millis(), 250);
    assert!(wire::retry_in("no hint").is_none());
}

/// A refused key reads as a refused key in the catalog error, not as an empty
/// catalog, and a later successful load clears it.
#[tokio::test]
async fn a_refused_api_key_catalog_reports_why_until_a_load_succeeds() {
    let (origin, _requests) = serve(|_, n| {
        if n == 0 {
            Reply::json(
                400,
                serde_json::from_str(include_str!(
                    "../tests/fixtures/catalog_400_api_key_invalid.json"
                ))
                .unwrap(),
            )
        } else {
            Reply::json(200, json!({ "models": [
                { "name": "models/gemini-3.5-pro", "supportedGenerationMethods": ["generateContent"] },
            ] }))
        }
    })
    .await;
    let provider = GoogleAi::api_key_for_test("AIza-revoked", &origin);
    assert_eq!(provider.catalog_error(), None);
    assert!(
        !provider
            .models()
            .await
            .contains(&"gemini-3.5-pro".to_string())
    );
    assert_eq!(
        provider.catalog_error().as_deref(),
        Some(
            "gemini: model catalog returned 400 Bad Request: API key not valid. Please pass a \
             valid API key.; check GEMINI_API_KEY or providers.gemini.<name>.api_key (create \
             one at https://aistudio.google.com/apikey)"
        )
    );
    assert!(
        provider
            .models()
            .await
            .contains(&"gemini-3.5-pro".to_string())
    );
    assert_eq!(provider.catalog_error(), None);
}

#[tokio::test]
async fn interactions_deduplicates_a_replayed_call_after_all_its_argument_deltas() {
    for conflict in [false, true] {
        let start = json!({"index":0,"step":{"type":"function_call","id":"stable","name":"read_file","arguments":{"key":"value"},"signature":"===="}});
        let mut replay = start.clone();
        replay["step"]["arguments"] = json!({});
        replay["step"]["signature"] = json!(SIG_CALL);
        let suffix = if conflict { "different\"}" } else { "value\" }" };
        let reply = [
            frame("step.start", start),
            frame("step.stop", json!({"index":0})),
            frame("step.start", replay),
            frame("step.delta", json!({"index":0,"delta":{"type":"arguments_delta","arguments":"{ \"key\": \""}})),
            frame("step.delta", json!({"index":0,"delta":{"type":"arguments_delta","arguments":suffix}})),
            frame("step.stop", json!({"index":0})),
            completed("requires_action", json!({"total_input_tokens":13,"total_output_tokens":5})),
        ].concat();
        let fixture = plan(move |_, _| Reply::sse(reply.clone())).await;
        let (response, _) = run(&fixture, request(HYDROGEN, &[], &[], None)).await;
        if conflict {
            let error = response.err().expect("conflicting reuse should fail");
            assert!(error.to_string().contains("conflicting"));
            let failure = error.downcast_ref::<ResponseFailure>().unwrap();
            assert_eq!(failure.usage().input, 13);
        } else {
            let items = response.unwrap().items;
            assert!(matches!(&items[..], [Item::ToolCall { id, name, args, .. }]
                if id == "stable" && name == "read_file" && args == r#"{"key":"value"}"#));
            assert_eq!(wire::input_steps(&items, PLAN_PROVIDER, HYDROGEN)[0]["signature"], SIG_CALL);
        }
    }
}

#[test]
fn two_interactions_for_the_same_request_mint_distinct_call_ids() {
    let items = [user("Read it")];
    let tools = read_file();
    let req = request(HYDROGEN, &items, &tools, None);
    let (tx, _rx) = bruh_core::event::channel();
    let mint = || -> String {
        let mut fold = wire::Fold::new(PLAN_PROVIDER, &req, std::time::Instant::now());
        // A call step without an id.
        for event in [
            json!({ "event_type": "step.start", "index": 0, "step": { "type": "function_call", "name": "read_file", "arguments": {} } }),
            json!({ "event_type": "step.stop", "index": 0 }),
        ] {
            fold.event(&event, &tx).unwrap();
        }
        fold.finish()
            .unwrap()
            .into_iter()
            .find_map(|item| match item {
                Item::ToolCall { id, .. } => Some(id),
                _ => None,
            })
            .unwrap()
    };
    assert_ne!(mint(), mint());
}
