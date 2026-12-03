use super::*;

#[derive(Debug, PartialEq)]
struct Snapshot {
    conversation_id: Option<String>,
    model: String,
    effort: Option<String>,
    system: String,
    items: Vec<crate::Item>,
    tools: Vec<(String, String, serde_json::Value)>,
    output: crate::provider::OutputOptions,
    items_address: usize,
    tools_address: usize,
}
impl From<Request<'_>> for Snapshot {
    fn from(request: Request<'_>) -> Self {
        Self {
            conversation_id: request.conversation_id.map(str::to_owned),
            model: request.model.to_owned(),
            effort: request.effort.map(str::to_owned),
            system: request.system.to_owned(),
            items: request.items.to_vec(),
            tools: request
                .tools
                .iter()
                .map(|tool| {
                    (
                        tool.name.clone(),
                        tool.description.clone(),
                        tool.parameters.clone(),
                    )
                })
                .collect(),
            output: request.output,
            items_address: request.items.as_ptr() as usize,
            tools_address: request.tools.as_ptr() as usize,
        }
    }
}

#[derive(Default)]
struct Stage {
    fail: usize,
    permanent: bool,
    measured: bool,
    measured_context: bool,
    events: Vec<Event>,
    elapsed: Duration,
    advice: Option<tokio::time::Instant>,
    later_advice: Option<tokio::time::Instant>,
}
#[derive(Debug)]
struct StageFailure {
    fallback: bool,
}
impl std::fmt::Display for StageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "503 {} connection refused",
            if self.fallback { "fallback" } else { "primary" }
        )
    }
}
impl std::error::Error for StageFailure {}

struct Staged {
    stages: [Stage; 2],
    attempts: [AtomicUsize; 2],
    classifications: [AtomicUsize; 2],
    advice_calls: [AtomicUsize; 2],
    offers: AtomicUsize,
    snapshots: Mutex<Vec<Snapshot>>,
}
impl Staged {
    fn new(primary: Stage, fallback: Stage) -> Self {
        Self {
            stages: [primary, fallback],
            attempts: std::array::from_fn(|_| AtomicUsize::new(0)),
            classifications: std::array::from_fn(|_| AtomicUsize::new(0)),
            advice_calls: std::array::from_fn(|_| AtomicUsize::new(0)),
            offers: AtomicUsize::new(0),
            snapshots: Mutex::new(vec![]),
        }
    }
    fn counts(&self) -> [usize; 2] {
        std::array::from_fn(|index| self.attempts[index].load(Ordering::SeqCst))
    }
    fn error_stage(error: &anyhow::Error) -> usize {
        usize::from(error.downcast_ref::<StageFailure>().unwrap().fallback)
    }
    async fn run(&self, index: usize, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.snapshots.lock().unwrap().push(request.into());
        let attempt = self.attempts[index].fetch_add(1, Ordering::SeqCst);
        let stage = &self.stages[index];
        if !stage.elapsed.is_zero() {
            tokio::time::sleep(stage.elapsed).await;
        }
        if attempt < stage.fail {
            for event in stage.events.iter().cloned() {
                let _ = tx.send(event);
            }
            let error = anyhow::Error::new(StageFailure {
                fallback: index == 1,
            });
            let failure = ResponseFailure::new(
                "measured stage failure",
                crate::Usage {
                    input: 19,
                    output: 3,
                    ..Default::default()
                },
                Some(Duration::from_millis(100)),
            );
            if stage.measured_context {
                return Err(error.context(failure));
            }
            if stage.measured {
                return Err(anyhow::Error::new(failure).context(error));
            }
            return Err(error);
        }
        Ok(Response {
            items: vec![crate::Item::assistant("authoritative recovered answer")],
            usage: crate::Usage {
                input: 42,
                output: 7,
                ..Default::default()
            },
            ttft: Some(Duration::from_millis(100)),
        })
    }
}
#[async_trait]
impl Provider for Staged {
    fn name(&self) -> &str {
        "staged"
    }
    fn default_model(&self) -> &str {
        "model"
    }
    fn supports_json_schema(&self) -> bool {
        true
    }
    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        let index = Self::error_stage(error);
        self.classifications[index].fetch_add(1, Ordering::SeqCst);
        !self.stages[index].permanent
    }
    fn retry_at(&self, error: &anyhow::Error) -> Option<tokio::time::Instant> {
        let index = Self::error_stage(error);
        self.advice_calls[index].fetch_add(1, Ordering::SeqCst);
        let stage = &self.stages[index];
        if self.attempts[index].load(Ordering::SeqCst) > 1 {
            stage.later_advice.or(stage.advice)
        } else {
            stage.advice
        }
    }
    fn retry_fallback(&self, _: &anyhow::Error) -> Option<&str> {
        self.offers.fetch_add(1, Ordering::SeqCst);
        Some("fixture fallback transport")
    }
    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.run(0, request, tx).await
    }
    async fn stream_fallback(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.run(1, request, tx).await
    }
}

fn policy(max_retries: u32) -> RetryPolicy {
    RetryPolicy {
        max_retries,
        initial_backoff_ms: 10,
        max_backoff_ms: 25,
    }
}
fn fallback_notices(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Notice { source, message } if source == "provider_retry" => {
                assert!(message.contains("fixture fallback transport"));
                Some(message.as_str())
            }
            _ => None,
        })
        .collect()
}
fn failing() -> Stage {
    Stage {
        fail: usize::MAX,
        ..Default::default()
    }
}

#[tokio::test(start_paused = true)]
async fn fallback_after_exhaustion_resets_budget_once_and_reuses_the_exact_request_snapshot() {
    let provider = Staged::new(
        Stage {
            events: vec![Event::TextDelta("failed partial prose".into())],
            elapsed: Duration::from_millis(200),
            ..failing()
        },
        Stage {
            fail: 2,
            events: vec![Event::ReasoningDelta("failed partial reasoning".into())],
            elapsed: Duration::from_millis(200),
            ..Default::default()
        },
    );
    let items = [crate::Item::user("pinned question")];
    let tools = [crate::provider::ToolSpec {
        name: "pinned_tool".into(),
        description: "pinned description".into(),
        parameters: serde_json::json!({"type":"object"}),
    }];
    let request = Request {
        conversation_id: Some("pinned-conversation"),
        model: "pinned-model",
        effort: Some("pinned-effort"),
        system: "pinned system",
        items: &items,
        tools: &tools,
        output: crate::provider::OutputOptions {
            tool_choice: crate::provider::ToolChoice::None,
            json_schema: Some(crate::provider::JsonSchema {
                name: "pinned_schema".into(),
                schema: serde_json::json!({"type":"object"}),
            }),
        },
    };
    let expected = Snapshot::from(request.clone());
    let (tx, mut rx) = event::channel();
    let started = tokio::time::Instant::now();
    let response = policy(2)
        .stream(&provider, request, &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.counts(), [3, 3]);
    assert_eq!(provider.offers.load(Ordering::SeqCst), 1);
    assert_eq!(
        response.items,
        vec![crate::Item::assistant("authoritative recovered answer")]
    );
    assert_eq!(response.usage.input, 42);
    assert_eq!(response.usage.output, 7);
    let events = drain(&mut rx);
    assert_eq!(fallback_notices(&events).len(), 1);
    assert!(events.iter().all(|event| match event {
        Event::Retry { reset_output, .. } => *reset_output,
        _ => true,
    }));
    let notices = retries(&events);
    assert_eq!(notices.len(), 4);
    for ((attempt, max_retries, delay), (expected_attempt, base)) in
        notices.iter().zip([(1, 10), (2, 20), (1, 10), (2, 20)])
    {
        assert_eq!((*attempt, *max_retries), (expected_attempt, 2));
        assert_jitter(*delay, base, 25);
    }
    let fallback_at = events
        .iter()
        .position(
            |event| matches!(event, Event::Notice { source, .. } if source == "provider_retry"),
        )
        .unwrap();
    assert_eq!(retries(&events[..fallback_at]).len(), 2);
    assert_eq!(retries(&events[fallback_at + 1..]).len(), 2);
    assert_eq!(
        started.elapsed(),
        retry_delay(&notices) + Duration::from_millis(1200)
    );
    assert_eq!(
        response.ttft,
        Some(retry_delay(&notices) + Duration::from_millis(1100))
    );
    assert_eq!(
        started.elapsed() - response.ttft.unwrap(),
        Duration::from_millis(100)
    );
    let snapshots = provider.snapshots.lock().unwrap();
    assert_eq!(snapshots.len(), 6);
    assert!(snapshots.iter().all(|snapshot| *snapshot == expected));
    assert!(provider.classifications[0].load(Ordering::SeqCst) > 0);
    assert!(provider.classifications[1].load(Ordering::SeqCst) > 0);
}

#[tokio::test(start_paused = true)]
async fn closed_auxiliary_output_retries_and_fallback_do_not_reset_visible_main_output() {
    let provider = Staged::new(
        Stage {
            events: vec![Event::TextDelta("private failed summary".into())],
            ..failing()
        },
        Stage {
            fail: 1,
            events: vec![Event::ReasoningDelta("private failed reasoning".into())],
            ..Default::default()
        },
    );
    let (output, mut deltas) = event::channel();
    deltas.close();
    let (events, mut rx) = event::channel();
    let response = policy(1)
        .stream(&provider, request(), &output, &events)
        .await
        .unwrap();
    assert_eq!(provider.counts(), [2, 2]);
    assert_eq!(
        response.items,
        vec![crate::Item::assistant("authoritative recovered answer")]
    );
    assert!(deltas.try_recv().is_err());
    let events = drain(&mut rx);
    assert_eq!(retries(&events).len(), 2);
    for event in &events {
        match event {
            Event::Retry { reset_output, .. } => assert!(!reset_output),
            Event::TextDelta(_) | Event::ReasoningDelta(_) | Event::Item(_) => {
                panic!("auxiliary output leaked into visible main events")
            }
            _ => {}
        }
    }
    assert!(fallback_notices(&events).is_empty());
    let auxiliary_notices = events
        .iter()
        .filter_map(|event| match event {
            Event::Notice { source, message } if source == "provider_retry_auxiliary" => {
                Some(message)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(auxiliary_notices.len(), 1);
    assert!(auxiliary_notices[0].contains("fixture fallback transport"));
}

#[tokio::test(start_paused = true)]
async fn success_within_the_normal_budget_never_consults_or_dispatches_fallback() {
    let provider = Staged::new(
        Stage {
            fail: 1,
            events: vec![Event::TextDelta("failed partial prose".into())],
            ..Default::default()
        },
        failing(),
    );
    let (tx, mut rx) = event::channel();
    let response = policy(2)
        .stream(&provider, request(), &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.counts(), [2, 0]);
    assert_eq!(provider.offers.load(Ordering::SeqCst), 0);
    assert_eq!(
        response.items,
        vec![crate::Item::assistant("authoritative recovered answer")]
    );
    let events = drain(&mut rx);
    assert_eq!(retries(&events).len(), 1);
    assert!(fallback_notices(&events).is_empty());
}

#[tokio::test(start_paused = true)]
async fn exhausted_fallback_never_offers_a_second_stage_and_counts_all_failed_attempts() {
    let provider = Staged::new(failing(), failing());
    let (tx, mut rx) = event::channel();
    let error = policy(2)
        .stream(&provider, request(), &tx, &tx)
        .await
        .err()
        .unwrap();
    assert_eq!(provider.counts(), [3, 3]);
    assert_eq!(provider.offers.load(Ordering::SeqCst), 1);
    assert!(format!("{error:#}").contains("after 6 attempts"));
    assert!(format!("{error:#}").contains("fallback connection refused"));
    let events = drain(&mut rx);
    assert_eq!(retries(&events).len(), 4);
    assert_eq!(fallback_notices(&events).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn permanent_failures_are_classified_in_each_stage_and_never_replayed() {
    for fallback_permanent in [false, true] {
        let primary = Stage {
            permanent: !fallback_permanent,
            ..failing()
        };
        let fallback = Stage {
            permanent: true,
            ..failing()
        };
        let provider = Staged::new(primary, fallback);
        let (tx, mut rx) = event::channel();
        let error = policy(2)
            .stream(&provider, request(), &tx, &tx)
            .await
            .err()
            .unwrap();
        let events = drain(&mut rx);
        if fallback_permanent {
            assert_eq!(provider.counts(), [3, 1]);
            assert_eq!(retries(&events).len(), 2);
            assert_eq!(fallback_notices(&events).len(), 1);
            assert!(format!("{error:#}").contains("after 4 attempts"));
            assert!(provider.classifications[1].load(Ordering::SeqCst) > 0);
        } else {
            assert_eq!(provider.counts(), [1, 0]);
            assert!(retries(&events).is_empty());
            assert!(fallback_notices(&events).is_empty());
            assert_eq!(provider.offers.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn disabled_replay_also_disables_fallback() {
    let provider = Staged::new(failing(), Stage::default());
    let (tx, mut rx) = event::channel();
    assert!(
        policy(0)
            .stream(&provider, request(), &tx, &tx)
            .await
            .is_err()
    );
    assert_eq!(provider.counts(), [1, 0]);
    assert_eq!(provider.offers.load(Ordering::SeqCst), 0);
    assert!(drain(&mut rx).is_empty());
}

#[tokio::test(start_paused = true)]
async fn measured_failures_block_both_normal_retries_and_fallback_in_either_stage() {
    for failed_stage in 0..2 {
        for measured_context in [false, true] {
            let measured = Stage {
                measured: !measured_context,
                measured_context,
                ..failing()
            };
            let provider = if failed_stage == 0 {
                Staged::new(measured, Stage::default())
            } else {
                Staged::new(failing(), measured)
            };
            let (tx, mut rx) = event::channel();
            let error = policy(1)
                .stream(&provider, request(), &tx, &tx)
                .await
                .err()
                .unwrap();
            assert_eq!(
                provider.counts(),
                if failed_stage == 0 { [1, 0] } else { [2, 1] }
            );
            let failure = error.downcast_ref::<ResponseFailure>().unwrap();
            assert_eq!(failure.usage().input, 19);
            assert_eq!(failure.usage().output, 3);
            let events = drain(&mut rx);
            assert_eq!(retries(&events).len(), failed_stage);
            assert_eq!(fallback_notices(&events).len(), failed_stage);
            assert_eq!(provider.offers.load(Ordering::SeqCst), failed_stage);
            assert_eq!(
                failure.ttft(),
                Some(Duration::from_millis(100) + retry_delay(&retries(&events)))
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn accepted_side_effect_events_block_retries_and_fallback_in_either_stage() {
    for failed_stage in 0..2 {
        for event in [
            Event::Item(crate::Item::assistant("committed")),
            Event::ToolStart {
                id: "call".into(),
                name: "tool".into(),
                args: "{}".into(),
                of: 1,
            },
            Event::ToolEnd {
                id: "call".into(),
                output: "committed result".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
            },
        ] {
            let side_effect = Stage {
                events: vec![event],
                ..failing()
            };
            let provider = if failed_stage == 0 {
                Staged::new(side_effect, Stage::default())
            } else {
                Staged::new(failing(), side_effect)
            };
            let (tx, mut rx) = event::channel();
            assert!(
                policy(1)
                    .stream(&provider, request(), &tx, &tx)
                    .await
                    .is_err()
            );
            assert_eq!(
                provider.counts(),
                if failed_stage == 0 { [1, 0] } else { [2, 1] }
            );
            let events = drain(&mut rx);
            assert_eq!(retries(&events).len(), failed_stage);
            assert_eq!(fallback_notices(&events).len(), failed_stage);
            assert_eq!(provider.offers.load(Ordering::SeqCst), failed_stage);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn server_advice_is_honored_in_normal_and_fallback_stages() {
    let started = tokio::time::Instant::now();
    let provider = Staged::new(
        Stage {
            elapsed: Duration::from_millis(200),
            advice: Some(started + Duration::from_millis(500)),
            ..failing()
        },
        Stage {
            fail: 1,
            elapsed: Duration::from_millis(200),
            advice: Some(started + Duration::from_millis(5000)),
            ..Default::default()
        },
    );
    let (tx, mut rx) = event::channel();
    let response = policy(1)
        .stream(&provider, request(), &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.counts(), [2, 2]);
    assert_eq!(provider.advice_calls[0].load(Ordering::SeqCst), 2);
    assert_eq!(provider.advice_calls[1].load(Ordering::SeqCst), 1);
    let events = drain(&mut rx);
    assert_eq!(
        retries(&events),
        vec![
            (1, 1, Duration::from_millis(300)),
            (1, 1, Duration::from_millis(4100)),
        ]
    );
    assert_eq!(fallback_notices(&events).len(), 1);
    assert_eq!(started.elapsed(), Duration::from_millis(5200));
    assert_eq!(response.ttft, Some(Duration::from_millis(5100)));
}

#[tokio::test(start_paused = true)]
async fn fallback_transition_honors_the_exhausted_errors_absolute_deadline_without_a_cap() {
    let started = tokio::time::Instant::now();
    let provider = Staged::new(
        Stage {
            elapsed: Duration::from_millis(200),
            advice: Some(started),
            later_advice: Some(started + Duration::from_secs(5)),
            ..failing()
        },
        Stage {
            elapsed: Duration::from_millis(200),
            ..Default::default()
        },
    );
    let (tx, mut rx) = event::channel();
    let response = policy(1)
        .stream(&provider, request(), &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.counts(), [2, 1]);
    assert_eq!(provider.advice_calls[0].load(Ordering::SeqCst), 2);
    assert_eq!(started.elapsed(), Duration::from_millis(5200));
    assert_eq!(response.ttft, Some(Duration::from_millis(5100)));
    let events = drain(&mut rx);
    assert_eq!(retries(&events), vec![(1, 1, Duration::ZERO)]);
    assert_eq!(fallback_notices(&events).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_the_fallback_transition_deadline_prevents_fallback_dispatch() {
    let started = tokio::time::Instant::now();
    let provider = Staged::new(
        Stage {
            advice: Some(started),
            later_advice: Some(started + Duration::from_secs(10)),
            ..failing()
        },
        Stage::default(),
    );
    let (tx, mut rx) = event::channel();
    let result = tokio::time::timeout(
        Duration::from_millis(50),
        policy(1).stream(&provider, request(), &tx, &tx),
    )
    .await;
    assert!(result.is_err());
    tokio::time::advance(Duration::from_secs(20)).await;
    assert_eq!(provider.counts(), [2, 0]);
    assert_eq!(provider.offers.load(Ordering::SeqCst), 1);
    let events = drain(&mut rx);
    assert_eq!(retries(&events), vec![(1, 1, Duration::ZERO)]);
    assert_eq!(fallback_notices(&events).len(), 1);
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_fallback_backoff_or_advice_prevents_the_next_dispatch() {
    for server_advice in [false, true] {
        let started = tokio::time::Instant::now();
        let provider = Staged::new(
            Stage {
                advice: Some(started),
                ..failing()
            },
            Stage {
                advice: server_advice.then_some(started + Duration::from_secs(10)),
                ..failing()
            },
        );
        let (tx, mut rx) = event::channel();
        let result = tokio::time::timeout(
            Duration::from_millis(50),
            RetryPolicy::default().stream(&provider, request(), &tx, &tx),
        )
        .await;
        assert!(result.is_err());
        tokio::time::advance(Duration::from_secs(20)).await;
        assert_eq!(provider.counts(), [6, 1]);
        let events = drain(&mut rx);
        assert_eq!(fallback_notices(&events).len(), 1);
        let notices = retries(&events);
        assert_eq!(notices.len(), 6);
        assert_eq!(notices.last().unwrap().0, 1);
        if server_advice {
            assert_eq!(notices.last().unwrap().2, Duration::from_secs(10));
        } else {
            assert_jitter(notices.last().unwrap().2, 200, 30000);
        }
    }
}
