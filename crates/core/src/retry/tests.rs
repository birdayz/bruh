mod advice_tests;
mod fallback_tests;
mod tool_tests;

use super::*;
use async_trait::async_trait;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

struct Flaky {
    attempts: AtomicUsize,
    fail: usize,
    retryable: bool,
    events: Mutex<Vec<Event>>,
    measured: bool,
}
impl Flaky {
    fn new(fail: usize) -> Self {
        Self {
            attempts: AtomicUsize::new(0),
            fail,
            retryable: true,
            events: Mutex::new(vec![]),
            measured: false,
        }
    }
}
#[async_trait]
impl Provider for Flaky {
    fn name(&self) -> &str {
        "fixture"
    }
    fn default_model(&self) -> &str {
        "model"
    }
    fn is_retryable(&self, _: &anyhow::Error) -> bool {
        self.retryable
    }
    async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if attempt < self.fail {
            for event in self.events.lock().unwrap().iter().cloned() {
                let _ = tx.send(event);
            }
            if self.measured {
                return Err(anyhow::Error::new(ResponseFailure::new(
                    "measured failure",
                    crate::Usage {
                        input: 10,
                        ..Default::default()
                    },
                    None,
                ))
                .context("outer request context"));
            }
            anyhow::bail!("fixture: 503 upstream connection refused");
        }
        Ok(Response {
            items: vec![crate::Item::assistant("recovered")],
            usage: Default::default(),
            ttft: None,
        })
    }
}
fn request() -> Request<'static> {
    Request {
        conversation_id: None,
        output: Default::default(),
        model: "model",
        effort: None,
        system: "",
        items: &[],
        tools: &[],
    }
}
fn drain(rx: &mut event::EventRx) -> Vec<Event> {
    let mut events = vec![];
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}
fn retries(events: &[Event]) -> Vec<(u32, u32, Duration)> {
    events
        .iter()
        .filter_map(|event| {
            if let Event::Retry {
                attempt,
                max_retries,
                delay,
                error,
                ..
            } = event
            {
                assert!(error.contains("503"));
                Some((*attempt, *max_retries, *delay))
            } else {
                None
            }
        })
        .collect()
}
fn notices(rx: &mut event::EventRx) -> Vec<(u32, u32, Duration)> {
    retries(&drain(rx))
}
fn retry_delay(notices: &[(u32, u32, Duration)]) -> Duration {
    notices.iter().map(|notice| notice.2).sum()
}
fn assert_jitter(delay: Duration, base_ms: u64, cap_ms: u64) {
    assert!(delay >= Duration::from_millis(base_ms * 9 / 10));
    assert!(delay <= Duration::from_millis(base_ms * 11 / 10).min(Duration::from_millis(cap_ms)));
}

#[tokio::test]
async fn unsupported_output_is_rejected_before_stream_or_retry() {
    let provider = Flaky::new(3);
    let mut request = request();
    request.output.json_schema = Some(crate::provider::JsonSchema {
        name: "summary".into(),
        schema: serde_json::json!({"type":"object"}),
    });
    let (tx, mut rx) = event::channel();
    let error = RetryPolicy::default()
        .stream(&provider, request, &tx, &tx)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("does not support JSON Schema"));
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 0);
    assert!(notices(&mut rx).is_empty());
}

#[tokio::test(start_paused = true)]
async fn defaults_retry_five_times_with_jittered_exponential_backoff_and_events() {
    let provider = Flaky::new(5);
    let (tx, mut rx) = event::channel();
    let started = tokio::time::Instant::now();
    let response = RetryPolicy::default()
        .stream(&provider, request(), &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 6);
    assert_eq!(response.items, vec![crate::Item::assistant("recovered")]);
    let notices = notices(&mut rx);
    assert_eq!(notices.len(), 5);
    for (index, (attempt, max_retries, delay)) in notices.iter().enumerate() {
        assert_eq!((*attempt, *max_retries), (index as u32 + 1, 5));
        assert_jitter(*delay, 200 << index, 30000);
    }
    assert_eq!(started.elapsed(), retry_delay(&notices));
}

#[tokio::test(start_paused = true)]
async fn retry_waits_are_included_in_elapsed_and_ttft() {
    struct Timed {
        attempts: AtomicUsize,
        measured_failure: bool,
    }
    #[async_trait]
    impl Provider for Timed {
        fn name(&self) -> &str {
            "timed"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            if attempt < 2 {
                anyhow::bail!("503 upstream connection refused");
            }
            let ttft = Some(Duration::from_millis(100));
            let usage = crate::Usage {
                input: 10,
                output: 20,
                ..Default::default()
            };
            if self.measured_failure {
                return Err(
                    anyhow::Error::new(ResponseFailure::new("measured", usage, ttft))
                        .context("context"),
                );
            }
            Ok(Response {
                items: vec![crate::Item::assistant("done")],
                usage,
                ttft,
            })
        }
    }
    for measured_failure in [false, true] {
        let provider = Timed {
            attempts: AtomicUsize::new(0),
            measured_failure,
        };
        let (tx, mut rx) = event::channel();
        let started = tokio::time::Instant::now();
        let result = RetryPolicy::default()
            .stream(&provider, request(), &tx, &tx)
            .await;
        let (usage, ttft) = if measured_failure {
            let error = result.err().unwrap();
            let failure = error.downcast_ref::<ResponseFailure>().unwrap();
            (failure.usage(), failure.ttft())
        } else {
            let response = result.unwrap();
            (response.usage, response.ttft)
        };
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 3);
        let notices = notices(&mut rx);
        assert_eq!(notices.len(), 2);
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 20);
        assert_eq!(
            ttft,
            Some(retry_delay(&notices) + Duration::from_millis(500))
        );
        assert_eq!(
            started.elapsed() - ttft.unwrap(),
            Duration::from_millis(100)
        );
        // Overall throughput includes the failed attempts and retry waits too,
        // not just the 100ms following the successful attempt's first delta.
        assert_eq!(
            crate::fmt::tokens_per_second(usage.output, started.elapsed()),
            Some(20.0 / (retry_delay(&notices) + Duration::from_millis(600)).as_secs_f64())
        );
    }
}

#[tokio::test(start_paused = true)]
async fn each_stretch_of_reasoning_is_timed_from_the_output_before_it() {
    struct Thinks;
    #[async_trait]
    impl Provider for Thinks {
        fn name(&self) -> &str {
            "thinks"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(Event::ReasoningDelta("plan".into()));
            tokio::time::sleep(Duration::from_millis(900)).await;
            let _ = tx.send(Event::ReasoningDelta("more".into()));
            // Empty reasoning and the answer do not extend it.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = tx.send(Event::ReasoningDelta(String::new()));
            let _ = tx.send(Event::TextDelta("done".into()));
            // Thinking again after writing is a stretch of its own, timed from
            // the text before it.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = tx.send(Event::ReasoningDelta("again".into()));
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = tx.send(Event::ReasoningDelta(" and more".into()));
            tokio::time::sleep(Duration::from_millis(400)).await;
            Ok(Response {
                items: vec![crate::Item::assistant("done")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }
    let (tx, _rx) = event::channel();
    let (_, thinking) = RetryPolicy::default()
        .stream_observed(&Thinks, request(), &tx, &tx, || {})
        .await
        .unwrap();
    assert_eq!(
        thinking,
        [
            Stretch {
                time: Duration::from_millis(1200),
                text: "planmore".into()
            },
            Stretch {
                time: Duration::from_millis(700),
                text: "again and more".into()
            },
        ]
    );
    // No reasoning text, no thinking time.
    let (_, thinking) = RetryPolicy::default()
        .stream_observed(&Flaky::new(0), request(), &tx, &tx, || {})
        .await
        .unwrap();
    assert!(thinking.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_retried_requests_first_stretch_counts_from_its_start_and_drops_the_failed_attempts() {
    struct FailsThenThinks {
        attempts: AtomicUsize,
    }
    #[async_trait]
    impl Provider for FailsThenThinks {
        fn name(&self) -> &str {
            "fails-then-thinks"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            if attempt == 0 {
                let _ = tx.send(Event::ReasoningDelta("abandoned".into()));
                tokio::time::sleep(Duration::from_millis(100)).await;
                anyhow::bail!("503 upstream connection refused");
            }
            let _ = tx.send(Event::ReasoningDelta("kept".into()));
            Ok(Response {
                items: vec![crate::Item::assistant("done")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }
    let provider = FailsThenThinks {
        attempts: AtomicUsize::new(0),
    };
    let (tx, mut rx) = event::channel();
    let (_, thinking) = RetryPolicy::default()
        .stream_observed(&provider, request(), &tx, &tx, || {})
        .await
        .unwrap();
    let notices = notices(&mut rx);
    assert_eq!(notices.len(), 1);
    // The failed attempt (200 ms), the backoff, then this attempt's 100 ms.
    assert_eq!(
        thinking,
        [Stretch {
            time: retry_delay(&notices) + Duration::from_millis(300),
            text: "kept".into()
        }]
    );
}

#[test]
fn each_reasoning_item_takes_the_time_of_the_stretch_its_text_starts() {
    let reasoning = |text: &str| crate::Item::Reasoning {
        text: text.into(),
        opaque: None,
    };
    let stretch = |ms: u64, text: &str| Stretch {
        time: Duration::from_millis(ms),
        text: text.into(),
    };
    let items = [
        // Redacted thinking streams nothing: no time, and it takes none.
        reasoning("[Reasoning redacted]"),
        reasoning("Plan the change."),
        crate::Item::assistant("Writing."),
        // Two items with no text between them share one stretch.
        reasoning("Check tests."),
        reasoning("Then lint."),
        reasoning(""),
    ];
    let stretches = [
        stretch(1500, "Plan the change."),
        stretch(400, "Check tests.\n\nThen lint."),
    ];
    assert_eq!(
        thinking_times(&items, &stretches),
        [
            None,
            Some(Duration::from_millis(1500)),
            Some(Duration::from_millis(400)),
            None,
            None
        ]
    );
    // Nothing streamed: nothing is timed, and there are no times at all.
    assert!(thinking_times(&items[1..2], &[]).is_empty());
    // One item gathering a response's reasoning, written around a text reply,
    // covers both stretches and takes their summed time.
    let gathered = [crate::Item::Reasoning {
        text: "Plan the change.\nCheck tests.".into(),
        opaque: None,
    }];
    assert_eq!(
        thinking_times(
            &gathered,
            &[
                stretch(1500, "Plan the change."),
                stretch(400, "Check tests.")
            ]
        ),
        [Some(Duration::from_millis(1900))]
    );
    // Skipping an unmatched stretch first, and the next item matching the
    // stretch after the run.
    let items = [
        reasoning("Plan the change.\nCheck tests."),
        crate::Item::assistant("Writing."),
        reasoning("Then lint."),
    ];
    let stretches = [
        stretch(50, "Something no item kept."),
        stretch(1500, "Plan the change."),
        stretch(400, "Check tests."),
        stretch(70, "Then lint."),
    ];
    assert_eq!(
        thinking_times(&items, &stretches),
        [
            Some(Duration::from_millis(1900)),
            Some(Duration::from_millis(70))
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn caps_backoff_and_reports_the_final_failure_without_an_extra_retry() {
    let provider = Flaky::new(100);
    let (tx, mut rx) = event::channel();
    let policy = RetryPolicy {
        max_retries: 4,
        initial_backoff_ms: 10,
        max_backoff_ms: 25,
    };
    let started = tokio::time::Instant::now();
    let error = policy
        .stream(&provider, request(), &tx, &tx)
        .await
        .err()
        .unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 5);
    assert!(format!("{error:#}").contains("after 5 attempts"));
    assert!(format!("{error:#}").contains("connection refused"));
    let notices = notices(&mut rx);
    assert_eq!(notices.len(), 4);
    for ((attempt, max_retries, delay), base) in notices.iter().zip([10, 20, 25, 25]) {
        assert_eq!(*max_retries, 4);
        assert!((1..=4).contains(attempt));
        assert_jitter(*delay, base, 25);
    }
    assert_eq!(started.elapsed(), retry_delay(&notices));
}

#[tokio::test(start_paused = true)]
async fn no_retry_for_disabled_policy_permanent_or_measured_failures() {
    for (retryable, measured, max_retries) in [(true, false, 0), (false, false, 3), (true, true, 3)]
    {
        let mut provider = Flaky::new(5);
        provider.retryable = retryable;
        provider.measured = measured;
        let policy = RetryPolicy {
            max_retries,
            ..Default::default()
        };
        let (tx, mut rx) = event::channel();
        assert!(policy.stream(&provider, request(), &tx, &tx).await.is_err());
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
        assert!(notices(&mut rx).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn partial_text_and_reasoning_deltas_do_not_block_replay_or_become_response_items() {
    for event in [
        Event::TextDelta("unfinished prose".into()),
        Event::ReasoningDelta("unfinished reasoning".into()),
    ] {
        let provider = Flaky::new(2);
        provider.events.lock().unwrap().push(event);
        let (tx, mut rx) = event::channel();
        let response = RetryPolicy::default()
            .stream(&provider, request(), &tx, &tx)
            .await
            .unwrap();
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 3);
        assert_eq!(response.items, vec![crate::Item::assistant("recovered")]);
        let events = drain(&mut rx);
        assert_eq!(retries(&events).len(), 2);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::TextDelta(_) | Event::ReasoningDelta(_)))
                .count(),
            2
        );
        assert!(!events.iter().any(|event| matches!(event, Event::Item(_))));
    }
}

#[tokio::test(start_paused = true)]
async fn accepted_side_effect_events_block_even_an_incorrectly_retryable_provider_error() {
    for event in [
        Event::Item(crate::Item::assistant("visible")),
        Event::ToolStart {
            id: "call".into(),
            name: "tool".into(),
            args: "{}".into(),
            of: 1,
        },
        Event::ToolEnd {
            id: "call".into(),
            output: "done".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
        },
    ] {
        let provider = Flaky::new(4);
        provider.events.lock().unwrap().push(event);
        let (tx, mut rx) = event::channel();
        assert!(
            RetryPolicy::default()
                .stream(&provider, request(), &tx, &tx)
                .await
                .is_err()
        );
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
        assert!(notices(&mut rx).is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn context_payload_response_failure_is_terminal_even_if_its_source_is_transient() {
    struct MeasuredContext(AtomicUsize);
    #[async_trait]
    impl Provider for MeasuredContext {
        fn name(&self) -> &str {
            "measured-context"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(
                anyhow::anyhow!("503 transient source").context(ResponseFailure::new(
                    "measured context payload",
                    crate::Usage {
                        input: 13,
                        output: 7,
                        ..Default::default()
                    },
                    Some(Duration::from_millis(11)),
                )),
            )
        }
    }
    let provider = MeasuredContext(AtomicUsize::new(0));
    let (tx, mut rx) = event::channel();
    let error = RetryPolicy::default()
        .stream(&provider, request(), &tx, &tx)
        .await
        .err()
        .unwrap();
    assert_eq!(provider.0.load(Ordering::SeqCst), 1);
    assert!(notices(&mut rx).is_empty());
    let failure = error.downcast_ref::<ResponseFailure>().unwrap();
    assert_eq!(failure.usage().input, 13);
    assert_eq!(failure.usage().output, 7);
    assert_eq!(failure.ttft(), Some(Duration::from_millis(11)));
}

#[tokio::test(start_paused = true)]
async fn response_failure_in_a_standard_error_source_is_also_terminal() {
    assert_terminal_response_failure_in_a_source(false).await;
}

#[tokio::test(start_paused = true)]
async fn ttft_in_a_response_failure_source_includes_retry_wait() {
    assert_terminal_response_failure_in_a_source(true).await;
}

async fn assert_terminal_response_failure_in_a_source(retry: bool) {
    #[derive(Debug)]
    struct WrappedFailure(ResponseFailure);
    impl std::fmt::Display for WrappedFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("503 incorrectly retryable outer error")
        }
    }
    impl std::error::Error for WrappedFailure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }
    struct MeasuredSource {
        attempts: AtomicUsize,
        retry: bool,
    }
    #[async_trait]
    impl Provider for MeasuredSource {
        fn name(&self) -> &str {
            "measured-source"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            if self.attempts.fetch_add(1, Ordering::SeqCst) == 0 && self.retry {
                anyhow::bail!("503 transient source");
            }
            Err(anyhow::Error::new(WrappedFailure(ResponseFailure::new(
                "measured source payload",
                crate::Usage {
                    input: 17,
                    ..Default::default()
                },
                Some(Duration::from_millis(11)),
            ))))
        }
    }
    let provider = MeasuredSource {
        attempts: AtomicUsize::new(0),
        retry,
    };
    let (tx, mut rx) = event::channel();
    let error = RetryPolicy::default()
        .stream(&provider, request(), &tx, &tx)
        .await
        .err()
        .unwrap();
    let notices = notices(&mut rx);
    assert_eq!(
        provider.attempts.load(Ordering::SeqCst),
        1 + usize::from(retry)
    );
    assert_eq!(notices.len(), usize::from(retry));
    let wrapper = error.downcast_ref::<WrappedFailure>().unwrap();
    assert_eq!(wrapper.to_string(), "503 incorrectly retryable outer error");
    assert!(error.downcast_ref::<ResponseFailure>().is_none());
    let failure = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ResponseFailure>())
        .unwrap();
    assert_eq!(failure.usage().input, 17);
    assert_eq!(
        failure.ttft(),
        Some(Duration::from_millis(11) + retry_delay(&notices))
    );
}

#[tokio::test(start_paused = true)]
async fn provider_retry_extensions_default_to_no_advice_and_normal_stream() {
    let provider = Flaky::new(0);
    let error = anyhow::anyhow!("503 transient source");
    assert!(provider.retry_at(&error).is_none());
    assert!(provider.retry_fallback(&error).is_none());
    let (tx, mut rx) = event::channel();
    let response = provider.stream_fallback(request(), &tx).await.unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(response.items, vec![crate::Item::assistant("recovered")]);
    assert!(drain(&mut rx).is_empty());
}

#[tokio::test(start_paused = true)]
async fn empty_deltas_and_discarded_auxiliary_output_do_not_block_safe_retries() {
    for auxiliary in [false, true] {
        let provider = Flaky::new(1);
        provider
            .events
            .lock()
            .unwrap()
            .push(Event::TextDelta(if auxiliary {
                "private".into()
            } else {
                String::new()
            }));
        let (output, mut deltas) = event::channel();
        let (events, mut rx) = event::channel();
        if auxiliary {
            deltas.close();
        }
        RetryPolicy::default()
            .stream(&provider, request(), &output, &events)
            .await
            .unwrap();
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(notices(&mut rx).len(), 1);
        if auxiliary {
            assert!(deltas.try_recv().is_err());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn retry_output_reset_identity_is_pinned_at_logical_request_admission() {
    struct ClosingOutput {
        attempts: AtomicUsize,
        receiver: Mutex<Option<event::EventRx>>,
    }
    #[async_trait]
    impl Provider for ClosingOutput {
        fn name(&self) -> &str {
            "closing-output"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                self.receiver.lock().unwrap().take();
                anyhow::bail!("503 visible request receiver closed after admission");
            }
            Ok(Response {
                items: vec![crate::Item::assistant("recovered")],
                usage: Default::default(),
                ttft: None,
            })
        }
    }
    let (output, receiver) = event::channel();
    let provider = ClosingOutput {
        attempts: AtomicUsize::new(0),
        receiver: Mutex::new(Some(receiver)),
    };
    assert!(!output.is_closed());
    let (events, mut rx) = event::channel();
    RetryPolicy::default()
        .stream(&provider, request(), &output, &events)
        .await
        .unwrap();
    assert!(output.is_closed());
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 2);
    let events = drain(&mut rx);
    assert_eq!(retries(&events).len(), 1);
    assert!(events.iter().any(|event| matches!(
        event,
        Event::Retry {
            reset_output: true,
            ..
        }
    )));
}

#[tokio::test(start_paused = true)]
async fn tool_start_accepted_before_output_receiver_closes_blocks_replay() {
    struct ClosingOutput {
        attempts: AtomicUsize,
        receiver: Mutex<Option<event::EventRx>>,
    }
    #[async_trait]
    impl Provider for ClosingOutput {
        fn name(&self) -> &str {
            "closing-output"
        }
        fn default_model(&self) -> &str {
            "model"
        }
        fn is_retryable(&self, _: &anyhow::Error) -> bool {
            true
        }
        async fn stream(&self, _: Request<'_>, tx: &EventTx) -> Result<Response> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            tx.send(Event::ToolStart {
                id: "call".into(),
                name: "tool".into(),
                args: "{}".into(),
                of: 1,
            })?;
            // Return the retryable error in this same poll: core hasn't had
            // a chance to drain the accepted event onto the outer channel.
            self.receiver.lock().unwrap().take();
            anyhow::bail!("503 after accepting tool start")
        }
    }
    let (output, receiver) = event::channel();
    let provider = ClosingOutput {
        attempts: AtomicUsize::new(0),
        receiver: Mutex::new(Some(receiver)),
    };
    let (events, mut rx) = event::channel();
    let err = RetryPolicy::default()
        .stream(&provider, request(), &output, &events)
        .await
        .err()
        .expect("an accepted tool start makes the provider failure terminal");
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
    assert!(err.to_string().contains("503 after accepting tool start"));
    assert!(output.is_closed());
    assert!(retries(&drain(&mut rx)).is_empty());
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_backoff_never_starts_the_next_attempt() {
    let provider = Flaky::new(5);
    let (tx, mut rx) = event::channel();
    let policy = RetryPolicy::default();
    let result = tokio::time::timeout(
        Duration::from_millis(50),
        policy.stream(&provider, request(), &tx, &tx),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(notices(&mut rx).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn agent_applies_the_same_policy_to_main_and_auxiliary_calls() {
    for auxiliary in [false, true] {
        let provider = std::sync::Arc::new(crate::mock::Mock::new(
            serde_json::from_value(serde_json::json!({"steps":[
                {"error":"503 upstream refused", "retryable":true},
                {"error":"503 upstream refused", "retryable":true},
                {"text":"summary or answer", "usage":{"input":42,"output":7}}
            ]}))
            .unwrap(),
        ));
        let mut agent = crate::Agent::new(
            provider,
            crate::Registry::new(),
            crate::ToolCtx { cwd: ".".into() },
        )
        .with_retry_policy(RetryPolicy {
            initial_backoff_ms: 1,
            max_backoff_ms: 4,
            ..Default::default()
        })
        .unwrap()
        .with_plugin("compaction", crate::compaction::install)
        .unwrap();
        let (tx, mut rx) = event::channel();
        if auxiliary {
            agent
                .resume(vec![
                    crate::SessionRecord::Item(crate::Item::user("old question")),
                    crate::SessionRecord::Item(crate::Item::assistant("old answer")),
                    crate::SessionRecord::Item(crate::Item::user("latest question")),
                ])
                .unwrap();
            agent.compact(&tx).await.unwrap();
        } else {
            agent.run("latest question", &tx).await.unwrap();
        }
        assert_eq!(agent.cost().steps, 1);
        assert_eq!(agent.cost().context, if auxiliary { 0 } else { 42 });
        let mut retry_count = 0;
        let mut auxiliary_usage = 0;
        while let Ok(event) = rx.try_recv() {
            match event {
                Event::Retry { reset_output, .. } => {
                    assert_eq!(reset_output, !auxiliary);
                    retry_count += 1;
                }
                Event::AuxiliaryUsage { .. } => auxiliary_usage += 1,
                Event::TextDelta(_) | Event::ReasoningDelta(_) => assert!(!auxiliary),
                _ => {}
            }
        }
        assert_eq!(retry_count, 2);
        assert_eq!(auxiliary_usage, usize::from(auxiliary));
    }
}

#[test]
fn invalid_and_overflowing_configuration_is_rejected() {
    for policy in [
        RetryPolicy {
            max_retries: 101,
            ..Default::default()
        },
        RetryPolicy {
            initial_backoff_ms: 0,
            ..Default::default()
        },
        RetryPolicy {
            max_backoff_ms: 0,
            ..Default::default()
        },
        RetryPolicy {
            initial_backoff_ms: 30001,
            ..Default::default()
        },
        RetryPolicy {
            max_backoff_ms: u64::MAX,
            ..Default::default()
        },
    ] {
        assert!(policy.validate().is_err());
    }
    assert!(
        RetryPolicy {
            max_retries: 0,
            ..Default::default()
        }
        .validate()
        .is_ok()
    );
    assert!(serde_json::from_value::<RetryPolicy>(serde_json::json!({"max_retry":3})).is_err());
}
