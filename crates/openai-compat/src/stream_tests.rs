use super::*;
use bruh_core::{Event, Item};
use bytes::Bytes;
use futures_util::stream;
use std::time::Instant;

#[tokio::test]
async fn split_utf8_and_multiline_data_decode_without_replacement() {
    let expected = "héllo 🦀 世界";
    let wire = format!(
        "data: {{\"choices\":[{{\"delta\":\ndata: {{\"content\":\"{expected}\"}}}}]}}\n\ndata: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    let raw = wire.as_bytes();
    // Split directly inside a multi-byte UTF-8 sequence (e.g. 🦀 / 世界).
    for width in [1, 2, 3, 5] {
        let (tx, mut rx) = bruh_core::event::channel();
        let chunks = stream::iter(
            raw.chunks(width)
                .map(|part| Ok(Bytes::copy_from_slice(part))),
        );
        let response = read_stream(wire::Accumulator::new("qwen", Instant::now()), chunks, &tx)
            .await
            .unwrap();
        assert!(
            matches!(&response.items[..], [Item::Message { text, .. }] if text == expected),
            "width {width}: {:?}",
            response.items
        );
        let mut streamed = String::new();
        while let Ok(ev) = rx.try_recv() {
            if let Event::TextDelta(delta) = ev {
                streamed.push_str(&delta);
            }
        }
        assert_eq!(streamed, expected);
    }
}

#[tokio::test]
async fn invalid_utf8_and_oversized_unterminated_lines_fail_instead_of_corrupting() {
    let (tx, _rx) = bruh_core::event::channel();
    let error = read_stream(
        wire::Accumulator::new("qwen", Instant::now()),
        stream::iter([Ok(Bytes::from_static(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"\xff\"}}]}\n\n",
        ))]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("invalid UTF-8"), "{error:#}");

    let huge = vec![b'x'; 8 * 1024 * 1024 + 1];
    let error = read_stream(
        wire::Accumulator::new("qwen", Instant::now()),
        stream::iter([Ok(Bytes::from(huge))]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("byte limit"), "{error:#}");
}

#[tokio::test]
async fn truncated_or_filtered_responses_fail_with_measured_usage_and_are_not_silent() {
    for reason in ["length", "content_filter"] {
        let (tx, _rx) = bruh_core::event::channel();
        let wire = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\",\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"function\":{{\"name\":\"bash\",\"arguments\":\"{{\\\"cmd\\\":\"}}}}]}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\n\
             data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":50,\"completion_tokens\":12}}}}\n\n\
             data: [DONE]\n\n"
        );
        let error = read_stream(
            wire::Accumulator::new("qwen", Instant::now()),
            stream::iter([Ok(Bytes::from(wire))]),
            &tx,
        )
        .await
        .err()
        .expect("incomplete finish_reason must fail");
        assert!(error.to_string().contains(reason), "{error:#}");
        assert!(!OpenAiCompat::new().is_retryable(&error));
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("measured usage must be preserved on ResponseFailure");
        assert!(!failure.is_silent(), "{reason} must never be silent");
        assert_eq!(failure.is_truncated(), reason == "length", "{reason}");
        assert_eq!(failure.usage().input, 50);
        assert_eq!(failure.usage().output, 12);
    }
}

#[tokio::test]
async fn incomplete_streams_preserve_measured_usage() {
    let (tx, _rx) = bruh_core::event::channel();
    const USAGE: &str = "data: {\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":5}}\n\n";
    for (payload, reason, expected) in [
        (
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n".to_owned() + USAGE,
            "stream ended before [DONE]", (13, 5),
        ),
        (
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n".to_owned() + USAGE,
            "length", (13, 5),
        ),
        (
            "data: {\"error\":{\"code\":503,\"message\":\"same-frame error\"},\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":5}}\n\n".into(),
            "same-frame error", (13, 5),
        ),
        (
            USAGE.to_owned() + "data: {\"error\":{\"code\":503,\"message\":\"sparse error\"},\"usage\":{\"completion_tokens\":6}}\n\n",
            "sparse error", (13, 6),
        ),
        (
            USAGE.to_owned() + "data: {\"error\":{\"code\":503,\"message\":\"invalid usage error\"},\"usage\":[]}\n\n",
            "invalid usage error", (13, 5),
        ),

        (
            "data: {\"error\":{\"code\":503,\"message\":\"mixed usage error\"},\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":\"unknown\"}}\n\n".into(),
            "mixed usage error", (13, 0),
        ),
        (
            "data: {\"error\":{\"code\":503,\"message\":\"detail-only error\"},\"usage\":{\"completion_tokens_details\":{\"reasoning_tokens\":2}}}\n\n".into(),
            "detail-only error", (0, 0),
        ),
        (
            "data: {\"usage\":{\"prompt_tokens_details\":{\"cached_tokens\":9}}}\n\n".into(),
            "stream ended before [DONE]", (0, 0),
        ),
    ] {
        let error = read_stream(
            wire::Accumulator::new("fixture", Instant::now()),
            stream::iter([Ok(Bytes::from(payload))]),
            &tx,
        )
        .await
        .err()
        .expect("a missing terminal marker or SSE error cannot succeed");
        let failure = error.downcast_ref::<bruh_core::provider::ResponseFailure>().unwrap();
        assert_eq!((failure.usage().input, failure.usage().output), expected);
        assert!(error.to_string().contains(reason));
        assert!(!failure.is_silent());
        assert!(!failure.is_resample());
        assert!(!is_retryable_interrupted(&error));
    }

    let error = read_stream(
        wire::Accumulator::new("fixture", Instant::now()),
        stream::iter([Ok(Bytes::from_static(b"data: {\"error\":{\"code\":503,\"message\":\"unmeasured error\"},\"usage\":[]}\n\n"))]),
        &tx,
    )
    .await
    .err()
    .expect("the error frame must fail");
    assert!(is_retryable_interrupted(&error));
    assert!(format!("{error:#}").contains("unmeasured error"));
}

#[tokio::test]
async fn missing_finish_reason_or_missing_done_is_never_promoted_to_success() {
    let (tx, _rx) = bruh_core::event::channel();
    // Clean EOF without [DONE]
    let eof_only = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n";
    let error = read_stream(
        wire::Accumulator::new("qwen", Instant::now()),
        stream::iter([Ok(Bytes::from(eof_only))]),
        &tx,
    )
    .await
    .err()
    .expect("stream without terminal event must fail");
    assert!(OpenAiCompat::new().is_retryable(&error));
    assert_eq!(
        format!("{error:#}"),
        "openai-compat: stream interrupted: stream ended before [DONE]"
    );

    // [DONE] without any finish_reason
    let done_no_reason = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n\
                          data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n\
                          data: [DONE]\n\n";
    let error = read_stream(
        wire::Accumulator::new("qwen", Instant::now()),
        stream::iter([Ok(Bytes::from(done_no_reason))]),
        &tx,
    )
    .await
    .err()
    .expect("[DONE] without finish_reason must fail");
    assert!(error.to_string().contains("finish_reason"), "{error:#}");
    let failure = error
        .downcast_ref::<bruh_core::provider::ResponseFailure>()
        .unwrap();
    assert!(!failure.is_silent());
    assert_eq!(failure.usage().input, 10);
}

#[tokio::test]
async fn done_completes_without_waiting_for_eof_or_inspecting_trailing_bytes() {
    let (tx, _rx) = bruh_core::event::channel();
    let wire: &[u8] =
        b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
                data: [DONE]\n\n\
                data: \xff\n\n";
    let chunks = stream::iter([Ok(Bytes::from_static(wire))]).chain(stream::pending());
    let response = tokio::time::timeout(
        std::time::Duration::from_millis(100),
        read_stream(wire::Accumulator::new("qwen", Instant::now()), chunks, &tx),
    )
    .await
    .expect("must not wait for peer close after [DONE]")
    .unwrap();
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "ok"));
}

#[tokio::test]
async fn empty_stop_returns_silent_response_failure_only_when_usage_is_measured() {
    for reasoning in [false, true] {
        let (tx, _rx) = bruh_core::event::channel();
        let reasoning_event = if reasoning {
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"}}]}\n\n"
        } else {
            ""
        };
        let with_usage = format!(
            "{reasoning_event}\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":40,\"completion_tokens\":5,\"completion_tokens_details\":{{\"reasoning_tokens\":5}}}}}}\n\n\
             data: [DONE]\n\n"
        );
        let error = read_stream(
            wire::Accumulator::new("qwen", Instant::now()),
            stream::iter([Ok(Bytes::from(with_usage))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(!OpenAiCompat::new().is_retryable(&error));
        if reasoning {
            assert!(error.to_string().contains("after reasoning"), "{error}");
        } else {
            assert!(!error.to_string().contains("after reasoning"), "{error}");
        }
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("measured empty stop must return ResponseFailure");
        assert!(failure.is_silent());
        assert_eq!(failure.usage().input, 40);
        assert_eq!(failure.usage().output, 5);
        assert_eq!(failure.usage().reasoning, 5);

        // Unmeasured empty stop must NOT return ResponseFailure
        let without_usage = format!(
            "{reasoning_event}\
             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
             data: [DONE]\n\n"
        );
        let error = read_stream(
            wire::Accumulator::new("qwen", Instant::now()),
            stream::iter([Ok(Bytes::from(without_usage))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(
            error
                .downcast_ref::<bruh_core::provider::ResponseFailure>()
                .is_none()
        );
    }

    // finish_reason: "tool_calls" with no tools is never silent
    let (tx, _rx) = bruh_core::event::channel();
    let empty_tool_calls = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n\
                            data: {\"choices\":[],\"usage\":{\"prompt_tokens\":15,\"completion_tokens\":2}}\n\n\
                            data: [DONE]\n\n";
    let error = read_stream(
        wire::Accumulator::new("qwen", Instant::now()),
        stream::iter([Ok(Bytes::from(empty_tool_calls))]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    let failure = error
        .downcast_ref::<bruh_core::provider::ResponseFailure>()
        .unwrap();
    assert!(!failure.is_silent());
}

#[tokio::test(start_paused = true)]
async fn silent_and_partially_displayed_stalls_end_at_the_read_deadline() {
    for displayed in [false, true] {
        let (tx, _rx) = bruh_core::event::channel();
        let prefix = if displayed {
            "data: {\"choices\":[{\"delta\":{\"content\":\"shown\"}}]}\n\n"
        } else {
            ": keepalive\n\n"
        };
        let chunks = stream::iter([Ok(Bytes::from(prefix))]).chain(stream::pending());
        let started = tokio::time::Instant::now();
        let error = read_stream(wire::Accumulator::new("qwen", Instant::now()), chunks, &tx)
            .await
            .err()
            .unwrap();
        assert_eq!(started.elapsed(), READ_IDLE_TIMEOUT);
        assert_eq!(
            format!("{error:#}"),
            "openai-compat: stream interrupted: no response data for 300 seconds"
        );
        assert!(OpenAiCompat::new().is_retryable(&error));
    }
}

#[tokio::test(start_paused = true)]
async fn read_deadline_resets_when_data_arrives() {
    let (tx, _rx) = bruh_core::event::channel();
    let events = [
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ];
    let chunks = stream::iter(events).then(|part| async move {
        tokio::time::sleep(std::time::Duration::from_secs(200)).await;
        Ok(Bytes::from_static(part.as_bytes()))
    });
    let started = tokio::time::Instant::now();
    let response = read_stream(wire::Accumulator::new("qwen", Instant::now()), chunks, &tx)
        .await
        .unwrap();
    assert!(started.elapsed() > READ_IDLE_TIMEOUT);
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "hi"));
}

#[tokio::test]
async fn catalog_timeout_and_nonblocking_concurrent_models_fetch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (first_accepted_tx, first_accepted_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        // Connection 1: accept and stall until released.
        let (mut first, _) = listener.accept().await.unwrap();
        let mut buf = [0_u8; 4096];
        let _ = first.read(&mut buf).await;
        let _ = first_accepted_tx.send(());

        // Connection 2: respond immediately with a real catalog.
        let (mut second, _) = listener.accept().await.unwrap();
        let _ = second.read(&mut buf).await;
        let body = r#"{"data":[{"id":"fast-model"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        second.write_all(response.as_bytes()).await.unwrap();
        let _ = release_first_rx.await;
    });

    let mut provider = OpenAiCompat::new()
        .with_base_url(format!("http://{addr}/v1"))
        .with_model("fallback-model");
    provider.catalog_timeout = Duration::from_millis(250);
    let provider = std::sync::Arc::new(provider);

    let first_call = {
        let provider = provider.clone();
        tokio::spawn(async move { provider.models().await })
    };
    first_accepted_rx.await.unwrap();

    // A concurrent caller must not block behind the stalled fetch on the mutex.
    let models = tokio::time::timeout(Duration::from_secs(2), provider.models())
        .await
        .expect("concurrent models() must not block behind a stalled fetch");
    assert_eq!(models, vec!["fast-model"]);

    // First stalled call must also time out cleanly and fall back to default_model.
    let first_models = first_call.await.unwrap();
    assert_eq!(first_models, vec!["fallback-model"]);
    // A failure that lost the race to a successful load is not remembered.
    assert_eq!(provider.catalog_error(), None);

    let _ = release_first_tx.send(());
    let _ = server.await;
}

#[tokio::test]
async fn transient_http_statuses_are_retryable_while_client_errors_are_not() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let statuses = [400u16, 401, 404, 408, 429, 500, 502, 503, 504];

    let server = tokio::spawn(async move {
        for status in statuses {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = "err";
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let provider = OpenAiCompat::new().with_base_url(format!("http://{addr}/v1"));
    let (tx, _rx) = bruh_core::event::channel();
    for status in statuses {
        let error = provider
            .stream(
                Request {
                    conversation_id: None,
                    model: "qwen",
                    effort: None,
                    system: "s",
                    items: &[Item::user("hi")],
                    tools: &[],
                    output: Default::default(),
                },
                &tx,
            )
            .await
            .err()
            .unwrap();
        let expected_retryable = matches!(status, 408 | 429 | 500 | 502 | 503 | 504);
        assert_eq!(
            provider.is_retryable(&error),
            expected_retryable,
            "status {status}: {error:#}"
        );
    }
    server.await.unwrap();
}

#[tokio::test]
async fn error_body_read_is_not_bounded_by_catalog_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0_u8; 4096];
        let _ = sock.read(&mut buf).await;
        let body = "delayed error detail";
        let headers = format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(headers.as_bytes()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        sock.write_all(body.as_bytes()).await.unwrap();
    });

    let mut provider = OpenAiCompat::new().with_base_url(format!("http://{addr}/v1"));
    provider.catalog_timeout = Duration::from_millis(20);
    let (tx, _rx) = bruh_core::event::channel();
    let error = provider
        .stream(
            Request {
                conversation_id: None,
                model: "qwen",
                effort: None,
                system: "s",
                items: &[Item::user("hi")],
                tools: &[],
                output: Default::default(),
            },
            &tx,
        )
        .await
        .err()
        .unwrap();
    server.await.unwrap();
    assert_eq!(
        format!("{error:#}"),
        "openai-compat: request interrupted: 500 Internal Server Error: delayed error detail"
    );
}

#[tokio::test]
async fn unreachable_connection_is_retryable() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let mut provider = OpenAiCompat::new().with_base_url(format!("http://{addr}/v1"));
    provider.http = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    let error = provider
        .stream(
            Request {
                conversation_id: None,
                model: "qwen",
                effort: None,
                system: "s",
                items: &[Item::user("hi")],
                tools: &[],
                output: Default::default(),
            },
            &tx,
        )
        .await
        .err()
        .unwrap();
    assert!(provider.is_retryable(&error), "{error:#}");
    let rendered = format!("{error:#}");
    assert!(
        rendered.starts_with("openai-compat: request interrupted: "),
        "{rendered}"
    );
    assert_eq!(
        rendered.matches("error sending request").count(),
        1,
        "{rendered}"
    );
}

/// A refused `/models` keeps the advisory default, and says why it had to.
#[tokio::test]
async fn a_refused_catalog_reports_why_until_a_load_succeeds() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for (status, body) in [
            (
                "401 Unauthorized",
                include_str!("../tests/fixtures/catalog_401.json"),
            ),
            ("200 OK", r#"{"data":[{"id":"listed","context_window":4096}]}"#),
        ] {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let provider = OpenAiCompat::new()
        .with_base_url(format!("http://{addr}/v1"))
        .with_api_key("revoked")
        .with_model("fallback-model");
    assert_eq!(provider.catalog_error(), None);
    assert_eq!(provider.models().await, ["fallback-model"]);
    assert_eq!(
        provider.catalog_error().as_deref(),
        Some(
            "openai-compat: model catalog returned 401 Unauthorized: Incorrect API key provided: \
             sk-proj-****abcd. You can find your API key at \
             https://platform.openai.com/account/api-keys.; check OPENAI_API_KEY or \
             providers.openai-compat.<name>.api_key"
        )
    );
    // Within the back-off, the window is unknown without asking again.
    assert_eq!(provider.context_window("listed").await, None);
    assert_eq!(provider.models().await, ["listed"]);
    assert_eq!(provider.catalog_error(), None);
    // A successful load lifts the back-off: the cached catalog answers, and
    // the server, which served its two replies, is not asked again.
    assert_eq!(provider.context_window("listed").await, Some(4096));
    server.await.unwrap();
}

#[tokio::test]
async fn models_endpoint_discovers_context_windows_and_explicit_setting_overrides() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = serde_json::json!({
        "data": [
            { "id": "m-window", "context_window": 131_072 },
            { "id": "m-length", "context_length": 65_536 },
            { "id": "m-max-ctx", "max_context_length": 32_768 },
            { "id": "m-max-in", "max_input_tokens": 200_000 },
            { "id": "m-vllm", "max_model_len": 40_960 },
            { "id": "m-limits-win", "limits": { "context_window": 262_144 } },
            { "id": "m-limits-in", "limits": { "max_input_tokens": 500_000 } },
            { "id": "m-zero-fallback", "context_window": 0, "context_length": 16_384 },
            { "id": "m-zero-only", "context_window": 0, "limits": { "context_window": 0 } },
            { "id": "m-none" }
        ]
    })
    .to_string();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0_u8; 4096];
        let _ = sock.read(&mut buf).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        sock.write_all(response.as_bytes()).await.unwrap();
    });

    let provider = OpenAiCompat::new().with_base_url(format!("http://{addr}/v1"));
    for (model, expected) in [
        ("m-window", Some(131_072)),
        ("m-length", Some(65_536)),
        ("m-max-ctx", Some(32_768)),
        ("m-max-in", Some(200_000)),
        ("m-vllm", Some(40_960)),
        ("m-limits-win", Some(262_144)),
        ("m-limits-in", Some(500_000)),
        ("m-zero-fallback", Some(16_384)),
        ("m-zero-only", None),
        ("m-none", None),
        ("unlisted", None),
    ] {
        assert_eq!(provider.context_window(model).await, expected, "{model}");
    }
    server.await.unwrap();

    // Explicit config overrides any /models-advertised window without hitting /models.
    let overridden = OpenAiCompat::from_settings(
        serde_json::from_value(serde_json::json!({
            "base_url": format!("http://{addr}/v1"),
            "context_window": 1_048_576
        }))
        .unwrap(),
    )
    .unwrap();
    *overridden.models.lock().await = Some(vec![ModelEntry {
        id: "m-window".into(),
        context_window: Some(131_072),
    }]);
    assert_eq!(overridden.context_window("m-window").await, Some(1_048_576));
}

#[tokio::test]
async fn failed_models_catalog_returns_none_for_unset_context_window() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = "<UnknownOperationException/>";
    let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let provider = OpenAiCompat::new().with_base_url(format!("http://{addr}/v1"));
    assert_eq!(provider.context_window("us.amazon.ergo-1.0").await, None);
    assert!(
        provider
            .catalog_error()
            .is_some_and(|err| err.contains("404 Not Found"))
    );
    // Asked before every request: a gateway without `/models` is not asked
    // again each turn. Listing the models explicitly still asks.
    assert_eq!(provider.context_window("us.amazon.ergo-1.0").await, None);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
    provider.models().await;
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Once the back-off has passed, context_window asks again.
    let mut provider = provider;
    provider.catalog_retry = Duration::ZERO;
    assert_eq!(provider.context_window("us.amazon.ergo-1.0").await, None);
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn sse_transient_provider_errors_are_retryable_only_before_measured_usage() {
    let provider = OpenAiCompat::new();
    let transient_errors = [
        r#"{"type":"server_error","message":"internal error"}"#,
        r#"{"code":"internal_server_error","message":"boom"}"#,
        r#"{"type":"rate_limit_error","message":"slow down"}"#,
        r#"{"code":"rate_limit_exceeded","message":"too many requests"}"#,
        r#"{"code":429,"message":"rate limited"}"#,
        r#"{"code":500,"message":"server error"}"#,
        r#"{"code":503,"message":"overloaded"}"#,
    ];
    for payload in transient_errors {
        let (tx, _rx) = bruh_core::event::channel();
        let wire = format!("data: {{\"error\":{payload}}}\n\n");
        let error = read_stream(
            wire::Accumulator::new("ergo", Instant::now()),
            stream::iter([Ok(Bytes::from(wire))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(provider.is_retryable(&error), "{payload}: {error:#}");
        assert!(
            error
                .downcast_ref::<bruh_core::provider::ResponseFailure>()
                .is_none(),
            "{payload}"
        );
        assert!(
            format!("{error:#}").starts_with("openai-compat: stream interrupted: "),
            "{error:#}"
        );

        // Once usage has been measured, even a transient error becomes a
        // non-retryable ResponseFailure preserving usage.
        let (tx, _rx) = bruh_core::event::channel();
        let measured_wire = format!(
            "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":20,\"completion_tokens\":5}}}}\n\n\
             data: {{\"error\":{payload}}}\n\n"
        );
        let error = read_stream(
            wire::Accumulator::new("ergo", Instant::now()),
            stream::iter([Ok(Bytes::from(measured_wire))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(
            !provider.is_retryable(&error),
            "measured {payload}: {error:#}"
        );
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .expect("measured error must preserve ResponseFailure");
        assert_eq!(failure.usage().input, 20);
        assert_eq!(failure.usage().output, 5);
    }

    let non_retryable_errors = [
        r#"{"type":"invalid_request_error","message":"bad input"}"#,
        r#"{"code":"context_length_exceeded","message":"too long"}"#,
        r#"{"code":400,"message":"bad request"}"#,
        r#"{"code":401,"message":"unauthorized"}"#,
        // Vendor codes past HTTP's range are not statuses.
        r#"{"code":600,"message":"vendor"}"#,
        r#"{"code":1301,"message":"content filtered"}"#,
        r#""unexpected error""#,
    ];
    for payload in non_retryable_errors {
        let (tx, _rx) = bruh_core::event::channel();
        let wire = format!("data: {{\"error\":{payload}}}\n\n");
        let error = read_stream(
            wire::Accumulator::new("ergo", Instant::now()),
            stream::iter([Ok(Bytes::from(wire))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(!provider.is_retryable(&error), "{payload}: {error:#}");
        assert!(
            error
                .downcast_ref::<bruh_core::provider::ResponseFailure>()
                .is_none(),
            "{payload}"
        );
    }

    // Null error field in a normal chunk must not fail the stream.
    let (tx, _rx) = bruh_core::event::channel();
    let null_err_wire = "data: {\"error\":null,\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n\
                         data: [DONE]\n\n";
    let response = read_stream(
        wire::Accumulator::new("ergo", Instant::now()),
        stream::iter([Ok(Bytes::from(null_err_wire))]),
        &tx,
    )
    .await
    .unwrap();
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "ok"));
}
