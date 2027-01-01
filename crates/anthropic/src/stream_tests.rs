use super::*;
use bruh_core::{Event, Item};
use bytes::Bytes;
use futures_util::stream;

const RECORDED: &str = include_str!("../tests/fixtures/thinking_tool_call.sse");
const OUTPUT_LIMIT: &str = include_str!("../tests/fixtures/output_limit_tool_call.sse");
const ANSWER: &str = concat!(
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_done\",\"model\":\"claude-sonnet-4-6\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"A shorter answer.\"}}\n\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

struct OutputLimitFixture {
    cutoffs: usize,
    requests: std::sync::Mutex<Vec<Vec<Item>>>,
}

#[async_trait]
impl Provider for OutputLimitFixture {
    fn name(&self) -> &str {
        "fixture"
    }

    fn default_model(&self) -> &str {
        DEFAULT_MODEL
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        let attempt = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(req.items.to_vec());
            requests.len()
        };
        let wire = if attempt == 1 && self.cutoffs > 1 {
            // Also exercise a complete SSE message whose final tool block never closed.
            Bytes::from(OUTPUT_LIMIT.replace(
                concat!(r#"data: {"type":"content_block_stop","index":2}"#, "\n\n"),
                "",
            ))
        } else if attempt <= self.cutoffs {
            Bytes::from_static(OUTPUT_LIMIT.as_bytes())
        } else {
            Bytes::from_static(ANSWER.as_bytes())
        };
        read_stream(
            wire::Accumulator::new(req.model),
            stream::iter([Ok(wire)]),
            tx,
        )
        .await
    }
}

fn output_limit_agent(cutoffs: usize) -> (bruh_core::Agent, std::sync::Arc<OutputLimitFixture>) {
    let provider = std::sync::Arc::new(OutputLimitFixture {
        cutoffs,
        requests: Default::default(),
    });
    let agent = bruh_core::Agent::new(
        provider.clone(),
        bruh_core::mock::tools(),
        bruh_core::tool::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_retry_policy(bruh_core::retry::RetryPolicy {
        max_retries: 5,
        initial_backoff_ms: 1,
        max_backoff_ms: 4,
    })
    .unwrap();
    (agent, provider)
}

#[tokio::test]
async fn output_limit_drops_both_tool_calls_and_resamples_with_a_request_only_notice() {
    let (mut agent, provider) = output_limit_agent(1);
    let (tx, mut rx) = bruh_core::event::channel();
    agent.run("Do the task", &tx).await.unwrap();

    let user = Item::user("Do the task");
    let answer = Item::assistant("A shorter answer.");
    assert_eq!(agent.items(), [user.clone(), answer.clone()]);
    assert_eq!(agent.cost().steps, 2);
    let mut retried = false;
    let mut measured_cutoff = false;
    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(event, Event::ToolStart { .. }));
        retried |= matches!(
            event,
            Event::Retry {
                attempt: 1,
                max_retries: 2,
                reset_output: true,
                ..
            }
        );
        measured_cutoff |= matches!(event, Event::Usage { usage, .. } if usage.output == 128_000 && usage.reasoning == 109_000);
    }
    assert!(retried && measured_cutoff);

    agent.run("Next task", &tx).await.unwrap();
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].as_slice(), std::slice::from_ref(&user));
    assert!(matches!(
        requests[1].as_slice(),
        [original, Item::Message { text, origin: Some(bruh_core::item::MessageOrigin::Runtime), .. }]
            if original == &user && text.contains("cut off at the output limit") && text.contains("without running any tool calls")
    ));
    assert_eq!(requests[2], [user, answer, Item::user("Next task")]);
}

#[tokio::test]
async fn repeated_output_limits_stop_after_two_retries() {
    let (mut agent, provider) = output_limit_agent(10);
    let (tx, _rx) = bruh_core::event::channel();
    let error = agent.run("Do the task", &tx).await.unwrap_err();
    assert!(format!("{error:#}").contains("the reply hit the output limit 3 times"));
    assert_eq!(agent.items(), [Item::user("Do the task")]);
    assert_eq!(agent.cost().steps, 3);
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].len(), 2);
    assert_eq!(requests[1], requests[2], "each retry carries one notice");
}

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
