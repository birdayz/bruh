use super::*;
use bruh_core::diagnostics::{diagnostic_error, model_error};
use bruh_core::event::{self, Event, EventRx};
use bruh_core::item::{Item, Usage};
use bruh_core::provider::{Provider, ResponseFailure, ToolSpec};
use serde_json::{Value, json};
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const MODEL: &str = "gpt-5.6-sol";
const TEXT: &str = include_str!("../../tests/fixtures/text_reasoning.sse");
const TOOL: &str = include_str!("../../tests/fixtures/tool_call.sse");
const REASONING: &str = include_str!("../../tests/fixtures/reasoning.sse");
// Privacy-scrubbed 2026-10-28 failure: keep event order, empty text, terminal
// status and measured usage; omit request echoes, identities and attribution.
const EMPTY_FOLLOWUP: &str = include_str!("../../tests/fixtures/empty_followup.sse");
const CUTOFF: &str = include_str!("../../tests/fixtures/cutoff_tool.sse");
const WAIT: Duration = Duration::from_secs(2);

struct CapturedRequest {
    headers: String,
    body: Value,
}

struct Fixture {
    endpoint: String,
    requests: mpsc::UnboundedReceiver<CapturedRequest>,
    closed: mpsc::UnboundedReceiver<()>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    /// Only loopback traffic is allowed. Each request consumes one response;
    /// keeping a body open lets cancellation exercise the SDK's parser task.
    async fn new(status: u16, bodies: Vec<String>, hold_open: bool) -> Self {
        Self::with_headers(status, bodies, hold_open, "").await
    }

    async fn with_headers(
        status: u16,
        bodies: Vec<String>,
        hold_open: bool,
        extra_headers: &str,
    ) -> Self {
        Self::fragmented(status, bodies, hold_open, extra_headers, 113).await
    }

    async fn fragmented(
        status: u16,
        bodies: Vec<String>,
        hold_open: bool,
        extra_headers: &str,
        chunk_bytes: usize,
    ) -> Self {
        let extra_headers = extra_headers.to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let (requests_tx, requests) = mpsc::unbounded_channel();
        let (closed_tx, closed) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            for body in bodies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];
                let header_end = loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "request ended before its headers");
                    raw.extend_from_slice(&buffer[..count]);
                    if let Some(end) = raw.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = std::str::from_utf8(&raw[..header_end]).unwrap().to_owned();
                assert!(
                    headers.starts_with("POST /responses HTTP/1.1\r\n"),
                    "{headers}"
                );
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|value| value.trim().parse().unwrap())
                    })
                    .expect("JSON request must have a content length");
                while raw.len() < header_end + length {
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "request ended before its JSON body");
                    raw.extend_from_slice(&buffer[..count]);
                }
                let request = CapturedRequest {
                    headers,
                    body: serde_json::from_slice(&raw[header_end..header_end + length]).unwrap(),
                };
                // Chunked HTTP verifies that diagnostics contain the received,
                // decoded body, not HTTP framing or reconstructed SSE events.
                socket.write_all(format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nX-Request-Id: fixture-request\r\nSet-Cookie: session=response-secret\r\nAuthorization: Bearer response-auth-secret\r\nProxy-Authorization: Basic response-proxy-secret\r\nCookie: session=response-cookie-secret\r\n{extra_headers}\r\n"
                ).as_bytes()).await.unwrap();
                for chunk in body.as_bytes().chunks(chunk_bytes) {
                    socket
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await
                        .unwrap();
                    socket.write_all(chunk).await.unwrap();
                    socket.write_all(b"\r\n").await.unwrap();
                }
                if !hold_open {
                    socket.write_all(b"0\r\n\r\n").await.unwrap();
                }
                socket.flush().await.unwrap();
                requests_tx.send(request).unwrap();
                if hold_open {
                    // Reqwest must close this response when the provider future
                    // is dropped, despite the SDK's detached parser task.
                    loop {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                    let _ = closed_tx.send(());
                }
            }
        });
        Self {
            endpoint,
            requests,
            closed,
            server,
        }
    }

    async fn request(&mut self) -> CapturedRequest {
        tokio::time::timeout(WAIT, self.requests.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

async fn client(
    fixture: &Fixture,
    auth_path: &Path,
    backend: crate::ClientBackend,
) -> crate::Codex {
    // No refresh token: even unexpected authentication failure cannot make a
    // request to the real OAuth server.
    std::fs::write(
        auth_path,
        json!({"tokens": {
            "access_token": "request-secret", "account_id": "fixture-account"
        }})
        .to_string(),
    )
    .unwrap();
    let mut codex = crate::Codex::new()
        .with_client_backend(backend)
        .with_transport(crate::TransportMode::Http)
        .with_auth_path(auth_path)
        .with_endpoint(&fixture.endpoint);
    codex.models_endpoint = "http://127.0.0.1:1/catalog-must-not-be-called".into();
    codex.models.lock().await.replace(crate::CatalogState {
        entries: Vec::new(),
        fetched_at: Instant::now(),
    });
    codex
}

fn request<'a>(items: &'a [Item], tools: &'a [ToolSpec]) -> Request<'a> {
    Request {
        conversation_id: Some("fixture-conversation"),
        output: Default::default(),
        model: MODEL,
        effort: Some("low"),
        system: "offline fixture",
        items,
        tools,
    }
}

async fn send(
    codex: &crate::Codex,
    items: &[Item],
    tools: &[ToolSpec],
    tx: &EventTx,
) -> Result<Response> {
    tokio::time::timeout(WAIT, codex.stream(request(items, tools), tx))
        .await
        .unwrap()
}

#[tokio::test]
async fn both_http_clients_replay_only_in_the_same_turn_and_owner() {
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        use bruh_core::provider::Turn;
        let mut fixture = Fixture::with_headers(
            200,
            vec![TEXT.to_owned(); 8],
            false,
            "x-codex-turn-state: fixture-routing\r\n",
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let codex = client(&fixture, &auth_path, backend).await;
        let (tx, _rx) = event::channel();
        let a = Turn::default();
        let b = Turn::default();
        let first_a = a.scope(send(&codex, &[], &[], &tx));
        let first_b = b.scope(send(&codex, &[], &[], &tx));
        let (ra, rb) = tokio::join!(first_a, first_b);
        ra.unwrap();
        rb.unwrap();
        a.scope(send(&codex, &[], &[], &tx)).await.unwrap();
        b.scope(send(&codex, &[], &[], &tx)).await.unwrap();
        let mut other = request(&[], &[]);
        other.conversation_id = Some("other");
        a.scope(codex.stream(other, &tx)).await.unwrap();
        std::fs::write(
            &auth_path,
            r#"{"tokens":{"access_token":"new-token","account_id":"new-account"}}"#,
        )
        .unwrap();
        b.scope(send(&codex, &[], &[], &tx)).await.unwrap();
        Turn::default()
            .scope(send(&codex, &[], &[], &tx))
            .await
            .unwrap();
        send(&codex, &[], &[], &tx).await.unwrap();
        for expected in [false, false, true, true, false, false, false, false] {
            let headers = fixture.request().await.headers;
            assert_eq!(
                headers
                    .lines()
                    .any(|line| line.starts_with("x-codex-turn-state: fixture-routing")),
                expected
            );
        }
    }
}

fn deltas(rx: &mut EventRx) -> (String, String) {
    let mut text = String::new();
    let mut reasoning = String::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::TextDelta(delta) => text.push_str(&delta),
            Event::ReasoningDelta(delta) => reasoning.push_str(&delta),
            _ => {}
        }
    }
    (text, reasoning)
}

fn events(source: &str) -> Vec<Value> {
    source
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|payload| serde_json::from_str(payload).unwrap())
        .collect()
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn usage() -> Value {
    json!({"input_tokens": 100, "input_tokens_details": {"cached_tokens": 60, "cache_write_tokens": 10},
        "output_tokens": 20, "output_tokens_details": {"reasoning_tokens": 7}, "total_tokens": 120})
}

fn completed(usage: Value) -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_fixture", "status": "completed", "usage": usage}})
}

fn message() -> Value {
    json!({"type": "response.output_item.done", "item": {"type": "message", "id": "msg_fixture",
        "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": "hello"}]}})
}

fn tool(id: &str, arguments: &str) -> Value {
    json!({"type": "response.output_item.done", "item": {"type": "function_call", "id": id,
        "call_id": "call_fixture", "status": "completed", "name": "ping", "arguments": arguments}})
}

fn retry_policy(max_retries: u32) -> bruh_core::retry::RetryPolicy {
    bruh_core::retry::RetryPolicy {
        max_retries,
        initial_backoff_ms: 1,
        max_backoff_ms: 2,
    }
}

fn interrupted_http(text: bool) -> String {
    let mut frames = vec![json!({"type":"response.created","response":{"id":"resp_interrupted"}})];
    if text {
        frames.push(json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"partial answer"}));
    } else {
        frames.push(json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"failed planning"}));
        frames.push(json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs_interrupted",
            "summary":[{"type":"summary_text","text":"failed planning"}],"encrypted_content":"failed encrypted reasoning"}}));
    }
    sse(&frames)
}

#[tokio::test]
async fn core_recovers_partial_http_reasoning_and_text_with_an_explicit_retry_boundary() {
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        for text in [false, true] {
            let mut fixture =
                Fixture::new(200, vec![interrupted_http(text), TEXT.into()], false).await;
            let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
            let (tx, mut rx) = event::channel();
            let response = tokio::time::timeout(
                WAIT,
                retry_policy(3).stream(&codex, request(&[], &[]), &tx, &tx),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"),
                "only the successful attempt contributes authoritative items"
            );
            let first = fixture.request().await;
            assert_eq!(
                fixture.request().await.body,
                first.body,
                "recovery resends the complete request snapshot"
            );
            let mut emitted = Vec::new();
            while let Ok(event) = rx.try_recv() {
                emitted.push(event);
            }
            let retries: Vec<_> = emitted
                .iter()
                .enumerate()
                .filter(|(_, event)| matches!(event, Event::Retry { .. }))
                .collect();
            assert_eq!(retries.len(), 1);
            assert!(matches!(
                retries[0].1,
                Event::Retry {
                    attempt: 1,
                    max_retries: 3,
                    ..
                }
            ));
            let boundary = retries[0].0;
            assert!(emitted[..boundary].iter().any(|event| if text {
                matches!(event, Event::TextDelta(delta) if delta == "partial answer")
            } else {
                matches!(event, Event::ReasoningDelta(delta) if delta == "failed planning")
            }));
            let successful_text: String = emitted[boundary + 1..]
                .iter()
                .filter_map(|event| match event {
                    Event::TextDelta(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(successful_text, "seventeen");
            assert!(
                !emitted
                    .iter()
                    .any(|event| matches!(event, Event::ToolStart { .. } | Event::ToolEnd { .. }))
            );
        }
    }
}

#[tokio::test]
async fn core_http_recovery_respects_disabled_retries_and_exhaustion_after_partial_reasoning() {
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        for max_retries in [0, 2] {
            let mut fixture = Fixture::new(
                200,
                vec![interrupted_http(false); max_retries as usize + 1],
                false,
            )
            .await;
            let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
            let (tx, mut rx) = event::channel();
            let error = tokio::time::timeout(
                WAIT,
                retry_policy(max_retries).stream(&codex, request(&[], &[]), &tx, &tx),
            )
            .await
            .unwrap()
            .err()
            .expect("every fixture attempt is interrupted");
            assert!(
                codex.is_retryable(&error),
                "classification is independent of delivered reasoning"
            );
            assert!(error.downcast_ref::<ResponseFailure>().is_none());
            for _ in 0..=max_retries {
                fixture.request().await;
            }
            assert!(fixture.requests.try_recv().is_err());
            let mut retries = 0;
            let mut reasoning = 0;
            while let Ok(event) = rx.try_recv() {
                match event {
                    Event::Retry { .. } => retries += 1,
                    Event::ReasoningDelta(text) if text == "failed planning" => reasoning += 1,
                    _ => {}
                }
            }
            assert_eq!(retries, max_retries);
            assert_eq!(reasoning, max_retries + 1);
        }
    }
}

#[tokio::test]
async fn core_does_not_retry_a_measured_official_terminal_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut terminal = completed(usage());
    terminal["response"]["id"] = json!(9);
    let source = sse(&[terminal]);
    let mut fixture = Fixture::new(200, vec![source; 4], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, mut rx) = event::channel();
    let error = tokio::time::timeout(
        WAIT,
        retry_policy(3).stream(&codex, request(&[], &[]), &tx, &tx),
    )
    .await
    .unwrap()
    .err()
    .expect("measured terminal failure must stay a failure");
    assert_eq!(
        error
            .downcast_ref::<ResponseFailure>()
            .unwrap()
            .usage()
            .input,
        100
    );
    fixture.request().await;
    assert!(
        fixture.requests.try_recv().is_err(),
        "measured failures are not replayed even if their SDK stream error is transient"
    );
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::Retry { .. }));
    }
}

#[test]
fn native_is_the_default_and_upstream_is_an_explicit_startup_selection() {
    assert_eq!(
        crate::Settings::default().client,
        crate::ClientBackend::Native
    );
    assert_eq!(
        crate::Codex::new().client_backend(),
        crate::ClientBackend::Native
    );
    assert_eq!(
        serde_json::from_str::<crate::Settings>("{}")
            .unwrap()
            .client,
        crate::ClientBackend::Native
    );
    assert_eq!(
        serde_json::from_str::<crate::Settings>(r#"{"client":"upstream"}"#)
            .unwrap()
            .client,
        crate::ClientBackend::Upstream
    );
    assert_eq!(
        crate::Codex::new()
            .with_client_backend(crate::ClientBackend::Upstream)
            .client_backend(),
        crate::ClientBackend::Upstream
    );
}

/// Synthetic protocol fixture: the same sentence is returned as a send-tool
/// message and assistant reply, with spaces and JSON escapes at delta boundaries.
/// The HTTP and WS tests additionally split raw transport inside UTF-8 bytes.
pub(super) fn whitespace_note_and_reply() -> (String, String, Vec<Value>) {
    let text = "  Check timer reuse after `poll_ready` **without** merging words.\n\nKeep  two spaces,\ttabs, café, cafe\u{301}, and αβ. **bold**`code` stays adjacent.  ";
    let args = format!(
        "{}\n",
        serde_json::to_string_pretty(&json!({
            "action": "send", "to": "receiver", "message": text,
        }))
        .unwrap()
    );
    let mut source = vec![json!({"type":"response.created","response":{"id":"resp_spacing"}})];
    for character in args.chars() {
        source.push(json!({"type":"response.function_call_arguments.delta",
            "item_id":"fc_spacing","output_index":0,"delta":character.to_string()}));
    }
    source.push(json!({"type":"response.function_call_arguments.done",
        "item_id":"fc_spacing","output_index":0,"arguments":args}));
    source.push(json!({"type":"response.output_item.done","output_index":0,
        "item":{"type":"function_call","id":"fc_spacing","call_id":"call_spacing",
            "status":"completed","name":"agents","arguments":args}}));
    for character in text.chars() {
        source.push(
            json!({"type":"response.output_text.delta","item_id":"msg_spacing",
            "output_index":1,"content_index":0,"delta":character.to_string()}),
        );
    }
    source.push(json!({"type":"response.output_item.done","output_index":1,
        "item":{"type":"message","id":"msg_spacing","role":"assistant","status":"completed",
            "phase":"final_answer","content":[{"type":"output_text","text":text}]}}));
    source.push(json!({"type":"response.completed","response":{
        "id":"resp_spacing","status":"completed","usage":usage()}}));
    (text.into(), args, source)
}

#[tokio::test]
async fn whitespace_heavy_send_arguments_and_reply_survive_native_and_sdk_http() {
    let dir = tempfile::TempDir::new().unwrap();
    let (text, args, source) = whitespace_note_and_reply();
    let received_done = source
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "function_call"
        })
        .unwrap()["item"]["arguments"]
        .as_str()
        .unwrap();
    let argument_deltas = source
        .iter()
        .filter(|event| event["type"] == "response.function_call_arguments.delta")
        .map(|event| event["delta"].as_str().unwrap())
        .collect::<String>();
    assert_eq!(argument_deltas, received_done);
    let wire = sse(&source);
    let chunk_bytes = 7;
    assert!(
        wire.as_bytes()
            .chunks(chunk_bytes)
            .any(|chunk| std::str::from_utf8(chunk).is_err()),
        "fixture must split inside multibyte UTF-8"
    );
    assert!(
        (chunk_bytes..wire.len())
            .step_by(chunk_bytes)
            .any(|at| wire.as_bytes()[at - 1] == b' ' && wire.as_bytes()[at] == b' '),
        "fixture must split between meaningful adjacent spaces"
    );
    let tools = [ToolSpec {
        name: "agents".into(),
        description: "Send a note".into(),
        parameters: json!({"type":"object","properties":{"action":{"type":"string"},
            "to":{"type":"string"},"message":{"type":"string"}},"required":["action","to","message"]}),
    }];
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let mut fixture =
            Fixture::fragmented(200, vec![wire.clone()], false, "", chunk_bytes).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, mut rx) = event::channel();
        let response = send(&codex, &[], &tools, &tx).await.unwrap();
        let Item::ToolCall {
            args: actual,
            opaque,
            ..
        } = &response.items[0]
        else {
            panic!("missing send call");
        };
        assert_eq!(
            actual.as_bytes(),
            received_done.as_bytes(),
            "{backend:?} changed the received arguments"
        );
        assert_eq!(actual, &args);
        assert_eq!(
            opaque.as_ref().unwrap().value["arguments"]
                .as_str()
                .unwrap(),
            received_done
        );
        let decoded: Value = serde_json::from_str(actual).unwrap();
        assert_eq!(
            decoded["message"].as_str().unwrap().as_bytes(),
            text.as_bytes()
        );
        assert!(
            matches!(&response.items[1], Item::Message { text: actual, .. } if actual == &text)
        );
        assert_eq!(deltas(&mut rx).0, text);
        let captured = fixture.request().await;
        assert_eq!(captured.body["model"], MODEL);
        assert_eq!(captured.body["instructions"], "offline fixture");
        assert_eq!(captured.body["tools"][0]["name"], "agents");
        assert!(
            captured.body.get("text").is_none(),
            "ordinary tool/reply output has no separate text shaping"
        );
        let replay = wire::request_body(&request(&response.items, &tools), "low");
        assert_eq!(
            replay["input"][0]["arguments"].as_str().unwrap(),
            received_done
        );
        assert_eq!(replay["input"][1]["content"][0]["text"], text);
    }
}

#[tokio::test]
async fn recorded_text_tool_and_reasoning_use_the_public_upstream_provider() {
    let dir = tempfile::TempDir::new().unwrap();
    for (source, expected_usage) in [
        (TEXT, (31, 6, 0)),
        (TOOL, (143, 18, 0)),
        (REASONING, (60, 112, 65)),
    ] {
        let mut fixture = Fixture::new(200, vec![source.into()], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        let displayed = deltas(&mut rx);
        let (native_tx, mut native_rx) = event::channel();
        let native = crate::read_stream(
            wire::Accumulator::new(MODEL),
            futures_util::stream::iter([Ok(bytes::Bytes::copy_from_slice(source.as_bytes()))]),
            &native_tx,
        )
        .await
        .unwrap();
        assert_eq!(response.items, native.items);
        assert_eq!(response.usage, native.usage);
        assert_eq!(
            (
                response.usage.input,
                response.usage.output,
                response.usage.reasoning
            ),
            expected_usage
        );
        assert_eq!(
            displayed,
            deltas(&mut native_rx),
            "typed deltas must appear exactly once"
        );
        // The SDK drops function argument deltas; the raw frames still count.
        assert!(response.ttft.is_some());
        assert_eq!(fixture.request().await.body["model"], MODEL);
    }
}

#[tokio::test]
async fn empty_stream_deltas_do_not_fabricate_ttft_for_snapshot_only_output() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut modified = events(TEXT);
    for event in &mut modified {
        if event["type"] == "response.output_text.delta" {
            event["delta"] = json!("");
        }
    }
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let fixture = Fixture::new(200, vec![sse(&modified)], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        assert_eq!(response.ttft, None, "empty deltas are not a first token");
        assert_eq!(response.usage.output, 6);
        assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"));
    }
}

#[tokio::test]
async fn native_tool_names_and_unknown_opaque_fields_round_trip_unchanged() {
    let dir = tempfile::TempDir::new().unwrap();
    let tools = [ToolSpec {
        name: "demo.echo".into(),
        description: "echo".into(),
        parameters: json!({"type":"object"}),
    }];
    let wire_name = wire::wire_tool_name(&tools[0].name);
    let mut modified = events(
        TOOL.replace("\"ping\"", &serde_json::to_string(&wire_name).unwrap())
            .as_str(),
    );
    let native = modified
        .iter_mut()
        .find(|event| event["type"] == "response.output_item.done")
        .unwrap();
    native["item"]["future_native_field"] = json!({"nested": [1, "retain me"]});
    let expected_native = native["item"].clone();
    let mut fixture = Fixture::new(200, vec![sse(&modified), TEXT.into()], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    let response = send(&codex, &[], &tools, &tx).await.unwrap();
    assert!(
        matches!(&response.items[..], [Item::ToolCall { name, args, .. }] if name == "demo.echo" && args == "{\"value\":7}")
    );
    let opaque = response.items[0].opaque().unwrap();
    assert_eq!(opaque.provider, wire::PROVIDER);
    assert_eq!(opaque.model, MODEL);
    assert_eq!(opaque.value, expected_native);
    let first = fixture.request().await;
    assert_eq!(first.body["tools"][0]["name"], wire_name);
    send(&codex, &response.items, &tools, &tx).await.unwrap();
    assert_eq!(fixture.request().await.body["input"][0], expected_native);
}

#[tokio::test]
async fn message_and_encrypted_reasoning_opaque_keep_unknown_fields() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut modified = events(REASONING);
    let mut expected = Vec::new();
    for event in &mut modified {
        if event["type"] == "response.output_item.done" {
            event["item"]["future_native_field"] = json!({"keep": true});
            if event["item"]["type"] == "message" {
                event["item"]["content"][0]["future_part_field"] = json!(["unaltered"]);
            }
            expected.push(event["item"].clone());
        }
    }
    let fixture = Fixture::new(200, vec![sse(&modified)], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    let response = send(&codex, &[], &[], &tx).await.unwrap();
    assert_eq!(response.items.len(), expected.len());
    for (item, native) in response.items.iter().zip(&expected) {
        assert_eq!(&item.opaque().unwrap().value, native);
    }
    assert_eq!(
        wire::request_body(&request(&response.items, &[]), "low")["input"],
        json!(expected)
    );
}

/// The recorded reasoning stream with a second summary part added to its
/// reasoning item, as the API sends for multi-section summaries.
fn two_summary_parts() -> Vec<Value> {
    let mut modified = Vec::new();
    for mut event in events(REASONING) {
        let kind = event["type"].as_str().unwrap().to_owned();
        if kind == "response.output_item.done" && event["item"]["type"] == "reasoning" {
            event["item"]["summary"]
                .as_array_mut()
                .unwrap()
                .push(json!({"type": "summary_text", "text": "**Next**"}));
        }
        let second = (kind == "response.reasoning_summary_part.done").then(|| {
            let mut part = event.clone();
            part["summary_index"] = json!(1);
            part["part"]["text"] = json!("");
            part["type"] = json!("response.reasoning_summary_part.added");
            let mut delta = part.clone();
            delta["type"] = json!("response.reasoning_summary_text.delta");
            delta["delta"] = json!("**Next**");
            delta.as_object_mut().unwrap().remove("part");
            let mut done = part.clone();
            done["type"] = json!("response.reasoning_summary_part.done");
            done["part"]["text"] = json!("**Next**");
            [part, delta, done]
        });
        modified.push(event);
        modified.extend(second.into_iter().flatten());
    }
    modified
}

#[tokio::test]
async fn summary_parts_are_separated_alike_in_deltas_and_the_item() {
    let dir = tempfile::TempDir::new().unwrap();
    let modified = two_summary_parts();
    let raw = modified
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "reasoning"
        })
        .unwrap()["item"]
        .clone();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let fixture = Fixture::new(200, vec![sse(&modified)], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, mut rx) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        let Some(Item::Reasoning { text, opaque }) = response.items.first() else {
            panic!("{backend:?}: expected reasoning, got {:?}", response.items);
        };
        assert_eq!(
            text, "**Planning line edits and insertion**\n\n**Next**",
            "{backend:?}"
        );
        assert_eq!(
            &deltas(&mut rx).1,
            text,
            "{backend:?}: live and saved differ"
        );
        assert_eq!(opaque.as_ref().unwrap().value, raw, "{backend:?}");
    }
}

#[tokio::test]
async fn identical_native_and_call_id_snapshots_do_not_duplicate_tools() {
    let dir = tempfile::TempDir::new().unwrap();
    let first = tool("fc_one", "{\"value\":7}");
    let alias = tool("fc_alias", "{\"value\":7}");
    let source = sse(&[first.clone(), first, alias, completed(usage())]);
    let fixture = Fixture::new(200, vec![source], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    let response = send(&codex, &[], &[], &tx).await.unwrap();
    assert!(
        matches!(&response.items[..], [Item::ToolCall { id, name, args, .. }]
        if id == "call_fixture" && name == "ping" && args == "{\"value\":7}")
    );
}

#[tokio::test]
async fn identical_text_is_preserved_without_a_shared_native_identity() {
    let dir = tempfile::TempDir::new().unwrap();
    for has_ids in [true, false] {
        let mut first = message();
        let mut second = message();
        if has_ids {
            first["item"]["id"] = json!("msg_one");
            second["item"]["id"] = json!("msg_two");
        } else {
            first["item"].as_object_mut().unwrap().remove("id");
            second["item"].as_object_mut().unwrap().remove("id");
        }
        let fixture =
            Fixture::new(200, vec![sse(&[first, second, completed(usage())])], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        assert!(
            matches!(&response.items[..], [Item::Message { text: first, .. }, Item::Message { text: second, .. }]
            if first == "hello" && second == "hello"),
            "equal text without a shared native identity must not be deduplicated (has_ids={has_ids})"
        );
    }
}

#[tokio::test]
async fn conflicting_call_id_snapshots_fail_with_terminal_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let source = sse(&[
        tool("fc_one", "{\"value\":7}"),
        tool("fc_two", "{\"value\":8}"),
        completed(usage()),
    ]);
    let fixture = Fixture::new(200, vec![source], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    let error = send(&codex, &[], &[], &tx)
        .await
        .err()
        .expect("conflicting tools must not be executable");
    assert!(format!("{error:#}").contains("conflict"), "{error:#}");
    let failure = error
        .downcast_ref::<ResponseFailure>()
        .expect("terminal usage must survive mapping failure");
    assert_eq!(
        failure.usage(),
        Usage {
            input: 100,
            cached_input: 60,
            cache_write: 10,
            output: 20,
            reasoning: 7
        }
    );
    assert!(!codex.is_retryable(&error));
}

#[tokio::test]
async fn typed_usage_is_checked_and_absent_usage_is_not_invented() {
    let dir = tempfile::TempDir::new().unwrap();
    for reported in [usage(), Value::Null] {
        let fixture = Fixture::new(
            200,
            vec![sse(&[message(), completed(reported.clone())])],
            false,
        )
        .await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        let expected = if reported.is_null() {
            Usage::default()
        } else {
            Usage {
                input: 100,
                cached_input: 60,
                cache_write: 10,
                output: 20,
                reasoning: 7,
            }
        };
        assert_eq!(response.usage, expected);
    }
    let mut absent = completed(Value::Null);
    absent["response"].as_object_mut().unwrap().remove("usage");
    let fixture = Fixture::new(200, vec![sse(&[message(), absent])], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    assert_eq!(
        send(&codex, &[], &[], &tx).await.unwrap().usage,
        Usage::default()
    );

    for (pointer, invalid) in [
        ("/input_tokens", json!(-1)),
        ("/output_tokens", json!(-1)),
        ("/input_tokens_details/cached_tokens", json!(-1)),
        ("/input_tokens_details/cache_write_tokens", json!(-1)),
        ("/output_tokens_details/reasoning_tokens", json!(-1)),
        ("/input_tokens_details/cached_tokens", json!(95)),
        ("/output_tokens_details/reasoning_tokens", json!(21)),
        ("/input_tokens", json!(1.5)),
        ("/input_tokens", json!(u64::MAX)),
        ("/total_tokens", json!(-1)),
    ] {
        let mut reported = usage();
        *reported.pointer_mut(pointer).unwrap() = invalid;
        let fixture = Fixture::new(200, vec![sse(&[message(), completed(reported)])], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        assert!(
            send(&codex, &[], &[], &tx).await.is_err(),
            "invalid typed counter {pointer} was accepted"
        );
    }
}

#[tokio::test]
async fn unusable_terminal_output_distinguishes_measured_from_absent_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    for reported in [usage(), Value::Null] {
        let fixture = Fixture::new(200, vec![sse(&[completed(reported.clone())])], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("empty terminal response must fail");
        if reported.is_null() {
            assert!(
                error.downcast_ref::<ResponseFailure>().is_none(),
                "absent usage must not become a measured failure"
            );
        } else {
            let failure = error.downcast_ref::<ResponseFailure>().unwrap();
            assert_eq!(failure.usage().input, 100);
            assert_eq!(failure.usage().output, 20);
        }
        assert!(!codex.is_retryable(&error));
    }
}

#[tokio::test]
async fn http_status_classification_and_received_body_diagnostics_survive_sdk_errors() {
    let dir = tempfile::TempDir::new().unwrap();
    for status in [401, 408, 429, 507] {
        let body = format!(
            "error-start\n{}\nerror-end",
            "decoded diagnostic detail ".repeat(100)
        );
        let mut fixture = Fixture::new(status, vec![body.clone()], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("HTTP error must fail");
        let diagnostic = diagnostic_error(&error);
        assert_eq!(codex.is_retryable(&error), status == 507, "{diagnostic}");
        assert!(diagnostic.contains(&status.to_string()), "{diagnostic}");
        assert!(
            diagnostic.contains("x-request-id: fixture-request"),
            "{diagnostic}"
        );
        for name in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "set-cookie",
        ] {
            assert!(
                diagnostic.contains(&format!("{name}: <redacted>")),
                "{diagnostic}"
            );
        }
        assert!(!diagnostic.contains("response-secret"), "{diagnostic}");
        assert!(!diagnostic.contains("response-auth-secret"), "{diagnostic}");
        assert!(
            !diagnostic.contains("response-proxy-secret"),
            "{diagnostic}"
        );
        assert!(
            !diagnostic.contains("response-cookie-secret"),
            "{diagnostic}"
        );
        assert!(!diagnostic.contains("request-secret"), "{diagnostic}");
        assert_eq!(
            diagnostic.matches(&body).count(),
            1,
            "decoded HTTP body must be complete and appear once"
        );
        fixture.request().await;
        if status == 401 {
            assert!(error.downcast_ref::<crate::auth::Refused>().is_some());
            assert!(
                codex.ready().is_err(),
                "a refused saved login must become unready"
            );
        } else {
            codex.ready().unwrap();
        }
        // The fixture accepts exactly one request; SDK transport retrying it
        // would lose the original HTTP error and make these assertions fail.
        (&mut fixture.server).await.unwrap();
    }
}

#[tokio::test]
async fn native_and_sdk_http_response_bodies_are_human_diagnostics_not_model_errors() {
    const SENTINEL: &str = "HTTP_RESPONSE_BODY_SENTINEL";
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let body = format!("untrusted response start\n{SENTINEL}\nuntrusted response end");
        let fixture = Fixture::new(507, vec![body.clone()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("non-success response must fail");
        let model = model_error(&error);
        assert!(
            model.contains("507"),
            "the model still needs the status: {model}"
        );
        assert!(
            !model.contains(SENTINEL),
            "the response body must not enter model error context"
        );
        for ordinary in [
            error.to_string(),
            format!("{error:#}"),
            format!("{error:?}"),
        ] {
            assert!(
                !ordinary.contains(SENTINEL),
                "ordinary error formatting must not reflect response data"
            );
            assert!(!ordinary.contains("x-request-id"));
            assert!(!ordinary.contains("response-secret"));
        }
        assert!(!model.contains("x-request-id"));
        assert!(!model.contains("set-cookie"));
        assert!(!format!("{error:#}").contains("HTTP response dump"));
        assert!(!format!("{error:?}").contains("HTTP response dump"));
        let human = diagnostic_error(&error);
        assert_eq!(
            human.matches(&body).count(),
            1,
            "human diagnostics retain the full received body exactly once"
        );
        assert!(human.contains("x-request-id: fixture-request"));
        for header in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "set-cookie",
        ] {
            assert!(human.contains(&format!("{header}: <redacted>")));
        }
        for secret in [
            "response-secret",
            "response-auth-secret",
            "response-proxy-secret",
            "response-cookie-secret",
            "request-secret",
        ] {
            assert!(!human.contains(secret));
            assert!(!model.contains(secret));
        }
        assert!(codex.is_retryable(&error));
        assert!(
            error.downcast_ref::<crate::Interrupted>().is_some(),
            "diagnostic attachment preserves classification types"
        );
        if backend == crate::ClientBackend::Upstream {
            let api = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<codex_api::ApiError>())
                .expect("SDK error type must survive diagnostics");
            assert!(
                matches!(api, codex_api::ApiError::Transport(codex_client::TransportError::Http { status, body: None, headers: None, url: None, .. })
                if *status == reqwest::StatusCode::INSUFFICIENT_STORAGE)
            );
        }
    }
}

#[tokio::test]
async fn retry_notices_keep_redacted_human_reports_while_final_model_errors_stay_safe() {
    const SENTINEL: &str = "HTTP_RETRY_REPORT_SENTINEL";
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let mut fixture =
            Fixture::new(507, vec![format!("private error\n{SENTINEL}"); 2], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, mut rx) = event::channel();
        let error = tokio::time::timeout(
            WAIT,
            retry_policy(1).stream(&codex, request(&[], &[]), &tx, &tx),
        )
        .await
        .unwrap()
        .err()
        .expect("both retryable requests fail");
        let model = model_error(&error);
        assert!(model.contains("507"));
        assert!(!model.contains(SENTINEL));
        assert!(!model.contains("x-request-id"));
        let mut reports = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let Event::Retry { error, .. } = event {
                reports.push(error);
            }
        }
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0].contains(SENTINEL),
            "human retry notices retain the received response report"
        );
        assert!(reports[0].contains("x-request-id: fixture-request"));
        for header in [
            "authorization",
            "proxy-authorization",
            "cookie",
            "set-cookie",
        ] {
            assert!(reports[0].contains(&format!("{header}: <redacted>")));
        }
        assert!(!reports[0].contains("response-secret"));
        assert!(!reports[0].contains("response-auth-secret"));
        assert!(!reports[0].contains("response-proxy-secret"));
        assert!(!reports[0].contains("response-cookie-secret"));
        assert!(!reports[0].contains("request-secret"));
        fixture.request().await;
        fixture.request().await;
        assert!(codex.is_retryable(&error));
    }
}

#[tokio::test]
async fn native_and_sdk_http_retry_advice_uses_deadlines_without_replaying_nontransient_statuses() {
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        for status in [408, 429, 507] {
            let mut fixture = Fixture::with_headers(
                status,
                vec!["fixture rejection".into()],
                false,
                "Retry-After: 7\r\n",
            )
            .await;
            let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
            let (tx, mut rx) = event::channel();
            let started = tokio::time::Instant::now();
            let error = if status == 507 {
                send(&codex, &[], &[], &tx).await.err().unwrap()
            } else {
                tokio::time::timeout(
                    WAIT,
                    retry_policy(2).stream(&codex, request(&[], &[]), &tx, &tx),
                )
                .await
                .expect("nontransient HTTP errors must not wait for Retry-After")
                .err()
                .unwrap()
            };
            let finished = tokio::time::Instant::now();
            assert_eq!(codex.is_retryable(&error), status == 507);
            if status == 507 {
                let deadline = codex
                    .retry_at(&error)
                    .expect("retryable HTTP status must retain Retry-After metadata");
                assert!(deadline >= started + Duration::from_secs(6));
                assert!(deadline <= finished + Duration::from_secs(7));
            } else if backend == crate::ClientBackend::Native {
                assert!(codex.retry_at(&error).is_none());
            }
            fixture.request().await;
            while let Ok(event) = rx.try_recv() {
                assert!(!matches!(event, Event::Retry { .. }));
            }
        }
    }
}

#[test]
fn sdk_retry_advice_and_transience_are_independent_of_http_status_or_delivery() {
    use codex_api::ApiError;
    use codex_client::{RetryAfter, TransportError};
    let codex = crate::Codex::new().with_client_backend(crate::ClientBackend::Upstream);
    let advice = RetryAfter::from_delay(Duration::from_secs(10)).unwrap();
    let deadline = advice.deadline();
    for (failure, retryable, advised) in [
        (
            ApiError::RateLimitExceeded {
                message: "sampling rate limit".into(),
                retry_after: Some(advice),
            },
            true,
            true,
        ),
        (
            ApiError::Retryable {
                message: "try again".into(),
                retry_after: Some(advice),
            },
            true,
            true,
        ),
        (
            ApiError::ServerOverloaded {
                retry_after: Some(advice),
            },
            true,
            true,
        ),
        (
            ApiError::Transport(TransportError::Http {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                url: None,
                headers: None,
                body: None,
                retry_after: Some(advice),
            }),
            false,
            true,
        ),
        (
            ApiError::Transport(TransportError::Http {
                status: reqwest::StatusCode::REQUEST_TIMEOUT,
                url: None,
                headers: None,
                body: None,
                retry_after: Some(advice),
            }),
            false,
            true,
        ),
        (ApiError::QuotaExceeded, false, false),
    ] {
        let error = super::classify(failure);
        assert_eq!(codex.is_retryable(&error), retryable, "{error:#}");
        assert_eq!(
            codex.retry_at(&error),
            advised.then_some(deadline),
            "{error:#}"
        );
    }
}

#[tokio::test]
async fn both_backends_send_the_shared_request_body_and_headers() {
    let dir = tempfile::TempDir::new().unwrap();
    let tools = [ToolSpec {
        name: "demo.echo".into(),
        description: "echo".into(),
        parameters: json!({"type":"object"}),
    }];
    let mut captured = Vec::new();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let mut fixture = Fixture::new(200, vec![TEXT.into()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _) = event::channel();
        send(&codex, &[], &tools, &tx).await.unwrap();
        let request = fixture.request().await;
        let headers = request.headers.to_ascii_lowercase();
        for expected in [
            "authorization: bearer request-secret",
            "chatgpt-account-id: fixture-account",
            "originator: codex_cli_rs",
            "session-id: fixture-conversation",
            "accept: text/event-stream",
        ] {
            assert!(headers.contains(expected), "{headers}");
        }
        assert_eq!(
            request.body,
            wire::request_body(&self::request(&[], &tools), "low")
        );
        captured.push(request.body);
    }
    assert_eq!(captured[0], captured[1]);
}

#[tokio::test]
async fn official_eof_without_an_event_delimiter_is_rejected_without_native_fallback() {
    let dir = tempfile::TempDir::new().unwrap();
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let fixture = Fixture::new(200, vec![TEXT.trim_end().into()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _) = event::channel();
        let result = send(&codex, &[], &[], &tx).await;
        assert_eq!(
            result.is_ok(),
            backend == crate::ClientBackend::Native,
            "upstream intentionally follows official framing; it must not retry native parsing"
        );
    }
}

fn assert_quiet_empty_completion(rx: &mut EventRx) {
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(&event, Event::Error(_) | Event::Retry { .. })
                && !matches!(&event, Event::Notice { source, .. } if source == "model"),
            "{event:?}"
        );
    }
}

#[tokio::test]
async fn late_agent_reply_makes_a_normal_request_and_can_finish_silently() {
    use bruh_core::agent::Agent;
    use bruh_core::item::{MessageOrigin, Role};
    use bruh_core::plugin::PluginInput;
    use bruh_core::tool::{Registry, ToolCtx};

    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(200, vec![TEXT.into(), EMPTY_FOLLOWUP.into()], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let mut agent = Agent::new(
        Arc::new(codex),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_model(MODEL);
    let (tx, mut rx) = event::channel();
    agent.run("a question", &tx).await.unwrap();
    let first = fixture.request().await;
    let answered = agent.items().to_vec();
    assert!(matches!(
        answered.last(),
        Some(Item::Message {
            role: Role::Assistant,
            ..
        })
    ));
    let prior = agent.cost();
    while rx.try_recv().is_ok() {}

    let mut input = PluginInput::new("[reply from helper]\nChecks complete.", Vec::new());
    input.origin = Some(MessageOrigin::Agent);
    input.answer_optional = true;
    agent.inbox().push_plugin(input);
    let result = agent.run_pending(&tx).await;
    let second = fixture.request().await;
    assert_eq!(second.body["model"], first.body["model"]);
    let second_input = second.body["input"].as_array().unwrap();
    assert!(second_input.iter().any(|item| item["role"] == "assistant"));
    assert_eq!(second_input.last().unwrap()["role"], "user");
    assert_eq!(
        second.body["input"].as_array().unwrap().last().unwrap()["content"][0]["text"],
        "[reply from helper]\nChecks complete."
    );
    assert!(
        result.is_ok(),
        "normal late-reply request failed: {result:?}"
    );
    assert!(
        result.unwrap(),
        "the reply must actually dispatch a model request"
    );
    assert_eq!(&agent.items()[..answered.len()], &answered);
    assert_eq!(
        agent.items().len(),
        answered.len() + 1,
        "no empty assistant or reasoning item is appended"
    );
    assert_eq!(agent.cost().steps, prior.steps + 1);
    assert_eq!(agent.cost().input(), prior.input() + 41_943);
    assert_eq!(agent.cost().output, prior.output + 83);
    assert_eq!(agent.last_input_tokens(), Some(41_943));
    let measurements: Vec<_> = agent
        .records()
        .iter()
        .filter_map(|record| match record {
            bruh_core::SessionRecord::Usage(sample) => Some(sample.usage),
            _ => None,
        })
        .collect();
    assert_eq!(measurements.len(), 2);
    assert_eq!(measurements[1].input, 41_943);
    assert_eq!(measurements[1].output, 83);
    assert_quiet_empty_completion(&mut rx);
    assert!(
        !agent.run_pending(&tx).await.unwrap(),
        "no third request after silence"
    );
}

#[tokio::test]
async fn recorded_normal_empty_completion_recovers_human_turn_and_finishes_unowed_followup() {
    use bruh_core::agent::Agent;
    use bruh_core::retry::RetryPolicy;
    use bruh_core::tool::{Registry, ToolCtx};

    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(
        200,
        vec![EMPTY_FOLLOWUP.into(), TEXT.into(), EMPTY_FOLLOWUP.into()],
        false,
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let mut agent = Agent::new(
        Arc::new(codex),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_model(MODEL)
    .with_retry_policy(RetryPolicy {
        max_retries: 5,
        initial_backoff_ms: 1,
        max_backoff_ms: 4,
    })
    .unwrap();
    let (tx, mut rx) = event::channel();
    agent.run("a human question", &tx).await.unwrap();
    fixture.request().await;
    fixture.request().await;
    agent.ensure_ready_for_input().unwrap();
    assert_eq!(agent.cost().steps, 2);
    assert_eq!(agent.cost().output, 83 + 6);
    assert_eq!(
        agent.items().len(),
        2,
        "only user prompt and recovered answer"
    );
    while rx.try_recv().is_ok() {}

    let mut reply =
        bruh_core::plugin::PluginInput::new("[reply from helper]\nChecks complete.", Vec::new());
    reply.origin = Some(bruh_core::item::MessageOrigin::Agent);
    reply.answer_optional = true;
    agent.inbox().push_plugin(reply);
    assert!(agent.run_pending(&tx).await.unwrap());
    fixture.request().await;
    agent.ensure_ready_for_input().unwrap();
    assert_eq!(agent.cost().steps, 3);
    assert_eq!(
        agent.items().len(),
        3,
        "unowed empty completion does not fabricate assistant or reasoning output"
    );
    assert_eq!(
        agent
            .records()
            .iter()
            .filter(|record| matches!(record, bruh_core::SessionRecord::Usage(_)))
            .count(),
        3
    );
    assert_quiet_empty_completion(&mut rx);
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn recorded_normal_empty_completion_retries_and_fails_an_owed_delegated_request() {
    use bruh_core::agent::Agent;
    use bruh_core::item::MessageOrigin;
    use bruh_core::plugin::PluginInput;
    use bruh_core::retry::RetryPolicy;
    use bruh_core::tool::{Registry, ToolCtx};

    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(
        200,
        vec![
            TEXT.into(),
            EMPTY_FOLLOWUP.into(),
            EMPTY_FOLLOWUP.into(),
            EMPTY_FOLLOWUP.into(),
        ],
        false,
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let mut agent = Agent::new(
        Arc::new(codex),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_model(MODEL)
    .with_retry_policy(RetryPolicy {
        max_retries: 5,
        initial_backoff_ms: 1,
        max_backoff_ms: 4,
    })
    .unwrap();
    let (tx, _rx) = event::channel();
    agent.run("hello", &tx).await.unwrap();
    fixture.request().await;
    let prior = agent.cost();
    let mut input = PluginInput::new("[request #1 from root]\nReview this.", Vec::new());
    input.origin = Some(MessageOrigin::Agent);
    assert!(!input.answer_optional);
    agent.inbox().push_plugin(input);
    let error = agent.run_pending(&tx).await.unwrap_err();
    for _ in 0..3 {
        fixture.request().await;
    }
    assert!(
        error
            .downcast_ref::<ResponseFailure>()
            .is_some_and(ResponseFailure::is_silent)
    );
    assert!(
        diagnostic_error(&error).contains("model returned an empty response after 2 retries"),
        "{}",
        diagnostic_error(&error)
    );
    agent.ensure_ready_for_input().unwrap();
    assert_eq!(agent.last_input_tokens(), Some(41_943));
    assert_eq!(agent.cost().steps, prior.steps + 3);
    assert_eq!(agent.cost().input(), prior.input() + 3 * 41_943);
    assert_eq!(agent.cost().output, prior.output + 3 * 83);
    assert_eq!(agent.items().len(), 3, "only the request is appended");
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert!(fixture.requests.try_recv().is_err());
}

#[tokio::test]
async fn malformed_incomplete_and_refused_codex_responses_still_fail_the_agent() {
    use bruh_core::agent::Agent;
    use bruh_core::tool::{Registry, ToolCtx};

    let mut incomplete = completed(usage());
    incomplete["type"] = json!("response.incomplete");
    incomplete["response"]["status"] = json!("incomplete");
    // An output-limit stop is resampled instead (the cutoff tests below).
    incomplete["response"]["incomplete_details"] = json!({"reason":"content_filter"});
    for source in [
        sse(&[
            json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":null}]}}),
            completed(usage()),
        ]),
        sse(&[incomplete]),
        sse(&[
            json!({"type":"response.output_item.done","item":{"type":"message","role":"assistant",
                "content":[{"type":"refusal","refusal":"No."}]}}),
            completed(usage()),
        ]),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![source], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let mut agent = Agent::new(
            Arc::new(codex),
            Registry::new(),
            ToolCtx {
                cwd: dir.path().into(),
            },
        )
        .with_model(MODEL);
        let (tx, mut rx) = event::channel();
        let error = agent.run("a human question", &tx).await.unwrap_err();
        fixture.request().await;
        let failure = error.downcast_ref::<ResponseFailure>().unwrap();
        assert!(!failure.is_silent(), "{}", diagnostic_error(&error));
        assert_eq!(agent.cost().steps, 1);
        assert_eq!(agent.cost().input(), 100);
        assert_eq!(agent.cost().output, 20);
        assert_eq!(agent.items().len(), 1);
        agent.ensure_ready_for_input().unwrap();
        assert_quiet_empty_completion(&mut rx);
        assert!(fixture.requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn unsupported_items_and_refusals_do_not_fabricate_success_from_raw_snapshots() {
    let dir = tempfile::TempDir::new().unwrap();
    for item in [
        json!({"type":"future_provider_item", "id":"future", "text":"not assistant output"}),
        json!({"type":"message", "id":"msg_refusal", "role":"assistant", "status":"completed",
            "content":[{"type":"refusal", "refusal":"I cannot help"}]}),
    ] {
        let source = sse(&[
            json!({"type":"response.output_item.done", "item":item}),
            completed(usage()),
        ]);
        let fixture = Fixture::new(200, vec![source], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("officially unsupported output is not a success");
        assert_eq!(
            error
                .downcast_ref::<ResponseFailure>()
                .unwrap()
                .usage()
                .input,
            100
        );
        assert_eq!(deltas(&mut rx), (String::new(), String::new()));
    }
}

#[tokio::test]
async fn replay_provenance_uses_official_server_model_not_payload_model() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut modified = events(REASONING);
    for event in &mut modified {
        if let Some(response) = event.get_mut("response") {
            response["model"] = json!("payload-model-is-not-authoritative");
        }
    }
    for (headers, expected_model) in [
        ("", MODEL),
        (
            "OpenAI-Model: official-server-model\r\n",
            "official-server-model",
        ),
    ] {
        let fixture = Fixture::with_headers(200, vec![sse(&modified)], false, headers).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let response = send(&codex, &[], &[], &tx).await.unwrap();
        for item in &response.items {
            assert_eq!(item.opaque().unwrap().model, expected_model);
        }
    }
}

#[tokio::test]
async fn official_stream_errors_are_transient_independent_of_displayed_output() {
    let dir = tempfile::TempDir::new().unwrap();
    for displayed in [false, true] {
        let mut terminal = completed(usage());
        // A terminal id with the wrong type becomes the SDK's ApiError::Stream,
        // not one of a short allowlist of EOF/idle-timeout error messages.
        terminal["response"]["id"] = json!(9);
        let mut source = Vec::new();
        if displayed {
            source.push(json!({"type":"response.output_text.delta", "delta":"partial"}));
        }
        source.push(terminal);
        let fixture = Fixture::new(200, vec![sse(&source)], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("malformed official terminal must fail");
        assert!(codex.is_retryable(&error), "{error:#}");
        assert_eq!(deltas(&mut rx).0, if displayed { "partial" } else { "" });
    }
}

#[tokio::test]
async fn raw_terminal_output_cannot_replace_an_official_item_done_event() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut terminal = completed(usage());
    terminal["response"]["output"] = json!([message()["item"].clone()]);
    let fixture = Fixture::new(200, vec![sse(&[terminal])], false).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::ClientBackend::Upstream,
    )
    .await;
    let (tx, _) = event::channel();
    let error = send(&codex, &[], &[], &tx)
        .await
        .err()
        .expect("raw metadata must not become assistant success");
    assert_eq!(
        error
            .downcast_ref::<ResponseFailure>()
            .unwrap()
            .usage()
            .input,
        100
    );
}

#[tokio::test]
async fn failed_terminal_preserves_only_valid_measured_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut invalid = usage();
    invalid["input_tokens"] = json!(-1);
    for reported in [usage(), Value::Null, invalid] {
        let failed = json!({"type":"response.failed", "response": {
            "id":"resp_failed", "status":"failed", "usage":reported,
            "error":{"code":"invalid_prompt", "message":"fixture rejected prompt"}
        }});
        let fixture = Fixture::new(200, vec![sse(&[failed])], false).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await;
        let (tx, _) = event::channel();
        let error = send(&codex, &[], &[], &tx)
            .await
            .err()
            .expect("failed terminal must stay an error");
        assert!(
            format!("{error:#}").contains("fixture rejected prompt"),
            "{error:#}"
        );
        if reported == usage() {
            assert_eq!(
                error
                    .downcast_ref::<ResponseFailure>()
                    .unwrap()
                    .usage()
                    .input,
                100
            );
        } else {
            assert!(
                error.downcast_ref::<ResponseFailure>().is_none(),
                "invalid or absent counts are not measurements"
            );
        }
        assert!(!codex.is_retryable(&error));
    }
}

#[tokio::test]
async fn source_owner_drops_pending_bytes_synchronously_and_only_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct PendingBytes(Arc<AtomicUsize>);
    impl Stream for PendingBytes {
        type Item = std::result::Result<bytes::Bytes, TransportError>;
        fn poll_next(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }
    impl Drop for PendingBytes {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let (mut bytes, owner) = Source::wrap(Box::pin(PendingBytes(dropped.clone())));
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    drop(owner);
    assert_eq!(
        dropped.load(Ordering::SeqCst),
        1,
        "the source must be released inline, not by the parser task"
    );
    assert!(bytes.next().await.is_none());
    drop(bytes);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_releases_the_http_source_while_the_sdk_parser_is_waiting() {
    let dir = tempfile::TempDir::new().unwrap();
    let source = sse(&[
        json!({"type":"response.created", "response":{"id":"resp_waiting"}}),
        json!({"type":"response.output_text.delta", "delta":"waiting"}),
    ]);
    let mut fixture = Fixture::new(200, vec![source], true).await;
    let codex = Arc::new(
        client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::ClientBackend::Upstream,
        )
        .await,
    );
    let (tx, mut rx) = event::channel();
    let task = tokio::spawn(async move { codex.stream(request(&[], &[]), &tx).await });
    fixture.request().await;
    // Receiving a typed delta establishes that ResponsesClient has spawned and
    // is consuming its parser; the incomplete response then waits for bytes.
    tokio::time::timeout(WAIT, async {
        loop {
            if matches!(rx.recv().await.expect("attempt ended before its typed delta"), Event::TextDelta(text) if text == "waiting") {
                break;
            }
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(
        task.await
            .err()
            .expect("attempt task must be cancelled")
            .is_cancelled()
    );
    tokio::time::timeout(WAIT, fixture.closed.recv())
        .await
        .expect(
            "dropping the attempt must close its source promptly, not wait for SDK idle timeout",
        )
        .expect("fixture must observe the closed socket");
}

#[tokio::test]
async fn history_only_escaped_tool_names_reverse_map_across_both_backends() {
    let dir = tempfile::TempDir::new().unwrap();
    let wire_name = wire::wire_tool_name("demo.echo");
    let modified = events(
        TOOL.replace("\"ping\"", &serde_json::to_string(&wire_name).unwrap())
            .as_str(),
    );
    let history = [
        Item::ToolCall {
            id: "call_prev".into(),
            name: "demo.echo".into(),
            args: "{}".into(),
            opaque: None,
        },
        Item::ToolResult {
            id: "call_prev".into(),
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
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let mut fixture = Fixture::new(200, vec![sse(&modified)], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _) = event::channel();
        let response = send(&codex, &history, &[], &tx).await.unwrap();
        assert!(
            matches!(
                &response.items[..],
                [Item::ToolCall { name, args, .. }] if name == "demo.echo" && args == "{\"value\":7}"
            ),
            "expected neutral name from history for {backend:?}, got {:?}",
            response.items
        );
        let captured = fixture.request().await;
        assert_eq!(captured.body["input"][0]["name"], wire_name);
    }
}

/// What the agent should see after a recorded output-limit stop: the notice core
/// adds to the next attempt of that step (`docs/specs/provider.md`).
pub(super) const CUTOFF_NOTICE: &str = "cut off at the output limit";

fn carries_cutoff_notice(body: &Value) -> bool {
    body["input"].to_string().contains(CUTOFF_NOTICE)
}

#[tokio::test]
async fn a_recorded_output_limit_stop_is_a_measured_truncation_on_both_http_clients() {
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![CUTOFF.into()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, mut rx) = event::channel();
        let error = send(&codex, &[], &[], &tx).await.err().expect("must fail");
        fixture.request().await;
        let failure = error
            .downcast_ref::<ResponseFailure>()
            .unwrap_or_else(|| panic!("{backend:?}: unmeasured: {error:#}"));
        assert!(failure.is_truncated(), "{backend:?}: {error:#}");
        assert_eq!(failure.usage().input, 164, "{backend:?}");
        assert_eq!(failure.usage().output, 300, "{backend:?}");
        assert!(
            failure.ttft().is_some(),
            "{backend:?}: argument deltas are the first output"
        );
        assert!(
            model_error(&error).contains("max_output_tokens"),
            "{backend:?}: {}",
            model_error(&error)
        );
        while let Ok(event) = rx.try_recv() {
            assert!(
                !matches!(event, Event::ToolStart { .. } | Event::Item(_)),
                "{backend:?}: a cut-off call is never announced"
            );
        }
    }
}

#[tokio::test]
async fn an_unmeasured_or_other_incomplete_stop_is_not_a_truncation_on_both_http_clients() {
    let mut unmeasured = events(CUTOFF);
    unmeasured.last_mut().unwrap()["response"]["usage"] = Value::Null;
    let mut filtered = events(CUTOFF);
    filtered.last_mut().unwrap()["response"]["incomplete_details"]["reason"] =
        json!("content_filter");
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        for (source, measured) in [(sse(&unmeasured), false), (sse(&filtered), true)] {
            let dir = tempfile::TempDir::new().unwrap();
            let mut fixture = Fixture::new(200, vec![source], false).await;
            let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
            let (tx, _rx) = event::channel();
            let error = send(&codex, &[], &[], &tx).await.err().expect("must fail");
            fixture.request().await;
            let failure = error.downcast_ref::<ResponseFailure>();
            assert_eq!(failure.is_some(), measured, "{backend:?}: {error:#}");
            assert!(
                failure.is_none_or(|failure| !failure.is_truncated()),
                "{backend:?}: {error:#}"
            );
        }
    }
}

fn cutoff_agent(codex: crate::Codex, dir: &Path) -> bruh_core::agent::Agent {
    use bruh_core::tool::{Registry, ToolCtx};
    bruh_core::agent::Agent::new(
        Arc::new(codex),
        Registry::new(),
        ToolCtx { cwd: dir.into() },
    )
    .with_model(MODEL)
    .with_retry_policy(retry_policy(5))
    .unwrap()
}

fn assert_nothing_of_a_cut_off_reply(agent: &bruh_core::agent::Agent, rx: &mut EventRx) {
    assert!(
        !agent
            .items()
            .iter()
            .any(|item| matches!(item, Item::ToolCall { .. } | Item::ToolResult { .. })),
        "a cut-off call is never committed or run"
    );
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::ToolStart { .. }), "never announced");
    }
}

#[tokio::test]
async fn the_agent_resamples_a_recorded_output_limit_stop_with_a_notice_on_both_http_clients() {
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![CUTOFF.into(), TEXT.into()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let mut agent = cutoff_agent(codex, dir.path());
        let (tx, mut rx) = event::channel();
        tokio::time::timeout(WAIT, agent.run("write the numbers", &tx))
            .await
            .unwrap()
            .unwrap_or_else(|error| panic!("{backend:?}: {error:#}"));
        let first = fixture.request().await;
        let second = fixture.request().await;
        assert!(!carries_cutoff_notice(&first.body), "{backend:?}");
        assert!(
            carries_cutoff_notice(&second.body),
            "{backend:?}: {}",
            second.body["input"]
        );
        assert!(
            fixture.requests.try_recv().is_err(),
            "{backend:?}: exactly one resample"
        );
        assert_eq!(agent.cost().steps, 2, "{backend:?}");
        assert_eq!(
            agent.cost().output,
            300 + 6,
            "{backend:?}: the cut-off is paid for"
        );
        assert_eq!(
            agent.items().len(),
            2,
            "{backend:?}: prompt and answer only"
        );
        assert!(
            !format!("{:?}", agent.items()[1]).contains(CUTOFF_NOTICE),
            "{backend:?}: the notice never enters history"
        );
        assert_nothing_of_a_cut_off_reply(&agent, &mut rx);
        agent.ensure_ready_for_input().unwrap();
    }
}

#[tokio::test]
async fn repeated_output_limit_stops_end_the_turn_at_rest_after_the_step_bound() {
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![CUTOFF.into(); 4], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let mut agent = cutoff_agent(codex, dir.path());
        let (tx, mut rx) = event::channel();
        let error = tokio::time::timeout(WAIT, agent.run("write the numbers", &tx))
            .await
            .unwrap()
            .unwrap_err();
        for attempt in 0..3 {
            let request = fixture.request().await;
            assert_eq!(
                carries_cutoff_notice(&request.body),
                attempt > 0,
                "{backend:?} {attempt}"
            );
        }
        assert!(
            fixture.requests.try_recv().is_err(),
            "{backend:?}: at most two resamples"
        );
        assert!(
            format!("{error:#}").contains("hit the output limit 3 times"),
            "{backend:?}: {error:#}"
        );
        assert_eq!(agent.cost().steps, 3, "{backend:?}");
        assert_eq!(agent.cost().output, 900, "{backend:?}");
        assert_eq!(agent.items().len(), 1, "{backend:?}: only the prompt");
        assert_nothing_of_a_cut_off_reply(&agent, &mut rx);
        agent.ensure_ready_for_input().unwrap();
    }
}

#[tokio::test]
async fn a_completed_response_after_a_cut_off_item_fails_on_both_http_clients() {
    let mut events = events(CUTOFF);
    let last = events.last_mut().unwrap();
    last["type"] = json!("response.completed");
    last["response"]["status"] = json!("completed");
    last["response"]["incomplete_details"] = Value::Null;
    last["response"]["output"] = json!([]);
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![sse(&events)], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _rx) = event::channel();
        let error = send(&codex, &[], &[], &tx).await.err().expect("must fail");
        fixture.request().await;
        assert!(
            format!("{error:#}").contains("incomplete"),
            "{backend:?}: {error:#}"
        );
        assert!(
            error
                .downcast_ref::<ResponseFailure>()
                .is_none_or(|failure| !failure.is_truncated() && !failure.is_silent()),
            "{backend:?}: {error:#}"
        );
    }
}

#[tokio::test]
async fn a_completed_response_after_cut_off_reasoning_fails_on_both_http_clients() {
    // The SDK's reasoning type has no `status`, so only the raw-frame count
    // catches this on the upstream client.
    let events = [
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning",
            "id": "rs_cut", "status": "incomplete", "summary": [], "encrypted_content": "opaque"}}),
        message(),
        completed(usage()),
    ];
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![sse(&events)], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, _rx) = event::channel();
        let error = send(&codex, &[], &[], &tx).await.err().expect("must fail");
        fixture.request().await;
        assert!(
            format!("{error:#}").contains("incomplete output item"),
            "{backend:?}: {error:#}"
        );
        assert!(
            error
                .downcast_ref::<ResponseFailure>()
                .is_none_or(|failure| !failure.is_truncated() && !failure.is_silent()),
            "{backend:?}: {error:#}"
        );
    }
}

#[tokio::test]
async fn core_retries_an_unmeasured_upstream_stream_failure_on_both_http_clients() {
    let failed = sse(&[
        json!({"type": "response.failed", "response": {"id": "", "status": "failed",
        "error": {"message": "the upstream ended the stream before it finished"}, "usage": null}}),
    ]);
    for backend in [crate::ClientBackend::Native, crate::ClientBackend::Upstream] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut fixture = Fixture::new(200, vec![failed.clone(), TEXT.into()], false).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), backend).await;
        let (tx, mut rx) = event::channel();
        let response = tokio::time::timeout(
            WAIT,
            retry_policy(3).stream(&codex, request(&[], &[]), &tx, &tx),
        )
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("{backend:?}: {error:#}"));
        assert!(!response.items.is_empty(), "{backend:?}");
        fixture.request().await;
        fixture.request().await;
        let mut retries = 0;
        while let Ok(event) = rx.try_recv() {
            retries += usize::from(matches!(event, Event::Retry { .. }));
        }
        assert_eq!(retries, 1, "{backend:?}");
    }
}
