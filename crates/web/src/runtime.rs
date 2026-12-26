//! What the application gives the web frontend for each conversation.

use std::sync::Arc;

use crate::Resources;
use bruh_core::Agent;

pub struct SessionAgent {
    pub agent: Agent,
    pub resources: Option<Box<dyn Resources>>,
    /// The conversation's other agents, with the root's `agents` tool already
    /// registered; `None` where the application offers none.
    pub agents: Option<bruh_agents::Agents>,
    /// The browsers of the root and its agents, for the live browser pane
    /// (RFC 0026); `None` where the application registers no browser.
    pub browsers: Option<bruh_browser::BrowserCatalog>,
    /// Per-conversation secret broker (RFC 0029); `None` when secrets are
    /// disabled or unconfigured.
    pub secrets: Option<Arc<bruh_secrets::SecretBroker>>,
    /// Its MCP servers, for attached terminals; `None` where the application
    /// exposes none.
    pub mcp: Option<Arc<dyn crate::McpServers>>,
    /// Where its agents run their machine tools; `None` where they cannot
    /// attach a computer.
    pub computers: Option<Arc<dyn crate::Computers>>,
}

impl SessionAgent {
    pub(crate) async fn close(mut self) {
        // Its processes get SIGTERM and a grace before what is left is dropped.
        self.agent.tasks().shutdown(bruh_core::process::GRACE).await;
        // A host shutdown suspended it: its journal says its turn is running
        // and the next executor continues it (RFC 0035). Interrupting would
        // end that turn for good.
        if !self.agent.is_suspended() {
            // An idle conversation has no turn to stop: the session requests
            // it never read are interrupted, not stopped. The interruption
            // still commits what is pending in the journal.
            if !self.agent.is_working() && self.agent.phase() == bruh_core::state::Phase::Idle {
                self.agent.close_messages();
            }
            let _ = self.agent.interrupt("Conversation closed");
        }
        if let Some(secrets) = self.secrets.take() {
            secrets.revoke_by_ref(None);
        }
        if let Some(resources) = self.resources.take() {
            // Bounded like every other step of a close: resources that do not
            // finish in time are dropped, which is their hard teardown.
            let _ = tokio::time::timeout(RESOURCES_DEADLINE, resources.close()).await;
        }
    }
}

/// How long [`SessionAgent::close`] waits for its resources (MCP servers,
/// computer connections, configuration) to close before dropping them.
pub(crate) const RESOURCES_DEADLINE: std::time::Duration =
    std::time::Duration::from_secs(2 * bruh_core::process::GRACE.as_secs());

#[derive(Default)]
pub struct ModelInfo {
    pub default_model: String,
    pub models: Vec<String>,
    pub context_window: Option<u64>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
    pub display_name: Option<String>,
    pub unavailable_models: Vec<bruh_core::provider::UnavailableModel>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::messaging::{
        Acceptance, Envelope, Identity, Kind, Observer, Outcome, OutcomeStatus, Source,
    };

    #[derive(Default)]
    struct Seen(std::sync::Mutex<Vec<Outcome>>);

    impl Observer for Seen {
        fn accepted(&self, _: Acceptance) {}
        fn finished(&self, outcome: Outcome) {
            self.0.lock().unwrap().push(outcome);
        }
    }

    /// #112: closing an idle conversation stops no turn, so a session request
    /// it never read is reported interrupted, not stopped.
    #[tokio::test]
    async fn closing_an_idle_conversation_reports_unread_requests_interrupted() {
        let script = serde_json::from_value(serde_json::json!({ "steps": [] })).unwrap();
        let agent = Agent::new(
            Arc::new(bruh_core::mock::Mock::new(script)),
            bruh_core::Registry::new(),
            bruh_core::tool::ToolCtx {
                cwd: std::env::temp_dir(),
            },
        );
        let seen = Arc::new(Seen::default());
        agent
            .inbox()
            .recipient()
            .admit(
                Envelope {
                    request_id: "unread".into(),
                    source: Source {
                        identity: Identity {
                            owner: "elsewhere".into(),
                            generation: 0,
                            session: None,
                        },
                        agent: "root".into(),
                    },
                    kind: Kind::Request,
                    message: "question".into(),
                },
                seen.clone(),
            )
            .unwrap();
        SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        }
        .close()
        .await;
        let seen = seen.0.lock().unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].status, OutcomeStatus::Interrupted, "{seen:?}");
    }

    /// Resources whose close never returns.
    struct Stuck;
    #[async_trait::async_trait]
    impl Resources for Stuck {
        async fn close(self: Box<Self>) {
            std::future::pending::<()>().await;
        }
    }

    /// A close is bounded however its resources behave (#109): what has not
    /// closed by `RESOURCES_DEADLINE` is dropped.
    #[tokio::test(start_paused = true)]
    async fn resources_that_never_close_are_dropped_at_the_deadline() {
        let agent = Agent::new(
            Arc::new(bruh_core::mock::Mock::new(
                serde_json::from_str(r#"{"steps":[]}"#).unwrap(),
            )),
            bruh_core::Registry::new(),
            bruh_core::ToolCtx { cwd: "/".into() },
        );
        let session = SessionAgent {
            agent,
            resources: Some(Box::new(Stuck)),
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        };
        let started = tokio::time::Instant::now();
        tokio::time::timeout(RESOURCES_DEADLINE * 2, session.close())
            .await
            .expect("the close waited past its resources' deadline");
        assert!(started.elapsed() >= RESOURCES_DEADLINE);
    }
}
