use super::*;

struct Advised {
    attempts: AtomicUsize,
    advice_calls: AtomicUsize,
    fail: usize,
    deadline: tokio::time::Instant,
    attempt_elapsed: Duration,
    dispatched: Mutex<Vec<tokio::time::Instant>>,
}
impl Advised {
    fn new(fail: usize, deadline: tokio::time::Instant, attempt_elapsed: Duration) -> Self {
        Self {
            attempts: AtomicUsize::new(0),
            advice_calls: AtomicUsize::new(0),
            fail,
            deadline,
            attempt_elapsed,
            dispatched: Mutex::new(vec![]),
        }
    }
}
#[async_trait]
impl Provider for Advised {
    fn name(&self) -> &str {
        "advised"
    }
    fn default_model(&self) -> &str {
        "model"
    }
    fn is_retryable(&self, _: &anyhow::Error) -> bool {
        true
    }
    fn retry_at(&self, _: &anyhow::Error) -> Option<tokio::time::Instant> {
        self.advice_calls.fetch_add(1, Ordering::SeqCst);
        Some(self.deadline)
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        self.dispatched
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        if !self.attempt_elapsed.is_zero() {
            tokio::time::sleep(self.attempt_elapsed).await;
        }
        if attempt < self.fail {
            anyhow::bail!("503 advised connection refused");
        }
        Ok(Response {
            items: vec![crate::Item::assistant("recovered")],
            usage: Default::default(),
            ttft: Some(Duration::from_millis(10)),
        })
    }
}

#[tokio::test(start_paused = true)]
async fn advice_is_an_absolute_deadline_without_added_local_backoff_or_cap() {
    for (deadline_ms, elapsed_ms, expected_delay_ms) in
        [(500, 400, 100), (5000, 400, 4600), (100, 400, 0)]
    {
        let started = tokio::time::Instant::now();
        let provider = Advised::new(
            1,
            started + Duration::from_millis(deadline_ms),
            Duration::from_millis(elapsed_ms),
        );
        let policy = RetryPolicy {
            max_retries: 1,
            initial_backoff_ms: 200,
            max_backoff_ms: 250,
        };
        let (tx, mut rx) = event::channel();
        let response = policy.stream(&provider, request(), &tx, &tx).await.unwrap();
        assert_eq!(provider.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(provider.advice_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            notices(&mut rx),
            vec![(1, 1, Duration::from_millis(expected_delay_ms))]
        );
        assert_eq!(
            provider.dispatched.lock().unwrap()[1],
            started + Duration::from_millis(elapsed_ms + expected_delay_ms)
        );
        assert_eq!(
            started.elapsed(),
            Duration::from_millis(2 * elapsed_ms + expected_delay_ms)
        );
        assert_eq!(
            response.ttft,
            Some(Duration::from_millis(elapsed_ms + expected_delay_ms + 10))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_advice_keeps_the_original_deadline_not_a_cloned_delay() {
    let started = tokio::time::Instant::now();
    let provider = Advised::new(
        2,
        started + Duration::from_millis(500),
        Duration::from_millis(400),
    );
    let (tx, mut rx) = event::channel();
    let response = RetryPolicy::default()
        .stream(&provider, request(), &tx, &tx)
        .await
        .unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(provider.advice_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        notices(&mut rx),
        vec![(1, 5, Duration::from_millis(100)), (2, 5, Duration::ZERO),]
    );
    assert_eq!(started.elapsed(), Duration::from_millis(1300));
    assert_eq!(response.ttft, Some(Duration::from_millis(910)));
}

#[tokio::test(start_paused = true)]
async fn cancellation_during_a_server_advised_deadline_prevents_dispatch() {
    let started = tokio::time::Instant::now();
    let provider = Advised::new(5, started + Duration::from_secs(10), Duration::ZERO);
    let (tx, mut rx) = event::channel();
    let result = tokio::time::timeout(
        Duration::from_millis(50),
        RetryPolicy::default().stream(&provider, request(), &tx, &tx),
    )
    .await;
    assert!(result.is_err());
    tokio::time::advance(Duration::from_secs(20)).await;
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(notices(&mut rx), vec![(1, 5, Duration::from_secs(10))]);
}
