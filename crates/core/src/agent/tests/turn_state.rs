//! Per-drive provider state (`docs/specs/provider.md#per-turn-provider-state`).

use super::*;
use crate::provider::Turn;
use crate::retry::RetryPolicy;

struct Marker(usize);

impl Default for Marker {
    fn default() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        Self(ID.fetch_add(1, Ordering::Relaxed))
    }
}

/// Fails the first two plain attempts, answers the fallback with a tool call,
/// then finishes; every provider entry point records its turn's state.
struct Observed {
    seen: Mutex<Vec<Option<usize>>>,
    calls: AtomicUsize,
    stream_attempts: AtomicUsize,
}

impl Observed {
    fn record(&self) {
        let id = Turn::with_current(|turn| turn.state::<Marker>().0);
        self.seen.lock().unwrap().push(id);
    }
}

#[async_trait]
impl Provider for Observed {
    fn name(&self) -> &str {
        "observed"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn is_retryable(&self, _: &anyhow::Error) -> bool {
        true
    }
    fn retry_fallback(&self, _: &anyhow::Error) -> Option<&str> {
        Some("fallback")
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        self.record();
        if self.stream_attempts.fetch_add(1, Ordering::SeqCst) < 2 {
            anyhow::bail!("503 upstream connection refused");
        }
        Ok(Response {
            items: vec![Item::assistant("done")],
            usage: Usage::default(),
            ttft: None,
        })
    }
    async fn stream_fallback(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        self.record();
        let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
        self.stream_attempts.store(2, Ordering::SeqCst);
        Ok(Response {
            items: vec![if first {
                call("c1", "ping", "{}")
            } else {
                Item::assistant("done")
            }],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn one_fresh_turn_spans_leaf_retries_fallback_and_steps_but_not_drives() {
    let provider = Arc::new(Observed {
        seen: Mutex::new(Vec::new()),
        calls: AtomicUsize::new(0),
        stream_attempts: AtomicUsize::new(0),
    });
    let tools = crate::mock::tools();
    let ping = Arc::new(Ping);
    tools.register(ping.clone(), ping.definition()).unwrap();
    let mut a = Agent::new(
        provider.clone(),
        tools,
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_retry_policy(RetryPolicy {
        max_retries: 1,
        initial_backoff_ms: 1,
        max_backoff_ms: 1,
    })
    .unwrap();
    let (tx, _rx) = crate::event::channel();

    a.run("one", &tx).await.unwrap();
    let first: Vec<_> = provider.seen.lock().unwrap().drain(..).collect();
    // Plain, retry, fallback (tool call), then the second step's plain attempt.
    assert_eq!(first.len(), 4);
    assert!(first[0].is_some());
    assert!(first.iter().all(|id| *id == first[0]), "{first:?}");

    provider.stream_attempts.store(0, Ordering::SeqCst);
    a.run("two", &tx).await.unwrap();
    let second = provider.seen.lock().unwrap().clone();
    assert!(second.iter().all(|id| *id == second[0]), "{second:?}");
    assert_ne!(first[0], second[0], "state leaked into the next drive");
    assert!(Turn::with_current(|_| ()).is_none());
}

struct AuxiliaryProbe(Mutex<Vec<Option<()>>>);

#[async_trait]
impl Provider for AuxiliaryProbe {
    fn name(&self) -> &str {
        "aux-probe"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        self.0.lock().unwrap().push(Turn::with_current(|_| ()));
        Ok(Response {
            items: vec![Item::assistant("ok")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn auxiliary_requests_run_without_a_turn() {
    let provider = Arc::new(AuxiliaryProbe(Mutex::new(Vec::new())));
    let mut cx = NativeInterceptorCx {
        grounding: None,
        conversation_id: "c".into(),
        provider: provider.clone(),
        default_model: "test-model".into(),
        conversation: None,
        retry: RetryPolicy::default(),
        records: Arc::new(Mutex::new(Vec::new())),
        turn: Some(Turn::default()),
        tx: crate::event::channel().0,
    };
    cx.complete(AuxiliaryRequest {
        effort: None,
        tools: vec![],
        output: Default::default(),
        purpose: "probe".into(),
        model: None,
        system: String::new(),
        items: vec![Item::user("x")],
    })
    .await
    .unwrap();
    assert_eq!(*provider.0.lock().unwrap(), [None]);
}
