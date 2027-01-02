use super::*;
use bruh_core::{Event, Item};
use bytes::Bytes;
use futures_util::stream;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

// Exercise wire fixtures through core's retry loop, not a second Codex loop.
async fn retry_interrupted<F, Fut>(attempt: F, delays: &[Duration]) -> Result<Response>
where
    F: FnMut() -> Fut + Send,
    Fut: std::future::Future<Output = Result<Response>> + Send,
{
    struct Attempts<F>(std::sync::Mutex<F>);
    #[async_trait]
    impl<F, Fut> Provider for Attempts<F>
    where
        F: FnMut() -> Fut + Send,
        Fut: std::future::Future<Output = Result<Response>> + Send,
    {
        fn name(&self) -> &str {
            "fixture"
        }
        fn default_model(&self) -> &str {
            DEFAULT_MODEL
        }
        fn is_retryable(&self, error: &anyhow::Error) -> bool {
            error
                .downcast_ref::<Interrupted>()
                .is_some_and(|error| error.retryable)
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            let future = (self.0.lock().unwrap())();
            future.await
        }
    }
    let policy = bruh_core::retry::RetryPolicy {
        max_retries: delays.len() as u32,
        initial_backoff_ms: delays
            .first()
            .copied()
            .unwrap_or_default()
            .as_millis()
            .max(1) as u64,
        max_backoff_ms: delays
            .iter()
            .map(Duration::as_millis)
            .max()
            .unwrap_or(0)
            .max(1) as u64,
    };
    let (tx, _) = bruh_core::event::channel();
    policy
        .stream(
            &Attempts(std::sync::Mutex::new(attempt)),
            Request {
                conversation_id: None,
                output: Default::default(),
                model: DEFAULT_MODEL,
                effort: None,
                system: "",
                items: &[],
                tools: &[],
            },
            &tx,
            &tx,
        )
        .await
}

#[tokio::test(start_paused = true)]
async fn unavailable_upstream_retries_three_times_through_core_then_recovers() {
    let attempts = AtomicUsize::new(0);
    let started = tokio::time::Instant::now();
    let (tx, _) = bruh_core::event::channel();
    let response = retry_interrupted(
        || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let tx = tx.clone();
            async move {
                if attempt < 3 {
                    return Err(http_failure(reqwest::StatusCode::SERVICE_UNAVAILABLE,
                        "upstream connect error or disconnect/reset before headers. delayed connect error: Connection refused"));
                }
                read_stream(wire::Accumulator::new(DEFAULT_MODEL), stream::iter([Ok(Bytes::from_static(TEXT.as_bytes()))]), &tx).await
            }
        },
        &[Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(4)],
    ).await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 4);
    let elapsed = tokio::time::Instant::now() - started;
    assert!(
        (Duration::from_millis(6300)..=Duration::from_millis(7300)).contains(&elapsed),
        "three exponential waits include ±10% jitter and the 4-second cap: {elapsed:?}"
    );
    assert!(!response.items.is_empty());
}

#[test]
fn http_errors_match_the_official_codex_5xx_only_retry_classification() {
    let codex = Codex::new();
    for status in 500..=599 {
        let error = http_failure(
            reqwest::StatusCode::from_u16(status).unwrap(),
            "upstream connection refused",
        );
        assert!(codex.is_retryable(&error));
        assert!(format!("{error:#}").contains("upstream connection refused"));
        assert!(format!("{error:#}").contains(&status.to_string()));
    }
    for status in (400..=499).chain([600, 999]) {
        let error = http_failure(
            reqwest::StatusCode::from_u16(status).unwrap(),
            "permanent error",
        );
        assert!(!codex.is_retryable(&error));
    }
}

#[tokio::test(start_paused = true)]
async fn upstream_retry_buffer_507_recovers_through_the_single_core_retry_loop() {
    let attempts = AtomicUsize::new(0);
    let (tx, mut rx) = bruh_core::event::channel();
    let started = tokio::time::Instant::now();
    let response = retry_interrupted(
        || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let tx = tx.clone();
            async move {
                if attempt == 0 {
                    return Err(http_failure(
                        reqwest::StatusCode::INSUFFICIENT_STORAGE,
                        "exceeded request buffer limit while retrying upstream",
                    ));
                }
                read_stream(
                    wire::Accumulator::new(DEFAULT_MODEL),
                    stream::iter([Ok(Bytes::from_static(TEXT.as_bytes()))]),
                    &tx,
                )
                .await
            }
        },
        &[Duration::from_millis(200)],
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert!(
        (Duration::from_millis(180)..=Duration::from_millis(200)).contains(&started.elapsed()),
        "the single wait includes ±10% jitter without exceeding its cap"
    );
    assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"));
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::TextDelta(delta) = event {
            text.push_str(&delta);
        }
    }
    assert_eq!(
        text, "seventeen",
        "retry must not duplicate displayed output"
    );
}

const TEXT: &str = include_str!("../tests/fixtures/text_reasoning.sse");
const TOOL: &str = include_str!("../tests/fixtures/tool_call.sse");
fn connection_error() -> anyhow::Error {
    anyhow::anyhow!("unexpected EOF during chunk size line")
}

#[tokio::test]
async fn completion_does_not_wait_for_a_clean_http_shutdown() {
    for source in [TEXT, TOOL] {
        let (tx, _) = bruh_core::event::channel();
        let chunks =
            stream::iter([Ok(Bytes::from_static(source.as_bytes()))]).chain(stream::pending());
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!response.items.is_empty());
        let chunks = stream::iter([
            Ok(Bytes::from_static(source.as_bytes())),
            Err(connection_error()),
        ]);
        let response = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
            .await
            .unwrap();
        assert!(!response.items.is_empty());
    }
}
#[tokio::test]
async fn complete_terminal_line_without_newline_survives_an_abrupt_http_eof() {
    let (tx, _) = bruh_core::event::channel();
    let chunks = stream::iter([
        Ok(Bytes::from(TEXT.trim_end().to_owned())),
        Err(connection_error()),
    ]);
    let response = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
        .await
        .unwrap();
    assert!(
        response
            .items
            .iter()
            .any(|i| matches!(i, Item::Message { text, .. } if text == "seventeen"))
    );
}
#[tokio::test]
async fn interruption_classification_is_independent_of_delivered_partial_data() {
    for (prefix, visible) in [
        ("data: {\"type\":\"response.created\"}\n", false),
        (
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"partial\"}\n",
            true,
        ),
        (
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking\"}\n",
            true,
        ),
    ] {
        let (tx, mut rx) = bruh_core::event::channel();
        let chunks = stream::iter([Ok(Bytes::from(prefix)), Err(connection_error())]);
        let error = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
            .await
            .err()
            .unwrap();
        assert!(error.downcast_ref::<Interrupted>().unwrap().retryable);
        if visible {
            assert!(matches!(
                rx.try_recv().unwrap(),
                Event::TextDelta(_) | Event::ReasoningDelta(_)
            ));
        } else {
            assert!(rx.try_recv().is_err());
        }
    }
}
#[tokio::test]
async fn retry_uses_fresh_state_and_returns_only_the_successful_attempt() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let (tx, mut rx) = bruh_core::event::channel();
    let response = retry_interrupted(
        || {
            let attempt = attempts.fetch_add(1, Ordering::SeqCst);
            let tx = tx.clone();
            async move {
                let chunks = if attempt == 0 {
                    vec![Err(connection_error())]
                } else {
                    vec![Ok(Bytes::from_static(TEXT.as_bytes()))]
                };
                read_stream(
                    wire::Accumulator::new(DEFAULT_MODEL),
                    stream::iter(chunks),
                    &tx,
                )
                .await
            }
        },
        &[Duration::ZERO, Duration::ZERO],
    )
    .await
    .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(response.items.len(), 1);
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let Event::TextDelta(delta) = event {
            text.push_str(&delta);
        }
    }
    assert_eq!(text, "seventeen");
}
#[tokio::test]
async fn retries_are_bounded_and_protocol_failures_are_not_retried() {
    for retryable in [true, false] {
        let attempts = AtomicUsize::new(0);
        let result = retry_interrupted(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async move {
                    Err(Interrupted::new(
                        "codex: stream interrupted",
                        connection_error(),
                        retryable,
                    )
                    .into())
                }
            },
            &[Duration::ZERO, Duration::ZERO],
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            if retryable { 3 } else { 1 }
        );
    }
    let (tx, _) = bruh_core::event::channel();
    for payload in [
        "data: not-json\n",
        // A final code; unmeasured failures without one are transient.
        "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_prompt\",\"message\":\"failed\"}}}\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"empty\"}}\n",
    ] {
        let error = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter([Ok(Bytes::from(payload))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(error.downcast_ref::<Interrupted>().is_none());
    }
}

#[tokio::test]
async fn fragmented_completion_is_accepted_but_truncated_tool_output_is_not() {
    let (tx, _) = bruh_core::event::channel();
    for source in [TEXT, TOOL] {
        let chunks = stream::iter(
            source
                .as_bytes()
                .chunks(7)
                .map(|part| Ok(Bytes::copy_from_slice(part))),
        )
        .chain(stream::pending());
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!response.items.is_empty());
    }
    let prefix = TOOL
        .split("data: {\"type\":\"response.completed\"")
        .next()
        .unwrap();
    assert!(
        prefix.len() < TOOL.len(),
        "fixture must include terminal event"
    );
    let error = read_stream(
        wire::Accumulator::new(DEFAULT_MODEL),
        stream::iter([Ok(Bytes::from(prefix))]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    assert!(error.downcast_ref::<Interrupted>().unwrap().retryable);
    let error = read_stream(
        wire::Accumulator::new(DEFAULT_MODEL),
        stream::iter([
            Ok(Bytes::from_static(b"data: not-json")),
            Err(connection_error()),
        ]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    assert!(
        error.downcast_ref::<Interrupted>().is_none(),
        "malformed JSON is not a transient interruption"
    );
}

#[tokio::test]
async fn cancellation_during_backoff_does_not_launch_another_attempt() {
    let attempts = AtomicUsize::new(0);
    let result = tokio::time::timeout(
        Duration::from_millis(20),
        retry_interrupted(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async {
                    Err(
                        Interrupted::new("codex: stream interrupted", connection_error(), true)
                            .into(),
                    )
                }
            },
            &[Duration::from_secs(60)],
        ),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn invisible_auxiliary_deltas_can_retry_with_a_fresh_accumulator() {
    for delta in [
        "response.output_text.delta",
        "response.reasoning_summary_text.delta",
    ] {
        let (tx, rx) = bruh_core::event::channel();
        drop(rx); // exactly how NativeInterceptorCx discards auxiliary output
        let attempts = AtomicUsize::new(0);
        let response = retry_interrupted(
            || {
                let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                let tx = tx.clone();
                async move {
                    let chunks = if attempt == 0 {
                        vec![
                            Ok(Bytes::from(format!(
                                "data: {{\"type\":\"{delta}\",\"output_index\":0,\"content_index\":0,\"delta\":\"discarded\"}}\n"
                            ))),
                            Err(connection_error()),
                        ]
                    } else {
                        vec![Ok(Bytes::from_static(TEXT.as_bytes()))]
                    };
                    read_stream(
                        wire::Accumulator::new(DEFAULT_MODEL),
                        stream::iter(chunks),
                        &tx,
                    )
                    .await
                }
            },
            &[Duration::ZERO, Duration::ZERO],
        )
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"));
    }
}

#[tokio::test]
async fn closing_a_receiver_does_not_change_transient_interruption_classification() {
    let (tx, mut rx) = bruh_core::event::channel();
    let mut acc = wire::Accumulator::new(DEFAULT_MODEL);
    acc.event(
        &serde_json::json!({"type":"response.output_text.delta", "output_index":0, "content_index":0, "delta":"shown"}),
        &tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Event::TextDelta(_)));
    drop(rx);
    let error = read_stream(acc, stream::iter([Err(connection_error())]), &tx)
        .await
        .err()
        .unwrap();
    assert!(error.downcast_ref::<Interrupted>().unwrap().retryable);
}

#[tokio::test(start_paused = true)]
async fn silent_and_partially_displayed_stalls_end_at_the_read_deadline() {
    for displayed in [false, true] {
        let (tx, _rx) = bruh_core::event::channel();
        let prefix = if displayed {
            "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"shown\"}\n\n"
        } else {
            "data: {\"type\":\"response.created\"}\n\n"
        };
        let chunks = stream::iter([Ok(Bytes::from(prefix))]).chain(stream::pending());
        let started = tokio::time::Instant::now();
        let error = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
            .await
            .err()
            .unwrap();
        assert_eq!(started.elapsed(), READ_IDLE_TIMEOUT);
        assert!(format!("{error:#}").contains("no response data for 300 seconds"));
        assert!(error.downcast_ref::<Interrupted>().unwrap().retryable);
    }
}

#[tokio::test(start_paused = true)]
async fn read_deadline_resets_when_data_arrives() {
    let (tx, _rx) = bruh_core::event::channel();
    let chunks = stream::iter(TEXT.lines().map(|line| Bytes::from(format!("{line}\n")))).then(
        |part| async move {
            tokio::time::sleep(Duration::from_secs(200)).await;
            Ok(part)
        },
    );
    let started = tokio::time::Instant::now();
    read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
        .await
        .unwrap();
    assert!(started.elapsed() > READ_IDLE_TIMEOUT);
}

#[tokio::test]
async fn terminal_failures_preserve_measured_usage_and_are_not_retryable() {
    for event in [
        "response.failed",
        "response.incomplete",
        "response.completed",
    ] {
        let (tx, _rx) = bruh_core::event::channel();
        let payload = serde_json::json!({
            "type":event,
            "response":{
                "id":"measured-failure",
                "error":{"message":"out of room"},
                "incomplete_details":{"reason":"max_output_tokens"},
                "usage":{"input_tokens":300, "output_tokens":42, "output_tokens_details":{"reasoning_tokens":21}}
            }
        });
        let error = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter([Ok(Bytes::from(format!("data: {payload}\n")))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(error.downcast_ref::<Interrupted>().is_none());
        assert!(error.to_string().contains("measured-failure"));
        let failure = error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .unwrap();
        assert_eq!(failure.usage().input, 300);
        assert_eq!(failure.usage().output, 42);
        assert_eq!(failure.usage().reasoning, 21);
    }
}

#[tokio::test]
async fn completed_reasoning_only_is_an_error_not_an_invisible_success() {
    let (tx, _rx) = bruh_core::event::channel();
    let chunks = stream::iter([Ok(Bytes::from_static(b"data: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"opaque\"}}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"reasoning-only\",\"usage\":{\"input_tokens\":100,\"output_tokens\":40}}}\n\n"))]);
    let error = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
        .await
        .err()
        .expect("reasoning without an answer or tool call was accepted");
    assert!(error.to_string().contains("reasoning-only"));
    assert!(error.downcast_ref::<Interrupted>().is_none());
    assert_eq!(
        error
            .downcast_ref::<bruh_core::provider::ResponseFailure>()
            .unwrap()
            .usage()
            .output,
        40
    );
}

#[tokio::test]
async fn malformed_tool_items_cannot_be_silently_dropped_from_a_successful_reply() {
    let (tx, _rx) = bruh_core::event::channel();
    for item in [
        serde_json::json!({"type":"function_call","name":"bash","arguments":"{}"}),
        serde_json::json!({"type":"function_call","call_id":"c","arguments":"{}"}),
        serde_json::json!({"type":"function_call","call_id":"c","name":"bash","arguments":null}),
    ] {
        let input = format!(
            "data: {{\"type\":\"response.output_item.done\",\"item\":{{\"type\":\"message\",\"content\":[{{\"type\":\"output_text\",\"text\":\"I will run it\"}}]}}}}\n\ndata: {{\"type\":\"response.output_item.done\",\"item\":{item}}}\n\ndata: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"broken-call\"}}}}\n\n"
        );
        let error = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter([Ok(Bytes::from(input))]),
            &tx,
        )
        .await
        .err()
        .expect("malformed call was silently lost or executed");
        assert!(error.to_string().contains("malformed function_call"));
        assert!(error.downcast_ref::<Interrupted>().is_none());
    }
}

#[tokio::test]
async fn multiline_bom_and_all_line_endings_decode_fragmented_recorded_streams() {
    for source in [TEXT, TOOL] {
        let (tx, _rx) = bruh_core::event::channel();
        let expected = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter([Ok(Bytes::from_static(source.as_bytes()))]),
            &tx,
        )
        .await
        .unwrap();
        for newline in ["\n", "\r\n", "\r"] {
            let wire = format!(
                "\u{feff}{}",
                source
                    .replace("data: {", "data: {\ndata: ")
                    .replace('\n', newline)
            );
            for width in [1, 2, 3, 7, 64, wire.len()] {
                let chunks = stream::iter(
                    wire.as_bytes()
                        .chunks(width)
                        .map(|chunk| Ok(Bytes::copy_from_slice(chunk))),
                );
                let actual = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
                    .await
                    .unwrap();
                assert_eq!(
                    actual.items, expected.items,
                    "newline {newline:?}, width {width}"
                );
                assert_eq!(actual.usage, expected.usage);
            }
        }
    }
}

#[tokio::test]
async fn terminal_success_precedes_malformed_tail_bytes_even_in_the_same_chunk() {
    for tail in [
        &b"data: not-json\n\n"[..],
        &b"data: \xff\n\n"[..],
        &b"data: {\"unterminated\":"[..],
    ] {
        let (tx, _rx) = bruh_core::event::channel();
        let mut wire = TEXT.as_bytes().to_vec();
        wire.extend_from_slice(tail);
        let chunks = stream::iter([Ok(Bytes::from(wire))]).chain(stream::pending());
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(&response.items[..], [Item::Message { text, .. }] if text == "seventeen"));
    }
}

#[tokio::test]
async fn malformed_complete_frames_are_never_classified_as_retryable() {
    for wire in [
        &b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"\xff\"}\n\n"[..],
        &b"data: {\"type\":\n\n"[..],
        &b"data: not-json\n\n"[..],
    ] {
        let (tx, _rx) = bruh_core::event::channel();
        let error = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter([Ok(Bytes::copy_from_slice(wire))]),
            &tx,
        )
        .await
        .err()
        .unwrap();
        assert!(error.downcast_ref::<Interrupted>().is_none(), "{error:#}");
        assert!(!Codex::new().is_retryable(&error));
    }
}

#[tokio::test]
async fn eof_inside_json_or_utf8_is_transient_despite_delivered_output() {
    for partial in [
        &b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"cut"[..],
        &b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"\xf0\x9f"[..],
    ] {
        for displayed in [false, true] {
            let (tx, mut rx) = bruh_core::event::channel();
            let mut wire = Vec::new();
            if displayed {
                wire.extend_from_slice(
                    b"data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"content_index\":0,\"delta\":\"shown\"}\n\n",
                );
            }
            wire.extend_from_slice(partial);
            let error = read_stream(
                wire::Accumulator::new(DEFAULT_MODEL),
                stream::iter([Ok(Bytes::from(wire))]),
                &tx,
            )
            .await
            .err()
            .unwrap();
            assert!(error.downcast_ref::<Interrupted>().unwrap().retryable);
            if displayed {
                assert!(
                    matches!(rx.try_recv().unwrap(), Event::TextDelta(text) if text == "shown")
                );
            } else {
                assert!(rx.try_recv().is_err());
            }
        }
    }
}

#[tokio::test]
async fn cancellation_of_an_active_read_drops_the_stream_immediately() {
    struct Pending(Arc<AtomicUsize>);
    impl futures_util::Stream for Pending {
        type Item = Result<Bytes>;
        fn poll_next(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Pending
        }
    }
    impl Drop for Pending {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let dropped = Arc::new(AtomicUsize::new(0));
    let (tx, _rx) = bruh_core::event::channel();
    let result = tokio::time::timeout(
        Duration::from_millis(10),
        read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            Pending(dropped.clone()),
            &tx,
        ),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}
