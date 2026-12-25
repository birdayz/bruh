//! Native interception of model invocations.
//!
//! An interceptor guards one concrete provider call. It receives an owned call,
//! may change it, and decides whether or how often to continue through `next`.

use anyhow::Result;
use async_trait::async_trait;

use crate::item::Item;
use crate::provider::{OutputOptions, RequestLimits, Response, ToolSpec};

/// Provider-neutral metadata about the model receiving a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModelInfo {
    /// Maximum input context advertised by the provider.
    pub context_window: Option<u64>,
    /// Input tokens measured on this model's most recent request.
    pub last_input_tokens: Option<u64>,
    /// Limits on all the images one request may carry.
    pub request_limits: RequestLimits,
}

/// One model invocation before it is encoded for a provider.
pub struct ModelCall {
    /// The provider instance the call goes to.
    pub provider: crate::provider::ProviderId,
    pub model: String,
    pub model_info: ModelInfo,
    pub effort: Option<String>,
    pub system: String,
    pub history: Vec<Item>,
    pub tools: Vec<ToolSpec>,
}

/// A model request made for an interceptor's own work.
#[derive(Clone, Default)]
pub struct AuxiliaryRequest {
    /// Stable diagnostic name for why the interceptor owns this call.
    pub purpose: String,
    /// `None` uses the agent's current model.
    pub model: Option<String>,
    pub system: String,
    pub items: Vec<Item>,
    pub effort: Option<String>,
    pub tools: Vec<ToolSpec>,
    pub output: OutputOptions,
}

/// The rest of the model-interceptor chain.
#[async_trait]
pub trait ModelNext: Send {
    async fn run(&mut self, call: ModelCall) -> Result<Response>;
}

/// Capabilities available while intercepting a model call.
#[async_trait]
pub trait InterceptorCx: Send {
    /// Make a provider call without adding its response to conversation history.
    async fn complete(&mut self, request: AuxiliaryRequest) -> Result<Response>;

    /// Current request prefix, including generated context for cache reuse.
    /// This view must never be installed as replacement base history.
    fn conversation(&self) -> Option<&AuxiliaryRequest> {
        None
    }

    fn supports_json_schema(&self) -> bool {
        false
    }

    /// Report auxiliary work without exposing its private deltas as conversation.
    /// Compaction uses transcript bytes, with completed == total on success.
    fn progress(&self, _purpose: &str, _completed: usize, _total: usize) {}

    /// What the session's tools did, for a compactor that grounds its
    /// checkpoint in it; `None` where the caller has no session.
    fn grounding(&self) -> Option<&crate::compaction::Grounding> {
        None
    }
}

/// Guards one model invocation.
#[async_trait]
pub trait ModelInterceptor: Send {
    async fn intercept(
        &mut self,
        call: ModelCall,
        next: &mut dyn ModelNext,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Response>;
}
