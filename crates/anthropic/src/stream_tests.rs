use super::*;
use bruh_core::{Event, Item};
use bytes::Bytes;
use futures_util::stream;

const RECORDED: &str = include_str!("../tests/fixtures/thinking_tool_call.sse");

#[tokio::test]
async fn terminal_success_precedes_same_chunk_malformed_json_and_utf8_tails() {
    for tail in [
        &b"data: not-json\n\n"[..],
        &b"data: \xff\n\n"[..],
        &b"data: {\"truncated\":"[..],
    ] {
        let (tx, _rx) = bruh_core::event::channel();
        let mut wire = RECORDED.as_bytes().to_vec();
        wire.extend_from_slice(tail);
        let chunks = stream::iter([Ok(Bytes::from(wire))]).chain(stream::pending());
        let response = tokio::time::timeout(
            Duration::from_millis(100),
            read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            response
                .items
                .iter()
                .any(|item| matches!(item, Item::ToolCall { .. }))
        );
        assert!(response.usage.input > 0);
    }
}

#[tokio::test]
async fn terminal_success_precedes_same_chunk_oversized_frame() {
    let (tx, _rx) = bruh_core::event::channel();
    let mut wire = RECORDED.as_bytes().to_vec();
    wire.extend_from_slice(b"data: ");
    wire.extend(std::iter::repeat_n(b'x', 8 * 1024 * 1024 + 1));
    let chunks = stream::iter([Ok(Bytes::from(wire))]).chain(stream::pending());
    let response = tokio::time::timeout(
        Duration::from_millis(100),
        read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!response.items.is_empty());
}

#[tokio::test]
async fn completed_stream_survives_keepalives_late_read_errors_and_clean_eof() {
    for chunks in [
        vec![Ok(Bytes::from_static(RECORDED.as_bytes()))],
        vec![
            Ok(Bytes::from_static(RECORDED.as_bytes())),
            Ok(Bytes::from_static(b": keepalive\n\n")),
        ],
        vec![
            Ok(Bytes::from_static(RECORDED.as_bytes())),
            Err(anyhow::anyhow!("synthetic late HTTP read failure")),
        ],
    ] {
        let (tx, _rx) = bruh_core::event::channel();
        let response = read_stream(
            wire::Accumulator::new(DEFAULT_MODEL),
            stream::iter(chunks),
            &tx,
        )
        .await
        .unwrap();
        assert!(!response.items.is_empty());
    }
}

#[tokio::test]
async fn fragmented_recorded_completion_and_complete_eof_tail_are_accepted() {
    let (tx, _rx) = bruh_core::event::channel();
    for width in [1, 2, 7, 64] {
        let chunks = stream::iter(
            RECORDED
                .as_bytes()
                .chunks(width)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk))),
        );
        let response = read_stream(wire::Accumulator::new(DEFAULT_MODEL), chunks, &tx)
            .await
            .unwrap();
        assert!(!response.items.is_empty());
    }
    let response = read_stream(
        wire::Accumulator::new(DEFAULT_MODEL),
        stream::iter([Ok(Bytes::from(RECORDED.trim_end().to_owned()))]),
        &tx,
    )
    .await
    .unwrap();
    assert!(!response.items.is_empty());
}

#[tokio::test]
async fn malformed_complete_frames_are_nonretryable_before_terminal_success() {
    for wire in [
        &b"data: not-json\n\n"[..],
        &b"data: \xff\n\n"[..],
        &b"data: {\"type\":\n\n"[..],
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
        assert!(error.downcast_ref::<Transient>().is_none(), "{error:#}");
    }
}

#[tokio::test]
async fn truncated_eof_json_and_utf8_retry_after_partial_output_in_core() {
    struct Truncated {
        prefix: &'static str,
        tail: &'static [u8],
        attempts: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl Provider for Truncated {
        fn name(&self) -> &str {
            "fixture"
        }
        fn default_model(&self) -> &str {
            DEFAULT_MODEL
        }
        fn is_retryable(&self, error: &anyhow::Error) -> bool {
            error.downcast_ref::<Transient>().is_some()
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            let mut wire = self.prefix.as_bytes().to_vec();
            wire.extend_from_slice(self.tail);
            read_stream(
                wire::Accumulator::new(DEFAULT_MODEL),
                stream::iter([Ok(Bytes::from(wire))]),
                tx,
            )
            .await
        }
    }
    for tail in [
        &b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"cut"[..],
        &b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"\xf0\x9f"[..],
    ] {
        for displayed in [false, true] {
            let prefix = if displayed { RECORDED.split("event: message_stop").next().unwrap() } else { "" };
            let provider = Truncated { prefix, tail, attempts: std::sync::atomic::AtomicUsize::new(0) };
            let (tx, mut rx) = bruh_core::event::channel();
            let policy = bruh_core::retry::RetryPolicy { max_retries: 1, initial_backoff_ms: 1, max_backoff_ms: 1 };
            let error = policy.stream(&provider, Request {
                conversation_id: None, model: DEFAULT_MODEL, effort: None, system: "", items: &[], tools: &[], output: Default::default(),
            }, &tx, &tx).await.err().unwrap();
            assert!(error.downcast_ref::<Transient>().is_some(), "{error:#}");
            assert_eq!(provider.attempts.load(Ordering::SeqCst), 2);
            let mut output = false;
            let mut retries = 0;
            while let Ok(event) = rx.try_recv() {
                output |= matches!(event, Event::TextDelta(_) | Event::ReasoningDelta(_));
                retries += usize::from(matches!(event, Event::Retry { .. }));
            }
            assert_eq!(output, displayed);
            assert_eq!(retries, 1);
        }
    }
}

#[tokio::test]
async fn clean_early_eof_before_message_stop_is_transient_and_retried() {
    struct EarlyEof {
        attempts: std::sync::atomic::AtomicUsize,
    }
    #[async_trait]
    impl Provider for EarlyEof {
        fn name(&self) -> &str {
            "fixture"
        }
        fn default_model(&self) -> &str {
            DEFAULT_MODEL
        }
        fn is_retryable(&self, error: &anyhow::Error) -> bool {
            error.downcast_ref::<Transient>().is_some()
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            let wire = if attempt == 0 {
                RECORDED.split("event: message_stop").next().unwrap()
            } else {
                RECORDED
            };
            read_stream(
                wire::Accumulator::new(DEFAULT_MODEL),
                stream::iter([Ok(Bytes::copy_from_slice(wire.as_bytes()))]),
                tx,
            )
            .await
        }
    }

    let (tx, _rx) = bruh_core::event::channel();
    let early = RECORDED.split("event: message_stop").next().unwrap();
    let err = read_stream(
        wire::Accumulator::new(DEFAULT_MODEL),
        stream::iter([Ok(Bytes::copy_from_slice(early.as_bytes()))]),
        &tx,
    )
    .await
    .err()
    .unwrap();
    assert!(err.downcast_ref::<Transient>().is_some(), "{err:#}");
    assert!(
        err.downcast_ref::<bruh_core::provider::ResponseFailure>()
            .is_none(),
        "{err:#}"
    );

    let provider = EarlyEof {
        attempts: std::sync::atomic::AtomicUsize::new(0),
    };
    let policy = bruh_core::retry::RetryPolicy {
        max_retries: 1,
        initial_backoff_ms: 1,
        max_backoff_ms: 1,
    };
    let response = policy
        .stream(
            &provider,
            Request {
                conversation_id: None,
                model: DEFAULT_MODEL,
                effort: None,
                system: "",
                items: &[],
                tools: &[],
                output: Default::default(),
            },
            &tx,
            &tx,
        )
        .await
        .expect("second attempt completes");
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 2);
    assert!(!response.items.is_empty());
}
