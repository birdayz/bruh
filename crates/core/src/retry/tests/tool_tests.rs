use super::*;
use std::sync::Arc;

struct OnceTool {
    calls: AtomicUsize,
    arguments: Mutex<Vec<serde_json::Value>>,
}
#[async_trait]
impl crate::Tool for OnceTool {
    async fn run(&self, args: serde_json::Value, _: &crate::ToolCtx) -> crate::ToolOut {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.arguments.lock().unwrap().push(args);
        crate::ToolOut::ok("tool ran once")
    }
}

struct ToolProvider {
    attempts: AtomicUsize,
    tool: Arc<OnceTool>,
    snapshots: Mutex<Vec<Vec<crate::Item>>>,
    discarded_calls: Mutex<Vec<crate::Item>>,
}
fn call(id: &str, value: &str) -> crate::Item {
    crate::Item::ToolCall {
        id: id.into(),
        name: "once".into(),
        args: serde_json::json!({"value":value}).to_string(),
        opaque: None,
    }
}
#[async_trait]
impl Provider for ToolProvider {
    fn name(&self) -> &str {
        "tool-provider"
    }
    fn default_model(&self) -> &str {
        "model"
    }
    fn is_retryable(&self, _: &anyhow::Error) -> bool {
        true
    }
    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.snapshots.lock().unwrap().push(request.items.to_vec());
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            self.tool.calls.load(Ordering::SeqCst),
            usize::from(attempt >= 2)
        );
        let items = match attempt {
            0 | 2 => {
                // A runtime can build partial calls internally. They are not
                // committed Items and must never reach the tool executor.
                self.discarded_calls.lock().unwrap().push(call(
                    if attempt == 0 {
                        "failed-before-tool"
                    } else {
                        "failed-after-tool"
                    },
                    "discarded",
                ));
                let _ = tx.send(Event::TextDelta("discarded partial answer".into()));
                let _ = tx.send(Event::ReasoningDelta("discarded partial reasoning".into()));
                anyhow::bail!("503 transient provider failure");
            }
            1 => vec![call("successful-call", "authoritative")],
            3 => vec![crate::Item::assistant("authoritative final answer")],
            _ => panic!("provider made an unexpected extra attempt"),
        };
        Ok(Response {
            items,
            usage: crate::Usage {
                input: 12,
                output: 3,
                ..Default::default()
            },
            ttft: None,
        })
    }
}

#[tokio::test(start_paused = true)]
async fn agent_only_executes_successful_response_tools_once_outside_the_retry_loop() {
    let tool = Arc::new(OnceTool {
        calls: AtomicUsize::new(0),
        arguments: Mutex::new(vec![]),
    });
    let provider = Arc::new(ToolProvider {
        attempts: AtomicUsize::new(0),
        tool: tool.clone(),
        snapshots: Mutex::new(vec![]),
        discarded_calls: Mutex::new(vec![]),
    });
    let registry = crate::Registry::new();
    registry
        .register(
            tool.clone(),
            crate::ToolDef {
                name: "once".into(),
                description: "Count executions".into(),
                parameters: serde_json::json!({
                    "type":"object",
                    "properties":{"value":{"type":"string"}},
                    "required":["value"],
                    "additionalProperties":false
                }),
                asyncness: crate::tool::Async::Never,
                concurrency: crate::tool::Concurrency::Parallel,
                doc: None,
            },
        )
        .unwrap();
    let mut agent = crate::Agent::new(
        provider.clone(),
        registry,
        crate::ToolCtx { cwd: ".".into() },
    )
    .with_retry_policy(RetryPolicy {
        max_retries: 1,
        initial_backoff_ms: 10,
        max_backoff_ms: 25,
    })
    .unwrap();
    let (tx, mut rx) = event::channel();
    agent.run("run once", &tx).await.unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 4);
    assert_eq!(provider.discarded_calls.lock().unwrap().len(), 2);
    assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *tool.arguments.lock().unwrap(),
        vec![serde_json::json!({"value":"authoritative"})]
    );
    let snapshots = provider.snapshots.lock().unwrap();
    assert_eq!(snapshots[0], snapshots[1]);
    assert_eq!(snapshots[2], snapshots[3]);
    assert!(snapshots[0].iter().all(|item| !matches!(
        item,
        crate::Item::ToolCall { .. } | crate::Item::ToolResult { .. }
    )));
    assert!(snapshots[2].iter().any(|item| matches!(
        item,
        crate::Item::ToolResult { id, output, .. }
            if id == "successful-call" && output == "tool ran once"
    )));
    assert!(agent.items().iter().any(|item| matches!(
        item,
        crate::Item::Message { text, .. } if text == "authoritative final answer"
    )));
    assert!(!agent.items().iter().any(|item| match item {
        crate::Item::Message { text, .. } | crate::Item::Reasoning { text, .. } => {
            text.contains("discarded")
        }
        crate::Item::ToolCall { id, .. } | crate::Item::ToolResult { id, .. } => {
            id.starts_with("failed-")
        }
    }));
    assert_eq!(agent.cost().steps, 2);
    let events = drain(&mut rx);
    assert_eq!(retries(&events).len(), 2);
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ToolStart { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::ToolEnd { .. }))
            .count(),
        1
    );
}

struct UpdatingPolicy {
    attempts: AtomicUsize,
    publisher: crate::managed::Publisher<RetryPolicy>,
}
#[async_trait]
impl Provider for UpdatingPolicy {
    fn name(&self) -> &str {
        "updating-policy"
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
            self.publisher.replace(RetryPolicy {
                max_retries: 0,
                initial_backoff_ms: 200,
                max_backoff_ms: 30000,
            });
        }
        if attempt != 2 {
            anyhow::bail!("503 transient failure across a policy publication");
        }
        Ok(Response {
            items: vec![crate::Item::assistant("recovered using pinned policy")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test(start_paused = true)]
async fn agent_pins_retry_configuration_for_the_whole_request_and_refreshes_next_request() {
    let (managed, publisher) = crate::managed::channel(RetryPolicy {
        max_retries: 2,
        initial_backoff_ms: 10,
        max_backoff_ms: 25,
    });
    let provider = Arc::new(UpdatingPolicy {
        attempts: AtomicUsize::new(0),
        publisher,
    });
    let mut agent = crate::Agent::new(
        provider.clone(),
        crate::Registry::new(),
        crate::ToolCtx { cwd: ".".into() },
    )
    .with_managed_retry(managed)
    .unwrap();
    let (tx, mut rx) = event::channel();
    agent.run("first request", &tx).await.unwrap();
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 3);
    let first = notices(&mut rx);
    assert_eq!(first.len(), 2);
    for ((attempt, budget, delay), (expected_attempt, base)) in first.iter().zip([(1, 10), (2, 20)])
    {
        assert_eq!((*attempt, *budget), (expected_attempt, 2));
        assert_jitter(*delay, base, 25);
    }
    let error = agent.run("second request", &tx).await.err().unwrap();
    assert!(format!("{error:#}").contains("policy publication"));
    assert_eq!(provider.attempts.load(Ordering::SeqCst), 4);
    assert!(notices(&mut rx).is_empty());
}
