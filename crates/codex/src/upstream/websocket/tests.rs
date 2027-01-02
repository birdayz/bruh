use super::*;
use crate::wire;
use bruh_core::diagnostics::{diagnostic_error, model_error};
use bruh_core::event::{self, Event};
use bruh_core::item::{Item, Opaque};
use bruh_core::provider::{
    JsonSchema, OutputOptions, Provider, ResponseFailure, ToolChoice, ToolSpec, Turn,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message,
    http::HeaderMap,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

const MODEL: &str = "gpt-5.6-sol";
const TEXT: &str = include_str!("../../../tests/fixtures/text_reasoning.sse");
const TOOL: &str = include_str!("../../../tests/fixtures/tool_call.sse");
const REASONING: &str = include_str!("../../../tests/fixtures/reasoning.sse");
const CUTOFF_FRAMES: &str = include_str!("../../../tests/fixtures/cutoff_tool_ws.jsonl");
const WAIT: Duration = Duration::from_secs(3);
const TURN_STATE_HEADER: &str = "x-codex-turn-state";

#[derive(Clone, Copy)]
enum Behavior {
    Respond,
    TurnStateUpgrade(&'static str),
    FragmentedResponse,
    RejectUpgrade,
    CloseSubmitted,
    HoldFirst,
    Interrupt {
        attempts: usize,
        text: bool,
        status: bool,
    },
}

struct Capture {
    connection: usize,
    method: String,
    path: String,
    headers: HeaderMap,
    body: Option<Value>,
}

struct Fixture {
    endpoint: String,
    captures: mpsc::UnboundedReceiver<Capture>,
    closed: mpsc::UnboundedReceiver<usize>,
    connections: Arc<AtomicUsize>,
    posts: Arc<AtomicUsize>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    #[expect(
        clippy::result_large_err,
        reason = "Tungstenite's handshake callback requires an unboxed HTTP error response"
    )]
    async fn new(behavior: Behavior, sources: Vec<String>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
        let (capture_tx, captures) = mpsc::unbounded_channel();
        let (closed_tx, closed) = mpsc::unbounded_channel();
        let connections = Arc::new(AtomicUsize::new(0));
        let posts = Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        let post_count = posts.clone();
        let sources = Arc::new(sources);
        let submitted = Arc::new(AtomicUsize::new(0));
        let server = tokio::spawn(async move {
            let mut tasks = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let connection = count.fetch_add(1, Ordering::SeqCst) + 1;
                        let capture_tx = capture_tx.clone();
                        let closed_tx = closed_tx.clone();
                        let sources = sources.clone();
                        let submitted = submitted.clone();
                        let post_count = post_count.clone();
                        tasks.spawn(async move {
                            let mut prefix = [0_u8; 3];
                            let method = loop {
                                let read = socket.peek(&mut prefix).await.unwrap();
                                assert!(read > 0);
                                if read == prefix.len() { break prefix; }
                                tokio::task::yield_now().await;
                            };
                            if &method == b"POS" {
                                post_count.fetch_add(1, Ordering::SeqCst);
                                let mut raw = Vec::new();
                                let mut buffer = [0_u8; 4096];
                                let end = loop {
                                    let read = socket.read(&mut buffer).await.unwrap();
                                    assert!(read > 0);
                                    raw.extend_from_slice(&buffer[..read]);
                                    if let Some(end) = raw.windows(4).position(|bytes| bytes == b"\r\n\r\n") { break end + 4; }
                                };
                                let head = std::str::from_utf8(&raw[..end]).unwrap();
                                let path = head.lines().next().unwrap().split_whitespace().nth(1).unwrap().to_owned();
                                let length: usize = head.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:")
                                    .map(|length| length.trim().parse().unwrap())).unwrap();
                                while raw.len() < end + length {
                                    let read = socket.read(&mut buffer).await.unwrap();
                                    assert!(read > 0);
                                    raw.extend_from_slice(&buffer[..read]);
                                }
                                capture_tx.send(Capture { connection, method: "POST".into(), path, headers: HeaderMap::new(),
                                    body: Some(serde_json::from_slice(&raw[end..end + length]).unwrap()) }).unwrap();
                                let body = TEXT;
                                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                                return;
                            }
                            assert_eq!(&method, b"GET");
                            let mut ws = match tokio_tungstenite::accept_hdr_async_with_config(socket,
                                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                                 mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                                    capture_tx.send(Capture { connection, method: req.method().to_string(), path: req.uri().to_string(),
                                        headers: req.headers().clone(), body: None }).unwrap();
                                    if matches!(behavior, Behavior::RejectUpgrade) {
                                        Err(tokio_tungstenite::tungstenite::http::Response::builder().status(404)
                                            .body(Some("websocket upgrade unavailable".into())).unwrap())
                                    } else {
                                        if let Behavior::TurnStateUpgrade(state) = behavior
                                            && connection == 1
                                        {
                                            response.headers_mut().insert(TURN_STATE_HEADER, state.parse().unwrap());
                                        }
                                        Ok(response)
                                    }
                                }, Some(tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default())).await {
                                    Ok(ws) => ws,
                                    Err(_) if matches!(behavior, Behavior::RejectUpgrade) => return,
                                    Err(error) => panic!("fixture WebSocket handshake failed: {error}"),
                                };
                            while let Some(frame) = ws.next().await {
                                let text = match frame {
                                    Ok(Message::Text(text)) => text,
                                    Ok(Message::Close(_)) | Err(_) => break,
                                    Ok(_) => continue,
                                };
                                let body: Value = serde_json::from_str(&text).unwrap();
                                capture_tx.send(Capture { connection, method: "CREATE".into(), path: String::new(),
                                    headers: HeaderMap::new(), body: Some(body) }).unwrap();
                                let index = submitted.fetch_add(1, Ordering::SeqCst);
                                if let Behavior::Interrupt { attempts, text, status } = behavior
                                    && index < attempts
                                {
                                    let frames = sources.get(index).filter(|source| !source.is_empty()).map(|source| {
                                        source.lines().filter_map(|line| line.strip_prefix("data: "))
                                            .map(|payload| serde_json::from_str::<Value>(payload).unwrap()).collect()
                                    }).unwrap_or_else(|| interrupted_frames(text));
                                    for frame in frames {
                                        ws.send(Message::Text(frame.to_string().into())).await.unwrap();
                                    }
                                    let close = status.then(|| CloseFrame {
                                        code: CloseCode::Error,
                                        reason: "fixture internal error \u{1b}]52;c;unsafe\u{7}".into(),
                                    });
                                    ws.send(Message::Close(close)).await.unwrap();
                                    break;
                                }
                                if matches!(behavior, Behavior::CloseSubmitted) {
                                    ws.send(Message::Close(None)).await.unwrap();
                                    break;
                                }
                                if matches!(behavior, Behavior::HoldFirst) && index == 0 {
                                    ws.send(Message::Text(json!({"type":"response.output_text.delta", "delta":"waiting"}).to_string().into())).await.unwrap();
                                    continue;
                                }
                                let source = sources.get(index).map(String::as_str).unwrap_or(TEXT);
                                for payload in source.lines().filter_map(|line| line.strip_prefix("data: ")) {
                                    if matches!(behavior, Behavior::FragmentedResponse)
                                        && serde_json::from_str::<Value>(payload).unwrap()["type"] == "response.output_item.done"
                                    {
                                        use tokio_tungstenite::tungstenite::protocol::frame::{Frame, coding::{Data, OpCode}};
                                        // RFC6455 continuation frames split the original text even
                                        // inside multibyte UTF-8 and whitespace/Markdown spans.
                                        for (at, byte) in payload.as_bytes().iter().enumerate() {
                                            let opcode = if at == 0 { Data::Text } else { Data::Continue };
                                            ws.feed(Message::Frame(Frame::message(vec![*byte], OpCode::Data(opcode),
                                                at + 1 == payload.len()))).await.unwrap();
                                        }
                                        ws.flush().await.unwrap();
                                    } else if ws.send(Message::Text(payload.to_owned().into())).await.is_err() { break; }
                                }
                            }
                            let _ = closed_tx.send(connection);
                        });
                    }
                    finished = tasks.join_next(), if !tasks.is_empty() => { finished.unwrap().unwrap(); }
                }
            }
        });
        Self {
            endpoint,
            captures,
            closed,
            connections,
            posts,
            server,
        }
    }

    async fn next(&mut self) -> Capture {
        tokio::time::timeout(WAIT, self.captures.recv())
            .await
            .unwrap()
            .unwrap()
    }
}

fn interrupted_frames(text: bool) -> Vec<Value> {
    let mut frames = vec![json!({"type":"response.created","response":{"id":"resp_interrupted"}})];
    if text {
        frames.push(json!({"type":"response.output_text.delta","delta":"partial answer"}));
    } else {
        frames.push(json!({"type":"response.reasoning_summary_text.delta","summary_index":0,"delta":"failed planning"}));
        frames.push(json!({"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_interrupted",
            "summary":[{"type":"summary_text","text":"failed planning"}],"encrypted_content":"failed encrypted reasoning"}}));
    }
    frames
}

fn retry_policy(max_retries: u32) -> bruh_core::retry::RetryPolicy {
    bruh_core::retry::RetryPolicy {
        max_retries,
        initial_backoff_ms: 1,
        max_backoff_ms: 2,
    }
}

fn save_login(path: &std::path::Path, token: &str) {
    // No refresh token and no live endpoints: every network operation in this
    // suite terminates at its loopback fixture, including auth failures.
    std::fs::write(
        path,
        json!({"tokens":{"access_token":token,"account_id":"fixture-account"}}).to_string(),
    )
    .unwrap();
}

async fn client(
    fixture: &Fixture,
    path: &std::path::Path,
    transport: crate::TransportMode,
) -> crate::Codex {
    save_login(path, "fixture-token");
    let mut codex = crate::Codex::new()
        .with_client_backend(crate::ClientBackend::Upstream)
        .with_transport(transport)
        .with_auth_path(path)
        .with_endpoint(&fixture.endpoint);
    codex.models_endpoint = "http://127.0.0.1:1/catalog-must-not-be-called".into();
    codex.models.lock().await.replace(crate::CatalogState {
        entries: Vec::new(),
        fetched_at: Instant::now(),
    });
    codex
}

fn request<'a>(conversation: Option<&'a str>, model: &'a str, items: &'a [Item]) -> Request<'a> {
    Request {
        conversation_id: conversation,
        model,
        effort: Some("low"),
        system: "fixture system instructions",
        items,
        tools: &[],
        output: Default::default(),
    }
}

async fn send(codex: &crate::Codex, req: Request<'_>) -> Result<Response> {
    let (tx, _) = event::channel();
    tokio::time::timeout(WAIT, codex.stream(req, &tx))
        .await
        .unwrap()
}

fn assert_create(capture: &Capture) -> &Value {
    assert_eq!(capture.method, "CREATE");
    let body = capture.body.as_ref().unwrap();
    assert_eq!(body["type"], "response.create");
    assert!(
        body.get("previous_response_id").is_none(),
        "every request sends full authoritative history"
    );
    body
}

#[tokio::test]
async fn core_recovers_a_websocket_close_after_partial_reasoning_or_assistant_text() {
    let dir = tempfile::TempDir::new().unwrap();
    for text in [false, true] {
        let mut fixture = Fixture::new(
            Behavior::Interrupt {
                attempts: 1,
                text,
                status: true,
            },
            vec![String::new(), TOOL.into()],
        )
        .await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Auto,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let response = tokio::time::timeout(
            WAIT,
            retry_policy(3).stream(&codex, request(Some("recover"), MODEL, &[]), &tx, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            matches!(&response.items[..], [Item::ToolCall { name, args, .. }] if name == "ping" && args == "{\"value\":7}"),
            "failed partial items must not enter authoritative history"
        );
        let first_handshake = fixture.next().await;
        let first_create = fixture.next().await;
        let second_handshake = fixture.next().await;
        let second_create = fixture.next().await;
        assert_eq!(first_handshake.method, "GET");
        assert_eq!(second_handshake.method, "GET");
        assert_ne!(first_handshake.connection, second_handshake.connection);
        assert_eq!(assert_create(&first_create), assert_create(&second_create));
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
        assert_eq!(
            fixture.posts.load(Ordering::SeqCst),
            0,
            "stream recovery must not become an HTTP handoff"
        );
        let mut emitted = Vec::new();
        while let Ok(event) = rx.try_recv() {
            emitted.push(event);
        }
        let boundaries: Vec<_> = emitted
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, Event::Retry { .. }))
            .collect();
        assert_eq!(boundaries.len(), 1);
        assert!(
            matches!(boundaries[0].1, Event::Retry { attempt: 1, max_retries: 3, error, .. }
            if error.contains("Peer WebSocket close: code 1011") && error.contains("fixture internal error") && !error.contains('\u{1b}'))
        );
        assert_eq!(
            emitted[..boundaries[0].0]
                .iter()
                .filter(|event| if text {
                    matches!(event, Event::TextDelta(delta) if delta == "partial answer")
                } else {
                    matches!(event, Event::ReasoningDelta(delta) if delta == "failed planning")
                })
                .count(),
            1,
            "the failed attempt stays visible before its explicit retry boundary"
        );
        assert!(!emitted.iter().any(|event| matches!(
            event,
            Event::ToolStart { .. } | Event::ToolEnd { .. } | Event::Item(Item::ToolCall { .. })
        )));
    }
}

#[tokio::test]
async fn explicit_websocket_recovery_budget_and_disabled_retries_do_not_launch_extra_creates() {
    let dir = tempfile::TempDir::new().unwrap();
    for max_retries in [0, 2] {
        let mut fixture = Fixture::new(
            Behavior::Interrupt {
                attempts: usize::MAX,
                text: false,
                status: true,
            },
            vec![],
        )
        .await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Websocket,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let error = tokio::time::timeout(
            WAIT,
            retry_policy(max_retries).stream(
                &codex,
                request(Some("exhausted"), MODEL, &[]),
                &tx,
                &tx,
            ),
        )
        .await
        .unwrap()
        .err()
        .expect("all attempts close before completion");
        assert!(
            codex.is_retryable(&error),
            "partial reasoning must not alter transient classification"
        );
        assert!(error.downcast_ref::<ResponseFailure>().is_none());
        let diagnostic = diagnostic_error(&error);
        assert!(
            diagnostic.contains("Peer WebSocket close: code 1011"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("fixture internal error"),
            "{diagnostic}"
        );
        assert!(
            !diagnostic.contains('\u{1b}'),
            "close reasons must be control-safe"
        );
        for _ in 0..=max_retries {
            assert_eq!(fixture.next().await.method, "GET");
            assert_create(&fixture.next().await);
        }
        assert_eq!(
            fixture.connections.load(Ordering::SeqCst),
            max_retries as usize + 1
        );
        assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
        assert!(
            codex.websockets.0.lock().unwrap().is_empty(),
            "failed sessions must never be recached"
        );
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

#[tokio::test]
async fn auto_exhausts_websocket_retries_then_uses_http_stickily_for_only_that_identity() {
    let dir = tempfile::TempDir::new().unwrap();
    for conversation in [Some("sticky"), None] {
        let mut fixture = Fixture::new(
            Behavior::Interrupt {
                attempts: 3,
                text: false,
                status: true,
            },
            vec![],
        )
        .await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Auto,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let response = tokio::time::timeout(
            WAIT,
            retry_policy(2).stream(&codex, request(conversation, MODEL, &[]), &tx, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"));
        for _ in 0..3 {
            assert_eq!(fixture.next().await.method, "GET");
            assert_create(&fixture.next().await);
        }
        assert_eq!(
            fixture.next().await.method,
            "POST",
            "HTTP is a core recovery stage only after the full WebSocket budget"
        );
        assert_eq!(fixture.connections.load(Ordering::SeqCst), 4);
        let identity = conversation.unwrap_or(&codex.session_id);
        assert!(codex.websockets.uses_http(identity));
        let mut retries = 0;
        let mut handoffs = 0;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Retry { error, .. } => {
                    if error.contains("switching this conversation to HTTP") {
                        handoffs += 1;
                    } else {
                        retries += 1;
                    }
                }
                Event::Notice { message, .. }
                    if message.contains("switching this conversation to HTTP") =>
                {
                    handoffs += 1
                }
                _ => {}
            }
        }
        assert_eq!(retries, 2);
        assert_eq!(
            handoffs, 1,
            "the transport stage boundary must be explained explicitly"
        );
        send(&codex, request(conversation, MODEL, &[]))
            .await
            .unwrap();
        assert_eq!(
            fixture.next().await.method,
            "POST",
            "later requests for the exhausted identity remain on HTTP"
        );
        send(&codex, request(Some("new-conversation"), MODEL, &[]))
            .await
            .unwrap();
        assert_eq!(
            fixture.next().await.method,
            "GET",
            "an unrelated identity still probes WebSocket"
        );
        assert_create(&fixture.next().await);
        assert_eq!(fixture.posts.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn disabled_auto_retries_do_not_start_an_http_recovery_stage() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(
        Behavior::Interrupt {
            attempts: 1,
            text: false,
            status: true,
        },
        vec![],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Auto,
    )
    .await;
    let (tx, mut rx) = event::channel();
    assert!(
        tokio::time::timeout(
            WAIT,
            retry_policy(0).stream(&codex, request(Some("disabled"), MODEL, &[]), &tx, &tx)
        )
        .await
        .unwrap()
        .is_err()
    );
    assert_eq!(fixture.next().await.method, "GET");
    assert_create(&fixture.next().await);
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
    assert!(!codex.websockets.uses_http("disabled"));
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::Retry { .. } | Event::Notice { .. }));
    }
}

#[test]
fn sticky_http_identities_are_bounded_and_refresh_without_duplicates() {
    let sessions = Sessions::default();
    for index in 0..=HTTP_IDENTITIES {
        sessions.prefer_http(&format!("identity-{index}"));
    }
    assert_eq!(sessions.1.lock().unwrap().len(), HTTP_IDENTITIES);
    assert!(!sessions.uses_http("identity-0"));
    assert!(sessions.uses_http("identity-1"));
    sessions.prefer_http("new-identity");
    assert!(
        !sessions.uses_http("identity-2"),
        "using an identity refreshes its eviction order"
    );
    assert!(sessions.uses_http("identity-1"));
    sessions.prefer_http("identity-1");
    assert_eq!(sessions.1.lock().unwrap().len(), HTTP_IDENTITIES);
    assert_eq!(
        sessions
            .1
            .lock()
            .unwrap()
            .iter()
            .filter(|id| id.as_str() == "identity-1")
            .count(),
        1
    );
}

#[test]
fn only_auto_sampling_failures_offer_a_core_http_recovery_stage() {
    let transient = || {
        super::super::classify(ApiError::Stream(
            "websocket closed before completion".into(),
        ))
    };
    let sampled = transient().context(SamplingFailure);
    for transport in [
        crate::TransportMode::Http,
        crate::TransportMode::Websocket,
        crate::TransportMode::Auto,
    ] {
        let codex = crate::Codex::new()
            .with_client_backend(crate::ClientBackend::Upstream)
            .with_transport(transport);
        assert_eq!(
            codex.retry_fallback(&sampled).is_some(),
            transport == crate::TransportMode::Auto
        );
        assert!(
            codex.retry_fallback(&transient()).is_none(),
            "pre-upgrade failures do not authorize changing transports"
        );
    }
    let codex = crate::Codex::new()
        .with_client_backend(crate::ClientBackend::Upstream)
        .with_transport(crate::TransportMode::Auto);
    for failure in [
        ApiError::Transport(codex_client::TransportError::Network(
            "certificate verification failed".into(),
        )),
        ApiError::Transport(codex_client::TransportError::Policy(
            codex_client::NetworkPolicyDenied::Destination,
        )),
        ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            message: "refused".into(),
        },
    ] {
        assert!(
            codex
                .retry_fallback(&super::super::classify(failure))
                .is_none()
        );
    }
}

#[tokio::test]
async fn close_without_status_diagnostics_do_not_fabricate_a_normal_close() {
    let dir = tempfile::TempDir::new().unwrap();
    let fixture = Fixture::new(
        Behavior::Interrupt {
            attempts: 1,
            text: false,
            status: false,
        },
        vec![],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let error = send(&codex, request(Some("no-status"), MODEL, &[]))
        .await
        .err()
        .expect("statusless close still interrupts the response");
    assert!(codex.is_retryable(&error));
    let diagnostic = diagnostic_error(&error);
    assert!(
        diagnostic.contains("Peer WebSocket close: code not supplied; reason not supplied"),
        "{diagnostic}"
    );
    assert!(!diagnostic.contains("Peer WebSocket close: code 1000"));
    assert!(codex.websockets.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closed_websocket_application_payloads_are_human_diagnostics_not_model_errors() {
    const SENTINEL: &str = "WS_RESPONSE_BODY_SENTINEL";
    let frame = json!({"type":"provider.private_diagnostic","payload":SENTINEL});
    let dir = tempfile::TempDir::new().unwrap();
    let fixture = Fixture::new(
        Behavior::Interrupt {
            attempts: 1,
            text: false,
            status: true,
        },
        vec![format!("data: {frame}\n\n")],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let error = send(&codex, request(Some("safe-error"), MODEL, &[]))
        .await
        .err()
        .expect("close interrupts the response");
    let model = model_error(&error);
    assert!(
        model.contains("closed"),
        "the model still needs the known stream failure cause: {model}"
    );
    assert!(
        model.contains("1011"),
        "the peer close code is safe classification metadata: {model}"
    );
    assert!(!model.contains(SENTINEL));
    assert!(
        !model.contains("fixture internal error"),
        "peer close reasons remain human-only"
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
        assert!(!ordinary.contains("fixture internal error"));
    }
    assert!(!format!("{error:#}").contains("WebSocket response dump"));
    assert!(!format!("{error:?}").contains("WebSocket response dump"));
    let human = diagnostic_error(&error);
    assert!(human.contains(&frame.to_string()));
    assert!(human.contains("Peer WebSocket close: code 1011"));
    assert!(human.contains("fixture internal error"));
    assert!(!human.contains('\u{1b}'));
    assert!(codex.is_retryable(&error));
    assert!(error.downcast_ref::<crate::Interrupted>().is_some());
    assert!(codex.websockets.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_tool_snapshots_are_not_committed_or_executed_before_successful_completion() {
    let dir = tempfile::TempDir::new().unwrap();
    let prefix = TOOL
        .split("event: response.completed")
        .next()
        .unwrap()
        .to_owned();
    let mut fixture = Fixture::new(
        Behavior::Interrupt {
            attempts: 1,
            text: false,
            status: true,
        },
        vec![prefix, TOOL.into()],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Auto,
    )
    .await;
    let (tx, mut rx) = event::channel();
    let response = tokio::time::timeout(
        WAIT,
        retry_policy(3).stream(&codex, request(Some("tool-recovery"), MODEL, &[]), &tx, &tx),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(&response.items[..], [Item::ToolCall { name, args, .. }] if name == "ping" && args == "{\"value\":7}")
    );
    for _ in 0..2 {
        assert_eq!(fixture.next().await.method, "GET");
        assert_create(&fixture.next().await);
    }
    let mut retries = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            Event::Retry { .. } => retries += 1,
            Event::ToolStart { .. }
            | Event::ToolEnd { .. }
            | Event::Item(Item::ToolCall { .. }) => {
                panic!("incomplete provider tool calls must not execute or be committed")
            }
            _ => {}
        }
    }
    assert_eq!(retries, 1);
    assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
}

#[test]
fn endpoint_preflight_preserves_the_exact_override_or_rejects_it() {
    for (endpoint, expected) in [
        (
            "http://127.0.0.1:1234/responses",
            "ws://127.0.0.1:1234/responses",
        ),
        (
            "https://example.test/backend-api/codex/responses",
            "wss://example.test/backend-api/codex/responses",
        ),
        (
            "https://example.test/nested/responses?a=1",
            "wss://example.test/nested/responses?a=1",
        ),
    ] {
        let provider = endpoint_provider(endpoint).unwrap();
        assert_eq!(
            provider
                .websocket_url_for_path("/responses")
                .unwrap()
                .as_str(),
            expected
        );
    }
    for endpoint in [
        "https://example.test/unknown-route",
        "https://example.test/responses#fragment",
        "https://example.test/responses?a=1&a=2",
    ] {
        assert!(
            endpoint_provider(endpoint).is_err(),
            "cannot silently rewrite endpoint {endpoint}"
        );
    }
    // The SDK stores queries in a HashMap. Rejecting unsupported ordering or
    // encoding is safe; accepting and silently changing either is not.
    for (endpoint, expected) in [
        (
            "https://example.test/nested/responses?a=1&b=2",
            "wss://example.test/nested/responses?a=1&b=2",
        ),
        (
            "https://example.test/responses?q=a%2Fb",
            "wss://example.test/responses?q=a%2Fb",
        ),
    ] {
        if let Ok(provider) = endpoint_provider(endpoint) {
            assert_eq!(
                provider
                    .websocket_url_for_path("/responses")
                    .unwrap()
                    .as_str(),
                expected
            );
        }
    }
}

#[test]
fn automatic_handshake_handoff_does_not_bypass_tls_auth_or_network_policy_failures() {
    use codex_client::{NetworkPolicyDenied, TransportError};
    for status in [
        200, 301, 400, 401, 403, 404, 405, 407, 408, 426, 429, 500, 501, 502, 503, 507, 599,
    ] {
        let error = ApiError::Transport(TransportError::Http {
            status: reqwest::StatusCode::from_u16(status).unwrap(),
            url: None,
            headers: None,
            body: Some("fixture handshake rejection".into()),
            retry_after: None,
        });
        assert_eq!(
            handshake_fallback(&error),
            matches!(status, 400 | 404 | 405 | 426 | 501),
            "status {status}"
        );
    }
    assert!(handshake_fallback(&ApiError::Transport(
        TransportError::Timeout
    )));
    for error in [
        ApiError::Transport(TransportError::Network(
            "certificate verification failed".into(),
        )),
        ApiError::Transport(TransportError::Network("connection reset by peer".into())),
        ApiError::Transport(TransportError::Connection(codex_client::HttpError::Timeout)),
        ApiError::Transport(TransportError::Build("TLS configuration failed".into())),
        ApiError::Transport(TransportError::Policy(NetworkPolicyDenied::Unavailable)),
        ApiError::Transport(TransportError::Policy(NetworkPolicyDenied::Destination)),
        ApiError::Transport(TransportError::Policy(NetworkPolicyDenied::Revoked)),
        ApiError::Transport(TransportError::Policy(
            NetworkPolicyDenied::UnsupportedTransport,
        )),
        ApiError::Stream("untyped connection failure".into()),
        ApiError::Api {
            status: reqwest::StatusCode::UNAUTHORIZED,
            message: "refused".into(),
        },
    ] {
        assert!(!handshake_fallback(&error), "{error}");
    }
}

#[tokio::test]
async fn transport_default_is_auto_and_explicit_http_remains_a_post() {
    assert_eq!(crate::TransportMode::default(), crate::TransportMode::Auto);
    assert_eq!(crate::Codex::new().transport(), crate::TransportMode::Auto);
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Http,
    )
    .await;
    send(&codex, request(Some("http"), MODEL, &[]))
        .await
        .unwrap();
    let capture = fixture.next().await;
    assert_eq!(capture.method, "POST");
    assert_eq!(capture.path, "/responses");
    assert_eq!(
        capture.body.unwrap()["instructions"],
        "fixture system instructions"
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn websocket_and_auto_upgrade_with_auth_and_preserve_the_full_request() {
    let dir = tempfile::TempDir::new().unwrap();
    for transport in [crate::TransportMode::Websocket, crate::TransportMode::Auto] {
        let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), transport).await;
        let history = [Item::user("full prior user input")];
        let tools = [ToolSpec {
            name: "demo.echo".into(),
            description: "echo".into(),
            parameters: json!({"type":"object"}),
        }];
        let mut req = request(Some("conversation"), MODEL, &history);
        req.tools = &tools;
        req.output = OutputOptions {
            tool_choice: ToolChoice::None,
            json_schema: Some(JsonSchema {
                name: "answer".into(),
                schema: json!({"type":"object","properties":{"answer":{"type":"string"}},"required":["answer"],"additionalProperties":false}),
            }),
        };
        send(&codex, req).await.unwrap();
        let handshake = fixture.next().await;
        assert_eq!(handshake.method, "GET");
        assert_eq!(handshake.path, "/responses");
        for (name, expected) in [
            ("authorization", "Bearer fixture-token"),
            ("chatgpt-account-id", "fixture-account"),
            ("originator", "codex_cli_rs"),
            ("session-id", "conversation"),
            ("openai-beta", "responses_websockets=2026-02-06"),
        ] {
            assert_eq!(
                handshake.headers.get(name).unwrap().to_str().unwrap(),
                expected,
                "{name}"
            );
        }
        let create = fixture.next().await;
        let body = assert_create(&create);
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["input"][0]["role"], "developer");
        assert_eq!(
            body["input"][0]["content"][0]["text"],
            "fixture system instructions"
        );
        assert_eq!(
            body["input"][1]["content"][0]["text"],
            "full prior user input"
        );
        assert_eq!(body["tools"][0]["name"], wire::wire_tool_name("demo.echo"));
        assert_eq!(body["tools"][0]["parameters"], tools[0].parameters);
        assert_eq!(body["tool_choice"], "none");
        assert_eq!(body["reasoning"], json!({"effort":"low","summary":"auto"}));
        assert_eq!(body["text"]["format"]["type"], "json_schema");
        assert_eq!(body["text"]["format"]["name"], "answer");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["prompt_cache_key"], "conversation");
        assert_eq!(body["store"], false);
        assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn whitespace_heavy_send_arguments_and_reply_survive_sdk_websocket_fragments() {
    let dir = tempfile::TempDir::new().unwrap();
    let (text, args, source) = crate::upstream::tests::whitespace_note_and_reply();
    let received_done = source
        .iter()
        .find(|event| {
            event["type"] == "response.output_item.done" && event["item"]["type"] == "function_call"
        })
        .unwrap()["item"]["arguments"]
        .as_str()
        .unwrap();
    let wire = source
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>();
    let mut fixture = Fixture::new(Behavior::FragmentedResponse, vec![wire]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let tools = [ToolSpec {
        name: "agents".into(),
        description: "Send a note".into(),
        parameters: json!({"type":"object","properties":{"action":{"type":"string"},
            "to":{"type":"string"},"message":{"type":"string"}},"required":["action","to","message"]}),
    }];
    let mut req = request(Some("spacing"), MODEL, &[]);
    req.tools = &tools;
    let (tx, mut rx) = event::channel();
    let response = tokio::time::timeout(WAIT, codex.stream(req, &tx))
        .await
        .unwrap()
        .unwrap();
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
        "SDK WS changed the received arguments"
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
    assert!(matches!(&response.items[1], Item::Message { text: actual, .. } if actual == &text));
    let mut displayed = String::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::TextDelta(delta) = event {
            displayed.push_str(&delta);
        }
    }
    assert_eq!(displayed, text);
    assert_eq!(fixture.next().await.method, "GET");
    let create = fixture.next().await;
    let captured = assert_create(&create);
    assert_eq!(captured["model"], MODEL);
    assert_eq!(captured["input"][0]["role"], "developer");
    assert_eq!(
        captured["input"][0]["content"][0]["text"],
        "fixture system instructions"
    );
    assert_eq!(captured["tools"][0]["name"], "agents");
    assert!(captured.get("text").is_none());
    let replay_request =
        wire::request_body(&request(Some("spacing"), MODEL, &response.items), "low");
    let replay = prepare(&replay_request).unwrap();
    let encoded = serde_json::to_value(&replay).unwrap();
    assert_eq!(
        encoded["input"][1]["arguments"].as_str().unwrap(),
        received_done
    );
    assert_eq!(encoded["input"][2]["content"][0]["text"], text);
}

#[tokio::test]
async fn recorded_websocket_text_tool_and_reasoning_map_without_duplicate_display() {
    let dir = tempfile::TempDir::new().unwrap();
    for source in [TEXT, TOOL, REASONING] {
        let fixture = Fixture::new(Behavior::Respond, vec![source.into()]).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Websocket,
        )
        .await;
        let (tx, mut rx) = event::channel();
        let response = tokio::time::timeout(
            WAIT,
            codex.stream(request(Some("recorded"), MODEL, &[]), &tx),
        )
        .await
        .unwrap()
        .unwrap();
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
        let text = |rx: &mut bruh_core::event::EventRx| {
            let mut text = (String::new(), String::new());
            while let Ok(event) = rx.try_recv() {
                match event {
                    Event::TextDelta(delta) => text.0.push_str(&delta),
                    Event::ReasoningDelta(delta) => text.1.push_str(&delta),
                    _ => {}
                }
            }
            text
        };
        assert_eq!(text(&mut rx), text(&mut native_rx));
    }
}

#[tokio::test]
async fn auto_falls_back_only_for_an_unsubmitted_upgrade_failure() {
    let dir = tempfile::TempDir::new().unwrap();
    for transport in [crate::TransportMode::Auto, crate::TransportMode::Websocket] {
        let mut fixture = Fixture::new(Behavior::RejectUpgrade, vec![]).await;
        let codex = client(&fixture, &dir.path().join("auth.json"), transport).await;
        let result = send(&codex, request(Some("fallback"), MODEL, &[])).await;
        assert_eq!(result.is_ok(), transport == crate::TransportMode::Auto);
        assert_eq!(fixture.next().await.method, "GET");
        if transport == crate::TransportMode::Auto {
            assert_eq!(fixture.next().await.method, "POST");
        }
        assert_eq!(
            fixture.posts.load(Ordering::SeqCst),
            usize::from(transport == crate::TransportMode::Auto)
        );
    }
}

#[tokio::test]
async fn unrepresentable_native_history_preflights_before_any_websocket_connection() {
    let dir = tempfile::TempDir::new().unwrap();
    for raw in [
        json!({"type":"message","id":"msg_native","role":"assistant","status":"completed",
            "future_native_field":{"must":"survive"},"content":[{"type":"output_text","text":"prior answer"}]}),
        json!({"type":"message","id":"msg_native","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"prior answer","future_part_field":{"must":"survive"}}]}),
    ] {
        for transport in [crate::TransportMode::Auto, crate::TransportMode::Websocket] {
            let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
            let codex = client(&fixture, &dir.path().join("auth.json"), transport).await;
            let history = [Item::Message {
                role: bruh_core::item::Role::Assistant,
                text: "prior answer".into(),
                origin: None,
                opaque: Some(Opaque::new(wire::PROVIDER, MODEL, raw.clone())),
            }];
            let result = send(&codex, request(Some("preflight"), MODEL, &history)).await;
            if transport == crate::TransportMode::Auto {
                result.unwrap();
                let post = fixture.next().await;
                assert_eq!(
                    post.method, "POST",
                    "Auto must choose HTTP before attempting an upgrade"
                );
                assert_eq!(post.body.unwrap()["input"][0], raw);
            } else {
                assert!(
                    result.is_err(),
                    "explicit WebSocket cannot silently lose native metadata"
                );
                assert_eq!(fixture.connections.load(Ordering::SeqCst), 0);
            }
        }
    }
}

#[tokio::test]
async fn known_sampled_annotations_and_logprobs_are_preserved_on_websocket_history() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let part = json!({"type":"output_text","text":"sampled prior answer",
        "annotations":[{"type":"url_citation","url":"https://example.test","title":"example"}],
        "logprobs":[{"token":"sampled","logprob":-0.25,"bytes":[115,97]}]});
    let raw = json!({"type":"message","id":"msg_sampled","role":"assistant","status":"completed",
        "phase":"final_answer","content":[part.clone()]});
    let history = [Item::Message {
        role: bruh_core::item::Role::Assistant,
        text: "sampled prior answer".into(),
        origin: None,
        opaque: Some(Opaque::new(wire::PROVIDER, MODEL, raw)),
    }];
    send(&codex, request(Some("sampled"), MODEL, &history))
        .await
        .unwrap();
    assert_eq!(fixture.next().await.method, "GET");
    assert_eq!(
        assert_create(&fixture.next().await)["input"][1]["content"][0],
        part
    );
    assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ordinary_recorded_native_history_passes_typed_preflight_for_reuse() {
    let dir = tempfile::TempDir::new().unwrap();
    for source in [TEXT, TOOL, REASONING] {
        let mut fixture = Fixture::new(Behavior::Respond, vec![source.into()]).await;
        let codex = client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Websocket,
        )
        .await;
        let response = send(&codex, request(Some("roundtrip"), MODEL, &[]))
            .await
            .unwrap();
        let handshake = fixture.next().await;
        assert_create(&fixture.next().await);
        send(&codex, request(Some("roundtrip"), MODEL, &response.items))
            .await
            .unwrap();
        let reused = fixture.next().await;
        assert_eq!(reused.connection, handshake.connection);
        let body = assert_create(&reused);
        assert_eq!(
            body["input"].as_array().unwrap().len(),
            response.items.len() + 1
        );
        assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn unauthorized_after_submission_marks_login_refused_without_resending_or_fallback() {
    let dir = tempfile::TempDir::new().unwrap();
    let frame = json!({"type":"error","status":401,"error":{"code":"token_revoked","message":"fixture token revoked"}});
    let mut fixture = Fixture::new(Behavior::Respond, vec![format!("data: {frame}\n\n")]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Auto,
    )
    .await;
    codex.ready().unwrap();
    let error = send(&codex, request(Some("refused"), MODEL, &[]))
        .await
        .err()
        .expect("submitted 401 must fail");
    assert!(
        error.downcast_ref::<crate::auth::Refused>().is_some(),
        "{error:#}"
    );
    assert!(codex.ready().is_err());
    assert!(!codex.is_retryable(&error));
    assert_eq!(fixture.next().await.method, "GET");
    assert_create(&fixture.next().await);
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
    assert!(codex.websockets.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn auto_never_falls_back_after_a_create_frame_was_submitted() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::CloseSubmitted, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Auto,
    )
    .await;
    assert!(
        send(&codex, request(Some("submitted"), MODEL, &[]))
            .await
            .is_err()
    );
    assert_eq!(fixture.next().await.method, "GET");
    assert_create(&fixture.next().await);
    assert_eq!(
        fixture.posts.load(Ordering::SeqCst),
        0,
        "no visible delta does not make a submitted request safe to replay"
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_clean_conversation_reuses_one_socket_but_resends_full_history() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let first = send(&codex, request(Some("warm"), MODEL, &[]))
        .await
        .unwrap();
    let handshake = fixture.next().await;
    let first_create = fixture.next().await;
    assert_create(&first_create);
    let mut history = vec![Item::user("first user prompt")];
    history.extend(first.items);
    history.push(Item::user("second user prompt"));
    send(&codex, request(Some("warm"), MODEL, &history))
        .await
        .unwrap();
    let second_create = fixture.next().await;
    let second = assert_create(&second_create);
    assert_eq!(second_create.connection, handshake.connection);
    assert_eq!(first_create.connection, handshake.connection);
    assert_eq!(second["input"].as_array().unwrap().len(), history.len() + 1);
    assert_eq!(
        second["input"][1]["content"][0]["text"],
        "first user prompt"
    );
    assert_eq!(
        second["input"][3]["content"][0]["text"],
        "second user prompt"
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
}

fn with_turn_state(state: &str) -> String {
    let metadata = json!({"type": "response.metadata", "headers": {(TURN_STATE_HEADER): state}});
    format!("data: {metadata}\n\n{TEXT}")
}

#[tokio::test]
async fn turn_state_is_captured_at_upgrade_and_in_streams_on_reused_sockets() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(
        Behavior::TurnStateUpgrade("upgrade-state"),
        vec![
            with_turn_state("ignored-state"),
            TEXT.into(),
            with_turn_state("next-turn-state"),
        ],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let req = || request(Some("turn-state"), MODEL, &[]);

    Turn::default()
        .scope(async {
            send(&codex, req()).await.unwrap();
            send(&codex, req()).await.unwrap();
        })
        .await;
    let handshake = fixture.next().await;
    assert_eq!(handshake.method, "GET");
    assert!(!handshake.headers.contains_key(TURN_STATE_HEADER));
    for _ in 0..2 {
        let create = fixture.next().await;
        assert_eq!(create.connection, handshake.connection);
        assert_eq!(
            assert_create(&create)["client_metadata"],
            json!({"session_id": "turn-state", (TURN_STATE_HEADER): "upgrade-state"})
        );
    }

    Turn::default()
        .scope(async {
            send(&codex, req()).await.unwrap();
            send(&codex, req()).await.unwrap();
        })
        .await;
    let first = fixture.next().await;
    assert_eq!(first.connection, handshake.connection);
    assert_eq!(
        assert_create(&first)["client_metadata"],
        json!({"session_id": "turn-state"})
    );
    let second = fixture.next().await;
    assert_eq!(second.connection, handshake.connection);
    assert_eq!(
        assert_create(&second)["client_metadata"],
        json!({"session_id": "turn-state", (TURN_STATE_HEADER): "next-turn-state"})
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn account_change_in_the_same_turn_discards_the_old_socket_and_state() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("auth.json");
    let mut fixture = Fixture::new(
        Behavior::TurnStateUpgrade("old-account-state"),
        vec![TEXT.into(), with_turn_state("new-account-state")],
    )
    .await;
    let codex = client(&fixture, &path, crate::TransportMode::Websocket).await;
    let req = || request(Some("turn-state"), MODEL, &[]);

    Turn::default()
        .scope(async {
            send(&codex, req()).await.unwrap();
            std::fs::write(
                &path,
                json!({"tokens":{"access_token":"fixture-token","account_id":"different-account"}})
                    .to_string(),
            )
            .unwrap();
            send(&codex, req()).await.unwrap();
            send(&codex, req()).await.unwrap();
        })
        .await;

    let old_handshake = fixture.next().await;
    assert_eq!(
        old_handshake.headers["chatgpt-account-id"],
        "fixture-account"
    );
    let old_create = fixture.next().await;
    assert_eq!(old_create.connection, old_handshake.connection);
    assert_eq!(
        assert_create(&old_create)["client_metadata"][TURN_STATE_HEADER],
        "old-account-state"
    );

    let handshake = fixture.next().await;
    assert_eq!(handshake.method, "GET");
    assert_ne!(handshake.connection, old_handshake.connection);
    assert_eq!(handshake.headers["chatgpt-account-id"], "different-account");
    assert!(!handshake.headers.contains_key(TURN_STATE_HEADER));
    let first = fixture.next().await;
    assert_eq!(first.connection, handshake.connection);
    assert_eq!(
        assert_create(&first)["client_metadata"],
        json!({"session_id": "turn-state"})
    );
    let second = fixture.next().await;
    assert_eq!(second.connection, handshake.connection);
    assert_eq!(
        assert_create(&second)["client_metadata"][TURN_STATE_HEADER],
        "new-account-state"
    );
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn warm_connections_are_isolated_by_conversation_model_and_credentials() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("auth.json");
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(&fixture, &path, crate::TransportMode::Websocket).await;
    for (conversation, model, token) in [
        ("one", MODEL, "fixture-token"),
        ("two", MODEL, "fixture-token"),
        ("two", "different-model", "fixture-token"),
        ("two", "different-model", "new-token"),
    ] {
        save_login(&path, token);
        send(&codex, request(Some(conversation), model, &[]))
            .await
            .unwrap();
        let handshake = fixture.next().await;
        assert_eq!(handshake.method, "GET");
        assert_eq!(handshake.headers["session-id"], conversation);
        assert_eq!(
            handshake.headers["authorization"],
            format!("Bearer {token}")
        );
        assert_eq!(assert_create(&fixture.next().await)["model"], model);
    }
    std::fs::write(
        &path,
        json!({"tokens":{"access_token":"new-token","account_id":"different-account"}}).to_string(),
    )
    .unwrap();
    send(&codex, request(Some("two"), "different-model", &[]))
        .await
        .unwrap();
    let handshake = fixture.next().await;
    assert_eq!(handshake.method, "GET");
    assert_eq!(handshake.headers["chatgpt-account-id"], "different-account");
    assert_create(&fixture.next().await);
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 5);
}

#[tokio::test]
async fn calls_without_a_conversation_id_do_not_cache_a_socket() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    for _ in 0..2 {
        send(&codex, request(None, MODEL, &[])).await.unwrap();
        assert_eq!(fixture.next().await.method, "GET");
        assert_create(&fixture.next().await);
    }
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn idle_sessions_expire_and_are_not_reused_after_the_ttl() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    send(&codex, request(Some("expires"), MODEL, &[]))
        .await
        .unwrap();
    let first = fixture.next().await;
    assert_create(&fixture.next().await);
    assert_eq!(codex.websockets.0.lock().unwrap().len(), 1);
    tokio::time::pause();
    tokio::time::advance(IDLE + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(
        codex.websockets.0.lock().unwrap().is_empty(),
        "idle cache expiry must run without a new request"
    );
    tokio::time::resume();
    send(&codex, request(Some("expires"), MODEL, &[]))
        .await
        .unwrap();
    let next = fixture.next().await;
    assert_eq!(next.method, "GET");
    assert_ne!(first.connection, next.connection);
    assert_create(&fixture.next().await);
}

#[tokio::test]
async fn idle_cache_capacity_evicts_the_oldest_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    for index in 0..=CAPACITY {
        let conversation = format!("cache-{index}");
        send(&codex, request(Some(&conversation), MODEL, &[]))
            .await
            .unwrap();
        assert_eq!(fixture.next().await.method, "GET");
        assert_create(&fixture.next().await);
        assert!(codex.websockets.0.lock().unwrap().len() <= CAPACITY);
    }
    assert_eq!(codex.websockets.0.lock().unwrap().len(), CAPACITY);
    assert!(!codex.websockets.0.lock().unwrap().contains_key("cache-0"));
    send(&codex, request(Some("cache-0"), MODEL, &[]))
        .await
        .unwrap();
    assert_eq!(
        fixture.next().await.method,
        "GET",
        "evicted session needs a fresh socket"
    );
    assert_create(&fixture.next().await);
    assert_eq!(fixture.connections.load(Ordering::SeqCst), CAPACITY + 2);
}

#[tokio::test]
async fn websocket_raw_frames_keep_unknown_replay_fields_and_failed_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut source = String::new();
    let mut native = None;
    for line in TEXT.lines() {
        if let Some(payload) = line.strip_prefix("data: ") {
            let mut frame: Value = serde_json::from_str(payload).unwrap();
            if frame["type"] == "response.output_item.done" {
                frame["item"]["future_native_field"] = json!({"keep":"the original frame"});
                native = Some(frame["item"].clone());
            }
            source.push_str(&format!("data: {frame}\n\n"));
        }
    }
    let failed = json!({"type":"response.failed","response":{"id":"resp_failed","status":"failed",
        "error":{"code":"invalid_prompt","message":"fixture rejected"},
        "usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10},
            "output_tokens":20,"output_tokens_details":{"reasoning_tokens":7},"total_tokens":120}}});
    let fixture = Fixture::new(
        Behavior::Respond,
        vec![source, format!("data: {failed}\n\n")],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let response = send(&codex, request(Some("metadata"), MODEL, &[]))
        .await
        .unwrap();
    assert_eq!(response.items[0].opaque().unwrap().value, native.unwrap());
    {
        let cache = codex.websockets.0.lock().unwrap();
        let mut idle = cache["metadata"].warm.observation.state.lock().unwrap();
        assert!(idle.raw_done.is_empty());
        assert!(idle.terminal_usage.is_none());
        let dump = idle
            .websocket_dump
            .take()
            .unwrap()
            .attach(anyhow::anyhow!("idle snapshot probe"));
        assert!(
            diagnostic_error(&dump).contains("0 received messages; 0 payload bytes"),
            "successful idle sessions must not retain private response payloads"
        );
    }
    let error = send(&codex, request(Some("metadata"), MODEL, &[]))
        .await
        .err()
        .expect("failed WebSocket terminal must fail");
    let usage = error.downcast_ref::<ResponseFailure>().unwrap().usage();
    assert_eq!(
        (
            usage.input,
            usage.output,
            usage.cached_input,
            usage.cache_write,
            usage.reasoning
        ),
        (100, 20, 60, 10, 7)
    );
    assert!(!codex.is_retryable(&error));
    let diagnostic = diagnostic_error(&error);
    assert!(
        diagnostic.contains(&failed.to_string()),
        "original failed WebSocket frame must survive diagnostics"
    );
    assert!(!diagnostic.contains("fixture-token"));
    assert!(!diagnostic.contains("fixture system instructions"));
    assert!(
        codex.websockets.0.lock().unwrap().is_empty(),
        "failed sessions must not be recached"
    );
}

fn silence_terminal() -> Value {
    json!({"type":"response.completed","response":{"id":"resp_silence","status":"completed",
        "usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":60,"cache_write_tokens":10},
            "output_tokens":20,"output_tokens_details":{"reasoning_tokens":7},"total_tokens":120}}})
}

fn silence_message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text}]})
}

fn silence_reasoning() -> Value {
    json!({"type":"reasoning","id":"rs_silence","summary":[{"type":"summary_text","text":"planning"}],
        "content":[],"encrypted_content":"fixture encrypted reasoning"})
}

fn silence_source(events: &[Value]) -> String {
    events
        .iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect()
}

async fn assert_empty_websocket_classification(source: String, silent: bool) {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![source]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Auto,
    )
    .await;
    let (tx, mut rx) = event::channel();
    let error = tokio::time::timeout(
        WAIT,
        retry_policy(2).stream(&codex, request(Some("silence"), MODEL, &[]), &tx, &tx),
    )
    .await
    .unwrap()
    .err()
    .expect("empty output is an error even when it is marked silent");
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert_eq!(failure.is_silent(), silent, "{}", diagnostic_error(&error));
    assert_eq!(failure.usage().input, 100);
    assert_eq!(failure.usage().output, 20);
    assert_eq!(failure.usage().cached_input, 60);
    assert_eq!(failure.usage().cache_write, 10);
    assert_eq!(failure.usage().reasoning, 7);
    assert_eq!(fixture.next().await.method, "GET");
    assert_create(&fixture.next().await);
    assert!(fixture.captures.try_recv().is_err());
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.posts.load(Ordering::SeqCst), 0);
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(
                event,
                Event::Retry { .. } | Event::Notice { .. } | Event::Item(_)
            ),
            "{event:?}"
        );
    }
}

#[tokio::test]
async fn normal_empty_reasoning_and_whitespace_websocket_completions_are_silent() {
    for items in [
        vec![],
        vec![silence_message("")],
        vec![silence_reasoning()],
        vec![silence_reasoning(), silence_message(" \t\n")],
        vec![json!({"type":"message","role":"assistant","content":[]})],
    ] {
        let mut events: Vec<_> = items
            .iter()
            .map(|item| json!({"type":"response.output_item.done","item":item}))
            .collect();
        let mut terminal = silence_terminal();
        terminal["response"]["output"] = json!(items);
        terminal["response"]["end_turn"] = json!(true);
        events.push(terminal);
        assert_empty_websocket_classification(silence_source(&events), true).await;
    }
    let mut terminal_only = silence_terminal();
    terminal_only["response"]["output"] = json!([silence_reasoning(), silence_message("")]);
    assert_empty_websocket_classification(silence_source(&[terminal_only]), true).await;
}

#[tokio::test]
async fn recorded_empty_websocket_followup_retains_silent_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let fixture = Fixture::new(
        Behavior::Respond,
        vec![include_str!("../../../tests/fixtures/empty_followup.sse").into()],
    )
    .await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let error = send(&codex, request(Some("recorded-silence"), MODEL, &[]))
        .await
        .err()
        .unwrap();
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert!(failure.is_silent(), "{}", diagnostic_error(&error));
    assert_eq!(failure.usage().input, 41_943);
    assert_eq!(failure.usage().output, 83);
    assert_eq!(failure.usage().cached_input, 41_472);
    assert_eq!(failure.usage().reasoning, 77);
}

#[tokio::test]
async fn refused_unknown_and_malformed_websocket_items_are_never_silence() {
    let mut items = vec![
        json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"No."}]}),
        json!({"type":"message","id":"msg_refused","role":"assistant","content":[{"type":"refusal","refusal":""}]}),
        json!({"type":"future_provider_item","text":"unsupported output without an id"}),
        json!({"type":"future_provider_item","id":"future","text":"unsupported output with an id"}),
        json!({"type":"custom_tool_call","call_id":"call_custom","name":"ping","input":"{}"}),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":null}]}),
        json!({"type":"message","role":"assistant","content":[{"type":"input_image","image_url":"data:image/png;base64,AA=="}]}),
        json!({"type":"message","role":"assistant","content":[{"type":"future_part","text":"not decoded"}]}),
        json!({"type":"function_call","call_id":"call_missing","name":"ping"}),
        json!({"type":"function_call","call_id":"call_empty","name":"","arguments":"{}"}),
        json!({"type":"reasoning","summary":[{"type":"summary_text","text":null}]}),
        Value::Null,
    ];
    let mut encrypted_message = silence_message("");
    encrypted_message["encrypted_content"] = json!("possibly hidden assistant output");
    items.push(encrypted_message);
    let mut incomplete_reasoning = silence_reasoning();
    incomplete_reasoning["status"] = json!("in_progress");
    items.push(incomplete_reasoning);
    for item in items {
        assert_empty_websocket_classification(
            silence_source(&[
                json!({"type":"response.output_item.done","item":item}),
                silence_terminal(),
            ]),
            false,
        )
        .await;
    }
    assert_empty_websocket_classification(
        silence_source(&[
            json!({"type":"response.output_item.done"}),
            silence_terminal(),
        ]),
        false,
    )
    .await;
}

#[tokio::test]
async fn ignored_websocket_output_snapshots_and_deltas_are_not_silence() {
    for event in [
        json!({"type":"response.output_text.delta","delta":"visible but uncommitted"}),
        json!({"type":"response.output_text.done","text":"completed text without an item"}),
        json!({"type":"response.output_text.done","text":null}),
        json!({"type":"response.content_part.done","part":{"type":"output_text","text":"snapshot-only answer"}}),
        json!({"type":"response.content_part.added","part":{"type":"output_text","text":"early answer"}}),
        json!({"type":"response.content_part.done","part":{"type":"refusal","refusal":""}}),
        json!({"type":"response.content_part.done","part":{"type":"future_content"}}),
        json!({"type":"response.output_item.added","item":{"type":"function_call","call_id":"call_added","name":"ping","arguments":""}}),
        json!({"type":"response.refusal.delta","delta":""}),
        json!({"type":"response.refusal.done","refusal":""}),
        json!({"type":"response.future_output.done"}),
        json!({"type":"error","error":{"code":"unknown","message":"not a normal stop"}}),
    ] {
        assert_empty_websocket_classification(
            silence_source(&[
                event,
                json!({"type":"response.output_item.done","item":silence_message("")}),
                silence_terminal(),
            ]),
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn terminal_only_websocket_output_cannot_be_mistaken_for_silence() {
    for item in [
        silence_message("answer only in terminal output"),
        json!({"type":"function_call","call_id":"call_terminal","name":"ping","arguments":"{}"}),
        json!({"type":"message","role":"assistant","content":[{"type":"refusal","refusal":"No."}]}),
        json!({"type":"future_provider_item","text":"not decoded"}),
    ] {
        let mut terminal = silence_terminal();
        terminal["response"]["output"] = json!([item]);
        assert_empty_websocket_classification(silence_source(&[terminal]), false).await;
    }
}

#[tokio::test]
async fn qualified_or_incomplete_websocket_terminals_are_never_silence() {
    for (field, value) in [
        ("end_turn", json!(false)),
        ("end_turn", json!("true")),
        ("status", json!("incomplete")),
        (
            "error",
            json!({"code":"server_error","message":"contradictory completion"}),
        ),
        ("incomplete_details", json!({"reason":"max_output_tokens"})),
        ("stop_reason", json!("paused")),
        ("finish_reason", json!("length")),
        ("output", json!({"not":"an array"})),
        ("output", Value::Null),
        ("id", json!("")),
    ] {
        let mut terminal = silence_terminal();
        terminal["response"][field] = value;
        assert_empty_websocket_classification(silence_source(&[terminal]), false).await;
    }
    let mut interrupted = silence_terminal();
    interrupted["type"] = json!("response.incomplete");
    interrupted["response"]["status"] = json!("incomplete");
    interrupted["response"]["incomplete_details"] = json!({"reason":"interrupted"});
    assert_empty_websocket_classification(silence_source(&[interrupted]), false).await;
    let mut failed = silence_terminal();
    failed["type"] = json!("response.failed");
    failed["response"]["status"] = json!("failed");
    failed["response"]["error"] = json!({"code":"invalid_prompt","message":"fixture rejected"});
    assert_empty_websocket_classification(silence_source(&[failed]), false).await;
}

#[tokio::test]
async fn malformed_websocket_json_cannot_certify_a_later_empty_completion() {
    for malformed in ["{not JSON", "null", "{}"] {
        assert_empty_websocket_classification(
            format!(
                "data: {malformed}\n\n{}",
                silence_source(&[silence_terminal()])
            ),
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn unmeasured_empty_websocket_completion_is_not_silence() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut terminal = silence_terminal();
    terminal["response"]["usage"] = Value::Null;
    let fixture = Fixture::new(Behavior::Respond, vec![silence_source(&[terminal])]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let error = send(&codex, request(Some("unmeasured"), MODEL, &[]))
        .await
        .err()
        .unwrap();
    assert!(error.downcast_ref::<ResponseFailure>().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_calls_in_one_conversation_use_independent_connections() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::HoldFirst, vec![]).await;
    let codex = Arc::new(
        client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Websocket,
        )
        .await,
    );
    let (tx, mut rx) = event::channel();
    let first_client = codex.clone();
    let first = tokio::spawn(async move {
        first_client
            .stream(request(Some("concurrent"), MODEL, &[]), &tx)
            .await
    });
    let first_handshake = fixture.next().await;
    assert_create(&fixture.next().await);
    assert!(
        matches!(tokio::time::timeout(WAIT, rx.recv()).await.unwrap().unwrap(), Event::TextDelta(text) if text == "waiting")
    );
    send(&codex, request(Some("concurrent"), MODEL, &[]))
        .await
        .unwrap();
    let second_handshake = fixture.next().await;
    assert_create(&fixture.next().await);
    assert_ne!(first_handshake.connection, second_handshake.connection);
    first.abort();
    assert!(first.await.err().unwrap().is_cancelled());
    assert_eq!(fixture.connections.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_closes_the_socket_and_does_not_recache_the_incomplete_session() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::HoldFirst, vec![]).await;
    let codex = Arc::new(
        client(
            &fixture,
            &dir.path().join("auth.json"),
            crate::TransportMode::Websocket,
        )
        .await,
    );
    let (tx, mut rx) = event::channel();
    let task_client = codex.clone();
    let task = tokio::spawn(async move {
        task_client
            .stream(request(Some("cancelled"), MODEL, &[]), &tx)
            .await
    });
    let handshake = fixture.next().await;
    assert_create(&fixture.next().await);
    assert!(
        matches!(tokio::time::timeout(WAIT, rx.recv()).await.unwrap().unwrap(), Event::TextDelta(text) if text == "waiting")
    );
    task.abort();
    assert!(task.await.err().unwrap().is_cancelled());
    assert_eq!(
        tokio::time::timeout(WAIT, fixture.closed.recv())
            .await
            .expect("SDK cancellation must release the socket promptly")
            .unwrap(),
        handshake.connection
    );
    send(&codex, request(Some("cancelled"), MODEL, &[]))
        .await
        .unwrap();
    let fresh = fixture.next().await;
    assert_eq!(fresh.method, "GET");
    assert_ne!(fresh.connection, handshake.connection);
    assert_create(&fixture.next().await);
}

/// The recorded WebSocket frames, in the fixture server's `data: ` form.
fn cutoff_source() -> String {
    CUTOFF_FRAMES
        .lines()
        .map(|frame| format!("data: {frame}\n"))
        .collect()
}

#[test]
fn the_recorded_websocket_cutoff_matches_the_recorded_http_one() {
    // The service sends the same cut-off item and terminal on both transports.
    let kinds = |source: &str| -> Vec<String> {
        source
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|payload| {
                serde_json::from_str::<Value>(payload).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .filter(|kind| kind.starts_with("response.") && kind != "response.metadata")
            .collect()
    };
    let http = include_str!("../../../tests/fixtures/cutoff_tool.sse");
    assert_eq!(kinds(&cutoff_source()), kinds(http));
    let last: Value = serde_json::from_str(CUTOFF_FRAMES.lines().last().unwrap()).unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(
        last["response"]["incomplete_details"]["reason"],
        "max_output_tokens"
    );
    assert_eq!(last["response"]["usage"]["output_tokens"], 300);
}

#[tokio::test]
async fn a_recorded_websocket_output_limit_stop_is_a_measured_truncation() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![cutoff_source()]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let (tx, mut rx) = event::channel();
    let error = tokio::time::timeout(WAIT, codex.stream(request(Some("cutoff"), MODEL, &[]), &tx))
        .await
        .unwrap()
        .err()
        .expect("must fail");
    fixture.next().await;
    assert_create(&fixture.next().await);
    let failure = error
        .downcast_ref::<ResponseFailure>()
        .unwrap_or_else(|| panic!("unmeasured: {error:#}"));
    assert!(failure.is_truncated(), "{error:#}");
    assert_eq!(failure.usage().input, 164);
    assert_eq!(failure.usage().output, 300);
    assert!(
        failure.ttft().is_some(),
        "argument deltas are the first output"
    );
    assert!(
        model_error(&error).contains("max_output_tokens"),
        "{}",
        model_error(&error)
    );
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::ToolStart { .. } | Event::Item(_)));
    }
    assert!(
        codex.websockets.0.lock().unwrap().is_empty(),
        "a failed sample never returns its socket to the idle cache"
    );
}

#[tokio::test]
async fn the_agent_resamples_a_recorded_websocket_output_limit_stop_with_a_notice() {
    use bruh_core::tool::{Registry, ToolCtx};
    let dir = tempfile::TempDir::new().unwrap();
    let mut fixture = Fixture::new(Behavior::Respond, vec![cutoff_source(), TEXT.into()]).await;
    let codex = client(
        &fixture,
        &dir.path().join("auth.json"),
        crate::TransportMode::Websocket,
    )
    .await;
    let mut agent = bruh_core::agent::Agent::new(
        Arc::new(codex),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_model(MODEL)
    .with_retry_policy(retry_policy(5))
    .unwrap();
    let (tx, mut rx) = event::channel();
    tokio::time::timeout(WAIT, agent.run("write the numbers", &tx))
        .await
        .unwrap()
        .unwrap();
    let mut creates = Vec::new();
    while let Ok(capture) = self::timeout_capture(&mut fixture).await {
        if capture.method == "CREATE" {
            creates.push(capture.body.unwrap());
        }
    }
    assert_eq!(creates.len(), 2, "exactly one resample");
    let notice = crate::upstream::tests::CUTOFF_NOTICE;
    assert!(!creates[0]["input"].to_string().contains(notice));
    assert!(creates[1]["input"].to_string().contains(notice));
    assert_eq!(agent.cost().steps, 2);
    assert_eq!(agent.cost().output, 300 + 83);
    assert_eq!(agent.items().len(), 2);
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::ToolStart { .. }));
    }
    agent.ensure_ready_for_input().unwrap();
}

async fn timeout_capture(fixture: &mut Fixture) -> std::result::Result<Capture, ()> {
    match tokio::time::timeout(Duration::from_millis(200), fixture.captures.recv()).await {
        Ok(Some(capture)) => Ok(capture),
        _ => Err(()),
    }
}
