//! Native gates over the final tool call, immediately before execution.

use std::path::PathBuf;

use anyhow::Result;
use async_trait::async_trait;

/// The value a gate judges. Owned so an asynchronous gate cannot outlive a
/// transient view of agent state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGateCall {
    pub user_request: String,
    pub project_dir: PathBuf,
    pub name: String,
    pub args: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    Allow,
    Deny { reason: String },
}

/// Judges a tool call without changing it or executing it.
#[async_trait]
pub trait ToolGate: Send + Sync {
    async fn check(&self, call: &ToolGateCall) -> Result<GateDecision>;
}
