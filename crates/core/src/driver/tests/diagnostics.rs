use super::*;
use crate::diagnostics::attach;
use crate::event::EventTx;
use crate::provider::{Provider, Request, Response, ResponseFailure};
use crate::tool::{Registry, ToolCtx};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Mutex;

const SECRET: &str = "PRIVATE_ROOT_RESPONSE_BODY_e841";

#[derive(Debug)]
struct TransportFailure;
impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SDK response body: {SECRET}")
    }
}
impl std::error::Error for TransportFailure {}

struct DiagnosticProvider(Mutex<Vec<Vec<Item>>>);
#[async_trait]
impl Provider for DiagnosticProvider {
    fn name(&self) -> &str {
        "diagnostic-fixture"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, request: Request<'_>, _: &EventTx) -> Result<Response> {
        let mut seen = self.0.lock().unwrap();
        seen.push(request.items.to_vec());
        if seen.len() == 1 {
            return Err(attach(
                anyhow::Error::new(TransportFailure).context(ResponseFailure::new(
                    "unusable response",
                    crate::Usage {
                        input: 7,
                        ..Default::default()
                    },
                    None,
                )),
                "connection failed",
                format!("Full HTTP response:\n{SECRET}"),
            ));
        }
        Ok(Response {
            items: vec![Item::assistant("recovered")],
            usage: Default::default(),
            ttft: None,
        })
    }
}

#[tokio::test]
async fn root_end_news_keeps_the_private_report_without_feeding_it_back() {
    let provider = Arc::new(DiagnosticProvider(Mutex::new(Vec::new())));
    let agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let inbox = agent.inbox();
    let (mut root, run) = start_owned(agent);
    let driver = tokio::spawn(run);
    inbox.push_user("first");
    let (_, _, ended) = turn(&mut root).await;
    let error = ended.error.unwrap();
    assert!(error.contains("connection failed"), "{error}");
    assert!(error.contains(SECRET), "{error}");
    assert_eq!(ended.cost.input(), 7);
    assert_eq!(ended.phase, Phase::Idle);
    inbox.push_user("again");
    let (_, _, ended) = turn(&mut root).await;
    assert!(ended.error.is_none());
    drop(root);
    let agent = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !serde_json::to_string(agent.items())
            .unwrap()
            .contains(SECRET)
    );
    for request in provider.0.lock().unwrap().iter() {
        assert!(!serde_json::to_string(request).unwrap().contains(SECRET));
    }
}
