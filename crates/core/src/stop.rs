//! A decision at a committed, successful no-tool response, never a replay hook.

use anyhow::Result;
use async_trait::async_trait;

use crate::{AuxiliaryRequest, InterceptorCx, PluginRecord, SessionRecord};

/// Owned, coherent input. No projection lock is held while a policy awaits IO.
pub struct StopSnapshot {
    pub records: Vec<SessionRecord>,
    /// Zero-based logical journal position of the candidate response's first Item.
    pub candidate: usize,
    /// The materialized main-request prefix plus its accepted response,
    /// excluding request-only retry instructions.
    pub conversation: AuxiliaryRequest,
}

pub enum StopDecision {
    Finish,
    Continue { feedback: String },
    Pause { reason: String },
}

/// An accepted evaluation outcome, distinct from model prose or an idle phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Completed,
    Continued,
    Paused,
    Failed,
}

pub struct StopProposal {
    pub records: Vec<PluginRecord>,
    pub decision: StopDecision,
    /// Frontend-neutral status, not assistant output or a conversation Item.
    pub message: String,
}

/// One selected policy, owned by a native plugin. Core accepts its proposals.
/// Session authority comes from the snapshot, not mutable cross-session fields.
#[async_trait]
pub trait StopPolicy: Send {
    fn enabled(&self, records: &[SessionRecord]) -> Result<bool>;

    async fn check(
        &mut self,
        snapshot: StopSnapshot,
        cx: &mut dyn InterceptorCx,
    ) -> Result<StopProposal>;

    /// Propose a pause on interruption, recovery, or failed evaluation. Pure:
    /// never calls a model, mutates a projection, or writes the journal itself.
    fn pause(&self, records: &[SessionRecord], reason: &str) -> Result<Vec<PluginRecord>>;
}
