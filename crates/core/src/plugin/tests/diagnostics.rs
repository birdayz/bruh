use super::*;
use crate::diagnostics::{attach, diagnostic_error};

const SECRET: &str = "PRIVATE_PLUGIN_RESPONSE_BODY_258d";
const SUMMARY: &str = "plugin request failed";

struct RejectDiagnostic;
impl SessionPlugin for RejectDiagnostic {
    fn on_record(&mut self, _: &SessionRecord, _: &mut SessionCx<'_>) -> Result<()> {
        Err(attach(
            anyhow::anyhow!("SDK body: {SECRET}"),
            SUMMARY,
            format!("Full provider response:\n{SECRET}"),
        ))
    }
}

#[test]
fn diagnostic_callback_failures_poison_only_with_model_safe_summaries() {
    for replay in [false, true] {
        let mut runtime = PluginRuntime::default();
        let mut host = PluginHost::new("diagnostic").unwrap();
        host.on_record(|| RejectDiagnostic).unwrap();
        runtime.install(&mut host, &Registry::new()).unwrap();
        let record = SessionRecord::Item(Item::user("question"));
        let error = if replay {
            runtime.replay_log(&[record], 0)
        } else {
            runtime.apply(record)
        }
        .unwrap_err();
        assert_eq!(model_error(&error), SUMMARY);
        assert!(diagnostic_error(&error).contains(SECRET));
        let stopped = runtime.ensure_ready().unwrap_err();
        assert!(stopped.to_string().contains(SUMMARY));
        assert!(!stopped.to_string().contains(SECRET));
    }
}
