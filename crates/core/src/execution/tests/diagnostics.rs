use super::*;
use crate::diagnostics::attach;

const SECRET: &str = "PRIVATE_GATE_RESPONSE_BODY_52fb";
const SUMMARY: &str = "classifier request failed";

struct FailedClassifier;
#[async_trait]
impl ToolGate for FailedClassifier {
    async fn check(&self, _: &ToolGateCall) -> anyhow::Result<GateDecision> {
        Err(attach(
            anyhow::anyhow!("SDK response body: {SECRET}"),
            SUMMARY,
            format!("Full HTTP response:\n{SECRET}"),
        )
        .context(format!("private outer context: {SECRET}")))
    }
}

#[tokio::test]
async fn typed_gate_failures_are_safe_synthetic_tool_results_without_execution() {
    let registry = Registry::new();
    let count = Arc::new(AtomicUsize::new(0));
    registry
        .register(Arc::new(Echo(count.clone())), definition("echo"))
        .unwrap();
    let mut invocation = invocation(&registry);
    invocation.gates.push(Arc::new(FailedClassifier));
    let done = finish(invocation.admit("echo", r#"{"value":1}"#, false).await).await;
    assert_eq!(
        done.text,
        format!("tool call blocked: tool classifier failed: {SUMMARY}")
    );
    assert_eq!(done.synthetic, Some(crate::Synthetic::NeverRan));
    assert!(done.is_error);
    assert!(!done.text.contains(SECRET));
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn typed_process_gate_failures_are_safe_bridge_errors_and_refuse_before_spawn() {
    let dir = tempfile::tempdir().unwrap();
    let registry = bash_registry();
    let mut invocation = invocation(&registry);
    invocation.cwd = dir.path().into();
    invocation.gates.push(Arc::new(FailedClassifier));
    let host = host(invocation);
    let error = host
        .process("child_process.exec", process_request("touch spawned"))
        .await
        .expect_err("classifier must fail");
    assert_eq!(
        error,
        format!("tool call blocked: tool classifier failed: {SUMMARY}")
    );
    assert!(!error.contains(SECRET));
    assert!(!dir.path().join("spawned").exists());
    let collected = host.collected.lock().unwrap();
    assert_eq!(collected.trace.len(), 1);
    assert!(!collected.trace[0].result.contains(SECRET));
}
