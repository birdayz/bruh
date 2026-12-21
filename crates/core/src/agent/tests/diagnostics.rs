use super::*;
use crate::diagnostics::attach;
use crate::plugin::{SessionCx, SessionPlugin};
use crate::provider::Instance;

const SECRET: &str = "PRIVATE_RESPONSE_BODY_9c4d";
const SUMMARY: &str = "connection failed";

#[derive(Debug)]
struct TransportFailure;

impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SDK HTTP response: {SECRET}")
    }
}
impl std::error::Error for TransportFailure {}

fn failure(measured: bool) -> anyhow::Error {
    let mut error = anyhow::Error::new(TransportFailure);
    if measured {
        error = error.context(ResponseFailure::new(
            "response unusable",
            Usage {
                input: 7,
                output: 3,
                ..Default::default()
            },
            Some(std::time::Duration::from_millis(4)),
        ));
    }
    attach(error, SUMMARY, format!("HTTP response dump:\n{SECRET}"))
        .context(format!("fixture request failed with {SECRET}"))
}

struct DiagnosticProvider {
    fail_main: bool,
    auxiliary_attempts: AtomicUsize,
    seen: Mutex<Vec<Vec<Item>>>,
}

impl DiagnosticProvider {
    fn new(fail_main: bool) -> Arc<Self> {
        Arc::new(Self {
            fail_main,
            auxiliary_attempts: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl Provider for DiagnosticProvider {
    fn name(&self) -> &str {
        "diagnostic-fixture"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn is_retryable(&self, error: &anyhow::Error) -> bool {
        error.downcast_ref::<TransportFailure>().is_some()
    }
    async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
        self.seen.lock().unwrap().push(request.items.to_vec());
        if request.system == "private auxiliary" {
            let attempt = self.auxiliary_attempts.fetch_add(1, Ordering::SeqCst);
            return Err(failure(attempt > 0));
        }
        if self.fail_main {
            return Err(failure(true));
        }
        Ok(Response {
            items: vec![Item::assistant("done")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

fn diagnostic_agent(provider: Arc<dyn Provider>) -> Agent {
    Agent::new(
        provider,
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    )
    .with_retry_policy(crate::retry::RetryPolicy {
        max_retries: 1,
        initial_backoff_ms: 1,
        max_backoff_ms: 1,
    })
    .unwrap()
}

async fn auxiliary(cx: &mut dyn InterceptorCx) -> Result<Response> {
    cx.complete(AuxiliaryRequest {
        purpose: "diagnostic fixture".into(),
        system: "private auxiliary".into(),
        items: vec![Item::user("evaluate")],
        ..Default::default()
    })
    .await
}

fn check_typed_failure(error: &anyhow::Error) {
    assert!(error.downcast_ref::<TransportFailure>().is_some());
    let measured = error.downcast_ref::<ResponseFailure>().unwrap();
    assert_eq!(measured.usage().input, 7);
    assert!(measured.ttft().is_some());
    let summary = model_error(error);
    assert_eq!(summary, SUMMARY);
    assert!(!summary.contains(SECRET), "{summary}");
    assert!(diagnostic_error(error).contains(SECRET));
}

#[tokio::test]
async fn primary_failures_preserve_typed_accounting_without_appending_diagnostics() {
    let provider = DiagnosticProvider::new(true);
    let mut agent = diagnostic_agent(provider.clone());
    let (tx, rx) = crate::event::channel();
    let error = agent.run("question", &tx).await.unwrap_err();
    check_typed_failure(&error);
    assert_eq!(agent.phase(), Phase::Idle);
    assert_eq!(agent.cost().input(), 7);
    assert_eq!(agent.cost().output, 3);
    assert_eq!(
        provider.seen.lock().unwrap().len(),
        1,
        "measured failure is not retried"
    );
    assert!(
        !serde_json::to_string(agent.items())
            .unwrap()
            .contains(SECRET)
    );
    assert!(
        drain(rx)
            .iter()
            .any(|event| matches!(event, Event::Usage { usage, .. } if usage.input == 7))
    );
}

struct CatchAuxiliary;
#[async_trait]
impl ModelInterceptor for CatchAuxiliary {
    async fn intercept(
        &mut self,
        call: ModelCall,
        next: &mut dyn ModelNext,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        check_typed_failure(&auxiliary(cx).await.err().expect("auxiliary must fail"));
        next.run(call).await
    }
}

#[tokio::test]
async fn auxiliary_reports_and_retry_events_are_private_to_human_diagnostics() {
    let provider = DiagnosticProvider::new(false);
    let mut agent = diagnostic_agent(provider.clone())
        .with_plugin("diagnostic", |host| {
            host.model_interceptor(CatchAuxiliary);
            Ok(())
        })
        .unwrap();
    let (tx, rx) = crate::event::channel();
    agent.run("question", &tx).await.unwrap();
    assert_eq!(agent.cost().input(), 7);
    assert_eq!(provider.auxiliary_attempts.load(Ordering::SeqCst), 2);
    assert!(agent.records().iter().any(|record| matches!(record,
        SessionRecord::Auxiliary(call)
        if matches!(&call.outcome, AuxiliaryOutcome::Failed { error } if error.contains(SECRET))
    )));
    assert!(
        drain(rx)
            .iter()
            .any(|event| matches!(event, Event::Retry { error, .. } if error.contains(SECRET)))
    );
    assert!(
        !serde_json::to_string(agent.items())
            .unwrap()
            .contains(SECRET)
    );
    for request in provider.seen.lock().unwrap().iter() {
        assert!(!serde_json::to_string(request).unwrap().contains(SECRET));
    }
    let mut resumed = diagnostic_agent(DiagnosticProvider::new(false));
    resumed.resume(agent.records().to_vec()).unwrap();
    assert!(
        !serde_json::to_string(&resumed.context_items().unwrap())
            .unwrap()
            .contains(SECRET)
    );
}

#[tokio::test]
async fn auxiliary_reports_record_the_named_instance_not_only_its_type() {
    let mut recorded_ids = Vec::new();
    for name in ["first", "second"] {
        let provider = Arc::new(Instance::new(name.into(), DiagnosticProvider::new(false)));
        let mut agent = diagnostic_agent(provider)
            .with_plugin("diagnostic", |host| {
                host.model_interceptor(CatchAuxiliary);
                Ok(())
            })
            .unwrap();
        let (tx, _rx) = crate::event::channel();
        agent.run("question", &tx).await.unwrap();
        let call = agent
            .records()
            .iter()
            .find_map(|record| match record {
                SessionRecord::Auxiliary(call) => Some(call),
                _ => None,
            })
            .expect("auxiliary diagnostics were not recorded");
        assert_eq!(call.provider, ProviderId::new("diagnostic-fixture", name));
        recorded_ids.push(call.provider.clone());
    }
    assert_ne!(recorded_ids[0], recorded_ids[1]);
}

struct FailingCompactor;
#[async_trait]
impl Compactor for FailingCompactor {
    async fn compact(
        &mut self,
        _: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        Err(failure(false))
    }
}

#[tokio::test]
async fn queued_action_errors_keep_full_human_diagnostics_out_of_items() {
    let provider = Script::new(vec![]);
    let mut agent = agent(provider.clone())
        .with_plugin("compaction", |host| host.compactor(FailingCompactor))
        .unwrap();
    agent.seed_history(vec![Item::user("old"), Item::assistant("answer")]);
    agent.inbox().push_action(Action::Compact);
    let (tx, rx) = crate::event::channel();
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert!(drain(rx).iter().any(|event| matches!(event,
        Event::ActionFinished { result: Err(error), .. } if error.contains(SECRET)
    )));
    assert!(
        !serde_json::to_string(agent.items())
            .unwrap()
            .contains(SECRET)
    );
    assert_eq!(provider.requests(), 0);
}

struct FactsTool;
#[async_trait]
impl Tool for FactsTool {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        let mut done = Done::ok("loaded");
        done.records.push(crate::PluginRecord::new(
            "diagnostic",
            1,
            serde_json::json!({}),
        ));
        ToolOut::Done(done)
    }
}

struct RejectFacts;
impl SessionPlugin for RejectFacts {
    fn on_record(&mut self, record: &SessionRecord, _: &mut SessionCx<'_>) -> Result<()> {
        if matches!(record, SessionRecord::Plugin(_)) {
            return Err(failure(false));
        }
        Ok(())
    }
}

#[tokio::test]
async fn rejected_plugin_tool_facts_use_a_safe_result_and_a_private_human_error() {
    let provider = Script::new(vec![
        vec![call("facts", "facts", "{}")],
        vec![Item::assistant("done")],
    ]);
    let mut agent = agent(provider.clone())
        .with_plugin("diagnostic", |host| {
            host.tool(
                Arc::new(FactsTool),
                ToolDef {
                    name: "facts".into(),
                    description: "fixture facts".into(),
                    parameters: serde_json::json!({ "type": "object" }),
                    asyncness: Async::Never,
                    concurrency: Concurrency::Parallel,
                    doc: None,
                },
            )?;
            host.on_record(|| RejectFacts)
        })
        .unwrap();
    let (tx, rx) = crate::event::channel();
    agent.run("question", &tx).await.unwrap();
    let next_request = provider.request(1);
    assert!(next_request.iter().any(|item| matches!(item,
        Item::ToolResult { output, is_error: true, .. }
        if output.contains(SUMMARY) && !output.contains(SECRET)
    )));
    assert!(
        !serde_json::to_string(&next_request)
            .unwrap()
            .contains(SECRET)
    );
    assert!(
        drain(rx)
            .iter()
            .any(|event| matches!(event, Event::Error(error) if error.contains(SECRET)))
    );
}

struct FailingChecker(Arc<Mutex<Vec<String>>>);
#[async_trait]
impl StopPolicy for FailingChecker {
    fn enabled(&self, _: &[SessionRecord]) -> Result<bool> {
        Ok(self.0.lock().unwrap().is_empty())
    }
    async fn check(&mut self, _: StopSnapshot, cx: &mut dyn InterceptorCx) -> Result<StopProposal> {
        auxiliary(cx).await?;
        unreachable!("fixture auxiliary always fails")
    }
    fn pause(&self, _: &[SessionRecord], reason: &str) -> Result<Vec<crate::PluginRecord>> {
        self.0.lock().unwrap().push(reason.into());
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn checker_pause_reasons_are_safe_but_human_error_events_have_the_report() {
    let provider = DiagnosticProvider::new(false);
    let reasons = Arc::new(Mutex::new(Vec::new()));
    let mut agent = diagnostic_agent(provider.clone())
        .with_plugin("checker", |host| {
            host.stop_policy(FailingChecker(reasons.clone()))
        })
        .unwrap();
    let (tx, rx) = crate::event::channel();
    agent.run("question", &tx).await.unwrap();
    {
        let reasons = reasons.lock().unwrap();
        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains(SUMMARY));
        assert!(!reasons[0].contains(SECRET));
    }
    let events = drain(rx);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Error(error) if error.contains(SECRET)))
    );
    assert!(events.iter().any(|event| matches!(event, Event::StopEvaluated { message, .. } if message.contains(SUMMARY) && !message.contains(SECRET))));
    agent.run("again", &tx).await.unwrap();
    for request in provider.seen.lock().unwrap().iter() {
        assert!(!serde_json::to_string(request).unwrap().contains(SECRET));
    }
}
