//! The provider seam.
//!
//! A provider takes the conversation so far and produces the next batch of
//! items. It streams deltas out through `EventTx` while it works, then returns
//! the finished items. Deltas are a display convenience; the return value is
//! the truth. Keeping both on one call means no provider has to invent its own
//! notion of "turn", and no caller has to reassemble one from a stream.

use crate::event::EventTx;
use crate::item::{Item, Usage, short_hash};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

mod id;
mod instance;
mod login;
pub mod quota;
#[cfg(any(test, feature = "test-support"))]
pub mod quota_test_support;
pub mod sse;
mod turn;

pub use id::ProviderId;
pub use instance::Instance;
pub use login::ProviderLogin;
pub use turn::Turn;

/// A tool as advertised to the model. Deliberately not the `Tool` trait: a
/// provider must not be able to run anything.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Output policy never changes authoritative history. Providers preserve tool
/// definitions when their runtime has a separate tool-choice control; otherwise
/// `None` withholds definitions rather than allowing unwanted calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ToolChoice {
    #[default]
    Auto,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonSchema {
    pub name: String,
    pub schema: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutputOptions {
    pub tool_choice: ToolChoice,
    pub json_schema: Option<JsonSchema>,
}

#[derive(Clone)]
pub struct Request<'a> {
    /// Opaque conversation-scoped routing identity, never part of the prompt.
    /// Agent supplies it even for auxiliary calls; standalone callers may omit it.
    pub conversation_id: Option<&'a str>,
    pub model: &'a str,
    /// Provider-native reasoning effort selected for this turn. `None` means the
    /// provider's default, which may be adaptive rather than a named level.
    pub effort: Option<&'a str>,
    pub system: &'a str,
    pub items: &'a [Item],
    pub tools: &'a [ToolSpec],
    pub output: OutputOptions,
}

/// A model the provider's catalog lists but marks unusable for this account.
/// Display only: never selectable, never requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnavailableModel {
    /// What the catalog calls it; its id is not offered.
    pub name: String,
    /// The catalog's own explanation, verbatim.
    pub reason: String,
}

/// The effort choices a model advertises.
///
/// Names stay provider-native: core orders and selects opaque strings, while the
/// provider alone knows how one reaches its wire.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffortOptions {
    pub levels: Vec<String>,
    pub default: Option<String>,
}

/// Why a requested effort is not among a model's options.
///
/// Tells a catalog that could not be loaded apart from one that does not offer
/// the model or the effort, so a revoked key is not reported as a missing
/// effort level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffortRefusal {
    /// The model offered no effort, its efforts come from the provider's
    /// catalog, and that failed to load: nothing could be checked. Carries
    /// [`Provider::catalog_error`].
    CatalogUnavailable(String),
    /// The catalog loaded and lists models, but not this one.
    ModelNotListed { have: Vec<String> },
    /// The model does not offer the effort; `have` is what it does offer.
    NotOffered { have: Vec<String> },
}

/// How many listed models a refusal names before it stops.
const REFUSAL_MODELS_SHOWN: usize = 12;

impl EffortRefusal {
    /// Why `options`, just read for `model`, lack the requested effort.
    ///
    /// Reads the model list only when the model offered no effort at all, and
    /// only here, on the refusal path: a startup that selected nothing, or
    /// selected something valid, never pays for it.
    pub async fn explain(provider: &dyn Provider, model: &str, options: &EffortOptions) -> Self {
        if !options.levels.is_empty() {
            return EffortRefusal::NotOffered {
                have: options.levels.clone(),
            };
        }
        // Only a catalog the efforts come from can be why there are none.
        let efforts_from_catalog = provider.efforts_from_catalog();
        if efforts_from_catalog && let Some(error) = provider.catalog_error() {
            return EffortRefusal::CatalogUnavailable(error);
        }
        let models = provider.models().await;
        if let Some(error) = provider.catalog_error() {
            if efforts_from_catalog {
                return EffortRefusal::CatalogUnavailable(error);
            }
            // The list is a fallback, so it cannot say the model is unlisted.
            return EffortRefusal::NotOffered { have: Vec::new() };
        }
        if !models.is_empty() && !models.iter().any(|listed| listed == model) {
            return EffortRefusal::ModelNotListed { have: models };
        }
        EffortRefusal::NotOffered { have: Vec::new() }
    }

    /// The refusal in words. `subject` names the selection, such as
    /// `effort \`max\`` or `saved effort \`max\``.
    pub fn message(&self, subject: &str, provider: &ProviderId, model: &str) -> String {
        match self {
            EffortRefusal::CatalogUnavailable(error) => format!(
                "cannot check {subject} for {model}: {}",
                catalog_unavailable(provider, error)
            ),
            EffortRefusal::ModelNotListed { have } => {
                let mut listed = have
                    .iter()
                    .take(REFUSAL_MODELS_SHOWN)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if have.len() > REFUSAL_MODELS_SHOWN {
                    listed.push_str(", …");
                }
                format!(
                    "{subject} is not available for {model}: the {provider} model catalog \
                     does not list {model} (have: {listed})"
                )
            }
            EffortRefusal::NotOffered { have } => format!(
                "{subject} is not available for {model} (have: {})",
                if have.is_empty() {
                    "none".into()
                } else {
                    have.join("|")
                }
            ),
        }
    }
}

/// How much of a service's error message [`error_body_message`] keeps.
const ERROR_MESSAGE_CHARS: usize = 300;

/// A service's own words from an error response body, for a message a person
/// reads: every non-empty `secrets` value is redacted first, then the message
/// is taken from `error.message` (the OpenAI, Anthropic, Google and Moonshot
/// envelopes), `detail.message` or a string `detail`, else the body's text,
/// and cut to a bounded length. Callers bound how much body they read. Secrets
/// are matched as sent, not in a JSON-escaped form a server might echo.
pub fn error_body_message(body: &[u8], secrets: &[&str]) -> String {
    let mut text = String::from_utf8_lossy(body).into_owned();
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        text = text.replace(secret, "[redacted]");
    }
    let parsed = serde_json::from_str::<serde_json::Value>(&text).unwrap_or_default();
    parsed["error"]["message"]
        .as_str()
        .or_else(|| parsed["detail"]["message"].as_str())
        .or_else(|| parsed["detail"].as_str())
        .unwrap_or(&text)
        .trim()
        .chars()
        .take(ERROR_MESSAGE_CHARS)
        .collect()
}

/// The clause naming a provider's unavailable catalog and why, shared by every
/// selection check so they read alike.
pub fn catalog_unavailable(provider: &ProviderId, error: &str) -> String {
    format!("the {provider} model catalog is unavailable: {error}")
}

pub struct Response {
    pub items: Vec<Item>,
    pub usage: Usage,
    /// Time to first token: request start to first nonempty generated output
    /// (text, reasoning or tool-call content), not headers or empty metadata.
    ///
    /// Measured by the provider. Core includes time spent before a retried
    /// attempt. This is a delivery latency, not the start of generation: hidden
    /// reasoning may precede it, and transport may buffer output.
    /// `None` from a provider that does not measure it.
    pub ttft: Option<std::time::Duration>,
}

/// A terminal provider response that was measurable but could not become a
/// successful [`Response`].
///
/// Providers return this through their `anyhow::Error` when, for example, the
/// wire reports success and usage but contains no usable output. The agent can
/// then keep the failed call's accounting without treating it as a success.
#[derive(Debug)]
pub struct ResponseFailure {
    message: String,
    usage: Usage,
    ttft: Mutex<Option<Duration>>,
    kind: FailureKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    Other,
    Silent,
    Resample(ResampleReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResampleReason {
    WithoutNotice,
    Truncated,
}

impl ResponseFailure {
    pub fn new(
        message: impl Into<String>,
        usage: Usage,
        ttft: Option<std::time::Duration>,
    ) -> Self {
        ResponseFailure {
            message: message.into(),
            usage,
            ttft: Mutex::new(ttft),
            kind: FailureKind::Other,
        }
    }

    /// The model stopped normally and said nothing: no assistant text and no
    /// tool call, after the provider's ordinary end-of-turn reason. Never a
    /// refusal, a truncation or any other stop. Still a failure to every
    /// caller except an unowed conversation step; owed steps retry boundedly
    /// and fail explicitly if still empty (`docs/specs/provider.md`).
    pub fn silent(
        message: impl Into<String>,
        usage: Usage,
        ttft: Option<std::time::Duration>,
    ) -> Self {
        ResponseFailure {
            kind: FailureKind::Silent,
            ..Self::new(message, usage, ttft)
        }
    }

    pub fn is_silent(&self) -> bool {
        self.kind == FailureKind::Silent
    }

    /// Resample a measured failure boundedly without adding a notice to the
    /// request. Use this for a rejected tool call or to preserve an existing
    /// unchanged-request retry. For a truncation with a notice, use
    /// [`Self::truncated`].
    pub fn resample(
        message: impl Into<String>,
        usage: Usage,
        ttft: Option<std::time::Duration>,
    ) -> Self {
        ResponseFailure {
            kind: FailureKind::Resample(ResampleReason::WithoutNotice),
            ..Self::new(message, usage, ttft)
        }
    }

    /// The measured response was cut off at the output limit. A conversation
    /// step discards it and resamples boundedly with a request-only notice.
    pub fn truncated(
        message: impl Into<String>,
        usage: Usage,
        ttft: Option<std::time::Duration>,
    ) -> Self {
        ResponseFailure {
            kind: FailureKind::Resample(ResampleReason::Truncated),
            ..Self::new(message, usage, ttft)
        }
    }

    /// Whether the response was cut off at the output limit.
    pub fn is_truncated(&self) -> bool {
        self.resample_reason() == Some(ResampleReason::Truncated)
    }

    pub fn is_resample(&self) -> bool {
        self.resample_reason().is_some()
    }

    pub(crate) fn resample_reason(&self) -> Option<ResampleReason> {
        match self.kind {
            FailureKind::Resample(reason) => Some(reason),
            _ => None,
        }
    }

    pub(crate) fn from_error(error: &anyhow::Error) -> Option<&Self> {
        // Anyhow can downcast its typed context payloads, which are not
        // necessarily separate nodes in the standard error source chain.
        error
            .downcast_ref::<Self>()
            .or_else(|| error.chain().find_map(|cause| cause.downcast_ref::<Self>()))
    }

    pub fn usage(&self) -> Usage {
        self.usage
    }

    pub fn ttft(&self) -> Option<Duration> {
        *self.ttft.lock().unwrap()
    }

    // A standard Error::source exposes only a shared reference.
    pub(crate) fn include_retry_time(&self, elapsed: Duration) {
        let mut ttft = self.ttft.lock().unwrap();
        *ttft = ttft.map(|ttft| ttft.saturating_add(elapsed));
    }
}

impl std::fmt::Display for ResponseFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ResponseFailure {}

/// What one request may carry beside its token window.
///
/// History is resent every step, so these bound the size of the conversation,
/// like the window, and compaction keeps history under them. `None` means the
/// provider sets no such limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequestLimits {
    /// Most images one request may carry.
    pub images: Option<u64>,
    /// Most bytes the encoded request may be. Images, base64 as sent, are
    /// usually most of it; text, tools and replay data are the rest.
    pub bytes: Option<u64>,
    /// The longest side worth sending one image at: a hard limit, or the size
    /// the service scales larger ones down to anyway. Images over it are sent
    /// as a fitted copy; history keeps the original, so another provider gets
    /// its own fit. Never below [`IMAGE_EDGE_FLOOR`].
    pub image_edge: Option<u32>,
    /// The most bytes, before base64, worth sending one image as. Every image
    /// in history is resent every step, so this is what lets a request carry
    /// many of them under [`RequestLimits::bytes`].
    pub image_bytes: Option<u64>,
}

/// The smallest `image_edge` a provider may declare, and the most a tool whose
/// image is a coordinate space may hand out. A screenshot that is clicked on is
/// never rescaled, so every click read off it lands where the model saw it.
pub const IMAGE_EDGE_FLOOR: u32 = 2000;

#[async_trait]
pub trait Provider: Send + Sync {
    /// Stable raw implementation name, not a selectable instance identity.
    /// Existing leaves keep their names and their provider-owned wire tags.
    fn name(&self) -> &str;

    /// Stable implementation/wire family. Middleware preserves its leaf's kind.
    fn kind(&self) -> &str {
        self.name()
    }

    /// Structured registry and selection identity, including the instance name.
    /// Raw compiled providers remain available as their type's default instance.
    fn id(&self) -> ProviderId {
        ProviderId::default_instance(self.kind())
    }

    /// Model used when the caller does not name one.
    fn default_model(&self) -> &str;

    /// Classify final-answer text, not commentary or a partial preamble. Core
    /// still decides whether the response has finished its tool exchange.
    fn is_final_message(&self, _model: &str, item: &Item) -> bool {
        matches!(
            item,
            Item::Message {
                role: crate::Role::Assistant,
                ..
            }
        )
    }

    /// Passive human subscription metadata, never inference/selection policy.
    /// Unsupported providers do no I/O. Callers demand this only for an opened
    /// human quota view or explicit refresh, not startup/catalog/model steps.
    async fn quota(&self, _refresh: quota::QuotaRefresh) -> quota::QuotaReport {
        quota::QuotaReport::unsupported()
    }

    /// Models this provider offers, most-preferred first, for cycling.
    ///
    /// Async because a provider may have to ask, and owned because the answer
    /// may not outlive the call. A provider that cannot ask returns what it
    /// knows; one that can should cache, since this runs every time the picker
    /// opens.
    async fn models(&self) -> Vec<String> {
        vec![self.default_model().to_string()]
    }

    /// A catalog-derived display label for this advertised model id or alias.
    /// Cosmetic only: selection, history and requests keep their exact ids.
    /// Providers own any family/effort-label normalization; frontends must not
    /// infer names from ids. Missing or blank metadata means no label.
    async fn model_display_name(&self, _model: &str) -> Option<String> {
        None
    }

    /// Models the provider's catalog lists but marks unusable for this account,
    /// in catalog order, for frontends to show greyed out. Never in `models`.
    async fn unavailable_models(&self) -> Vec<UnavailableModel> {
        Vec::new()
    }

    /// How much context `model` accepts, when the provider knows.
    ///
    /// `Option` because a local router genuinely may not know, and a raw `62k`
    /// beats a fabricated percentage. Async for the same reason as `models`:
    /// the answer may have to be fetched, and is cached once it has been.
    async fn context_window(&self, _model: &str) -> Option<u64> {
        None
    }

    /// How many images and bytes one request to `model` may carry, when the
    /// provider limits that. Compaction keeps history under these, as it does
    /// under the window; a provider never drops images to meet them.
    async fn request_limits(&self, _model: &str) -> RequestLimits {
        RequestLimits::default()
    }

    /// Named reasoning efforts accepted by `model`, in increasing order.
    async fn effort_options(&self, _model: &str) -> EffortOptions {
        EffortOptions::default()
    }

    /// Why the last load of this provider's live model catalog failed, for a
    /// person: the HTTP status, the service's own message and, when the
    /// provider knows it, the fix (a sign-in command, the variable or setting
    /// that holds the key). `None` once a load succeeds, before any attempt,
    /// and for a provider without a live catalog.
    ///
    /// Reads remembered state and never fetches. Callers ask after a catalog
    /// read (`models`, `effort_options`) came back without what they needed,
    /// so that an empty or fallback answer is not taken for the catalog's word.
    fn catalog_error(&self) -> Option<String> {
        None
    }

    /// Whether `effort_options` answers from the live catalog that
    /// [`Self::catalog_error`] reports on, so that a failed load can be why a
    /// model offers no effort. A provider whose efforts are built in, or that
    /// has none, while its live catalog only lists models, says `false`.
    fn efforts_from_catalog(&self) -> bool {
        true
    }

    /// Whether this provider's local prerequisites are available. Direct
    /// transports check credentials here; native-runtime wrappers check their
    /// installation and leave authentication to that runtime. Checked at startup
    /// so detectable local failures precede the first request.
    fn ready(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Classify transient transport/service failures independently of streamed
    /// text/reasoning. Core owns retry budgets, attempt boundaries and safeguards
    /// for committed effects/measured failures. Auth refresh stays provider-local.
    fn is_retryable(&self, _error: &anyhow::Error) -> bool {
        false
    }

    /// An absolute server-advised retry deadline, if this failure supplied one.
    /// Core owns the wait; elapsed advice must not become a new relative delay.
    fn retry_at(&self, _error: &anyhow::Error) -> Option<tokio::time::Instant> {
        None
    }

    /// Offer one alternate request path after core exhausts the initial retry
    /// budget. The description is display data, not a provider name core knows.
    /// Returning None keeps the failure terminal; no switch happens here.
    fn retry_fallback(&self, _error: &anyhow::Error) -> Option<&str> {
        None
    }

    /// One attempt on the alternate path, only when core authorizes it. It must
    /// not execute tools, change history, or introduce another retry loop.
    async fn stream_fallback(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response> {
        self.stream(req, tx).await
    }

    /// Whether this route can encode a strict JSON Schema response format.
    fn supports_json_schema(&self) -> bool {
        false
    }

    fn validate_output(&self, output: &OutputOptions) -> anyhow::Result<()> {
        if let Some(format) = &output.json_schema {
            anyhow::ensure!(
                self.supports_json_schema(),
                "{} does not support JSON Schema output",
                self.name()
            );
            anyhow::ensure!(
                !format.name.is_empty()
                    && format.name.len() <= 64
                    && format
                        .name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "response schema name must be 1–64 ASCII letters, digits, underscores or hyphens"
            );
            anyhow::ensure!(
                format.schema.is_object(),
                "response schema must be a JSON object"
            );
        }
        Ok(())
    }

    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> anyhow::Result<Response>;
}

const MAX_WIRE_TOOL_NAME: usize = 64;
const ESCAPED_TOOL_PREFIX: &str = "bruh__";

/// Whether `name` is a 1–64 byte ASCII identifier `[A-Za-z0-9_-]{1,64}`.
pub fn valid_wire_identifier(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_WIRE_TOOL_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Deterministically encode a neutral tool name into `[A-Za-z0-9_-]{1,64}`.
///
/// Conforming names that do not begin with `bruh__` pass through unchanged; all
/// others escape as `bruh__<sanitized_stem>__<short_hash>` so literal
/// `bruh__...` names cannot hijack another tool's reverse mapping.
pub fn wire_tool_name(name: &str) -> String {
    if !name.starts_with(ESCAPED_TOOL_PREFIX) && valid_wire_identifier(name) {
        return name.to_string();
    }

    let hash = short_hash(name);
    let stem_len = MAX_WIRE_TOOL_NAME - ESCAPED_TOOL_PREFIX.len() - hash.len() - 2;
    let mut stem = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                character
            } else {
                '_'
            }
        })
        .take(stem_len)
        .collect::<String>();
    if stem.is_empty() {
        stem.push_str("tool");
    }
    format!("{ESCAPED_TOOL_PREFIX}{stem}__{hash}")
}

/// Build the wire-to-neutral reverse map for all tools in `req` (history
/// `Item::ToolCall` names plus advertised tools, with advertised tools taking
/// precedence on collisions).
pub fn tool_names(req: &Request<'_>) -> BTreeMap<String, String> {
    wire_tool_names(
        req.items
            .iter()
            .filter_map(|item| match item {
                Item::ToolCall { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .chain(req.tools.iter().map(|tool| tool.name.as_str())),
    )
}

/// Build a wire-to-neutral reverse map from an iterator of neutral tool names.
pub fn wire_tool_names<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, String> {
    names
        .into_iter()
        .map(|name| (wire_tool_name(name), name.to_string()))
        .collect()
}

/// Absolute retry deadline derived from a server-supplied `Retry-After` header.
#[derive(Debug)]
pub struct RetryDeadline {
    pub label: &'static str,
    pub at: tokio::time::Instant,
}

impl RetryDeadline {
    pub fn new(label: &'static str, at: tokio::time::Instant) -> Self {
        Self { label, at }
    }
}

impl std::fmt::Display for RetryDeadline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: server supplied Retry-After", self.label)
    }
}

impl std::error::Error for RetryDeadline {}

/// Stream or HTTP request failure tagged with provider retry classification.
///
/// [`std::error::Error::source`] already exposes `cause`, so `message` should
/// be a short label (e.g. `"openai-compat: stream interrupted"`) rather than formatting
/// `cause` into itself.
#[derive(Debug)]
pub struct Interrupted {
    pub message: String,
    pub cause: anyhow::Error,
    pub retryable: bool,
}

impl Interrupted {
    pub fn new(message: impl Into<String>, cause: anyhow::Error, retryable: bool) -> Self {
        Self {
            message: message.into(),
            cause,
            retryable,
        }
    }
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Interrupted {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.cause.as_ref())
    }
}

/// Whether an error chain carries a retryable [`Interrupted`] marker.
pub fn is_retryable_interrupted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Interrupted>()
        .or_else(|| error.chain().find_map(|cause| cause.downcast_ref()))
        .is_some_and(|interrupted| interrupted.retryable)
}

/// Extract a [`RetryDeadline`] timestamp from an error chain, if present.
pub fn retry_deadline(error: &anyhow::Error) -> Option<tokio::time::Instant> {
    error
        .downcast_ref::<RetryDeadline>()
        .or_else(|| error.chain().find_map(|cause| cause.downcast_ref()))
        .map(|deadline| deadline.at)
}

/// Parse an integer-seconds `Retry-After` header value.
pub fn parse_retry_after_secs(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

type ProviderEntries = std::collections::BTreeMap<ProviderId, Arc<dyn Provider>>;

/// The provider instances this harness can select, keyed by their full identity.
///
/// Core cannot name a provider — the crates that implement them depend on this
/// one, not the other way round — so the binary fills this in with raw compiled
/// providers or named [`Instance`] wrappers. Unknown identities do not alias a
/// default instance or fall back to another type/name pair.
///
/// A live registry: clones share it, so a configuration reconciler that
/// [`replace`](Self::replace)s the instances is seen by every session, picker
/// and child-agent factory holding a clone. Lookups return owned handles; an
/// operation that already holds an instance keeps it across a replacement.
#[derive(Default, Clone)]
pub struct Providers {
    entries: Arc<std::sync::RwLock<Arc<ProviderEntries>>>,
}

impl Providers {
    pub fn new() -> Self {
        Self::default()
    }

    fn current(&self) -> Arc<ProviderEntries> {
        self.entries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Keyed by the provider's own structured `id()`, never by its wire name.
    /// Registration does not change provider-owned Items or opaque namespaces.
    /// Every clone of this registry sees the new instance.
    pub fn register(&mut self, provider: Arc<dyn Provider>) -> &mut Self {
        let mut entries = self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::make_mut(&mut entries).insert(provider.id(), provider);
        drop(entries);
        self
    }

    /// Atomically replace every instance, for every clone. Instances that a
    /// caller wants to keep (unchanged settings) are passed again by handle.
    pub fn replace(&self, providers: impl IntoIterator<Item = Arc<dyn Provider>>) {
        let entries: ProviderEntries = providers
            .into_iter()
            .map(|provider| (provider.id(), provider))
            .collect();
        *self
            .entries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(entries);
    }

    /// Publish an already indexed registry. Returns the previous snapshot so
    /// callers can drop retired instances outside their publication lock.
    pub fn replace_from(&self, staged: &Self) -> Arc<ProviderEntries> {
        let staged = staged.current();
        std::mem::replace(
            &mut *self
                .entries
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            staged,
        )
    }

    pub fn get(&self, id: &ProviderId) -> Option<Arc<dyn Provider>> {
        self.current().get(id).cloned()
    }

    pub fn names(&self) -> Vec<ProviderId> {
        self.current().keys().cloned().collect()
    }

    /// Every instance at this moment, in identity order.
    pub fn instances(&self) -> Vec<Arc<dyn Provider>> {
        self.current().values().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.current().is_empty()
    }

    /// The one after `id`, wrapping. What a cycle key binds to.
    pub fn next_after(&self, id: &ProviderId) -> Option<Arc<dyn Provider>> {
        let entries = self.current();
        let names: Vec<_> = entries.keys().collect();
        let at = names.iter().position(|entry| *entry == id)?;
        let next = names[(at + 1) % names.len()];
        entries.get(next).cloned()
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    use crate::event::EventTx;

    struct Fake(&'static str, Vec<&'static str>);

    #[async_trait]
    impl Provider for Fake {
        fn name(&self) -> &str {
            self.0
        }
        fn default_model(&self) -> &str {
            self.1[0]
        }
        async fn models(&self) -> Vec<String> {
            self.1.iter().map(|s| s.to_string()).collect()
        }
        async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
            unimplemented!("registry tests never send")
        }
    }

    #[test]
    fn response_schema_validates_capability_name_and_object_shape() {
        struct Structured;
        #[async_trait]
        impl Provider for Structured {
            fn name(&self) -> &str {
                "structured"
            }
            fn default_model(&self) -> &str {
                "model"
            }
            fn supports_json_schema(&self) -> bool {
                true
            }
            async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
                unreachable!("output validation must not perform IO")
            }
        }
        let mut output = OutputOptions {
            tool_choice: ToolChoice::None,
            json_schema: Some(JsonSchema {
                name: "summary_1-valid".into(),
                schema: serde_json::json!({"type":"object"}),
            }),
        };
        assert!(Structured.validate_output(&output).is_ok());
        assert!(
            Fake("unsupported", vec![])
                .validate_output(&output)
                .is_err()
        );
        assert!(
            Fake("unsupported", vec![])
                .validate_output(&OutputOptions::default())
                .is_ok()
        );
        for name in [
            "".into(),
            "x".repeat(65),
            "summary field".into(),
            "🦀".into(),
        ] {
            output.json_schema.as_mut().unwrap().name = name;
            assert!(Structured.validate_output(&output).is_err());
        }
        output.json_schema.as_mut().unwrap().name = "summary".into();
        output.json_schema.as_mut().unwrap().schema = serde_json::Value::Null;
        assert!(Structured.validate_output(&output).is_err());
    }

    fn registry() -> Providers {
        let mut r = Providers::new();
        r.register(Arc::new(Fake("openai-compat", vec!["gpt-a", "gpt-b"])));
        r.register(Arc::new(Fake("anthropic", vec!["claude-a"])));
        r
    }

    #[test]
    fn looks_up_by_name_and_lists_what_it_has() {
        let r = registry();
        assert_eq!(
            r.names(),
            [
                ProviderId::default_instance("anthropic"),
                ProviderId::default_instance("openai-compat"),
            ]
        );
        assert_eq!(
            r.get(&ProviderId::default_instance("openai-compat"))
                .unwrap()
                .name(),
            "openai-compat"
        );
        // The error path a misspelled --provider takes.
        assert!(r.get(&ProviderId::default_instance("codux")).is_none());
    }

    #[test]
    fn clones_share_one_live_registry() {
        let r = registry();
        let held = r.get(&ProviderId::default_instance("anthropic")).unwrap();
        let view = r.clone();
        r.replace([
            r.get(&ProviderId::default_instance("openai-compat"))
                .unwrap(),
            Arc::new(Fake("added", vec!["new-model"])) as Arc<dyn Provider>,
        ]);
        assert_eq!(
            view.names(),
            [
                ProviderId::default_instance("added"),
                ProviderId::default_instance("openai-compat"),
            ]
        );
        assert!(
            view.get(&ProviderId::default_instance("anthropic"))
                .is_none()
        );
        // What an operation already holds outlives its removal.
        assert_eq!(held.name(), "anthropic");
    }

    #[test]
    fn a_provider_is_keyed_by_what_it_calls_itself() {
        // Raw compiled providers need no wrapper: the default identity includes
        // their stable implementation name and the default instance name.
        let mut r = Providers::new();
        r.register(Arc::new(Fake("openai-compat", vec!["m"])));
        assert!(
            r.get(&ProviderId::default_instance("openai-compat"))
                .is_some()
        );
    }

    #[test]
    fn cycling_wraps() {
        let r = registry();
        assert_eq!(
            r.next_after(&ProviderId::default_instance("anthropic"))
                .unwrap()
                .name(),
            "openai-compat"
        );
        assert_eq!(
            r.next_after(&ProviderId::default_instance("openai-compat"))
                .unwrap()
                .name(),
            "anthropic"
        );
    }

    #[test]
    fn cycling_from_an_unknown_name_goes_nowhere() {
        assert!(
            registry()
                .next_after(&ProviderId::default_instance("nope"))
                .is_none()
        );
    }

    #[test]
    fn a_single_provider_cycles_to_itself_rather_than_vanishing() {
        let mut r = Providers::new();
        r.register(Arc::new(Fake("only", vec!["m"])));
        assert_eq!(
            r.next_after(&ProviderId::default_instance("only"))
                .unwrap()
                .name(),
            "only"
        );
    }

    #[test]
    fn registering_the_same_name_twice_replaces_it() {
        let mut r = registry();
        r.register(Arc::new(Fake("openai-compat", vec!["gpt-new"])));
        assert_eq!(r.names().len(), 2);
        assert_eq!(
            r.get(&ProviderId::default_instance("openai-compat"))
                .unwrap()
                .default_model(),
            "gpt-new"
        );
    }

    #[tokio::test]
    async fn a_provider_that_names_no_models_still_offers_its_default() {
        struct Bare;
        #[async_trait]
        impl Provider for Bare {
            fn name(&self) -> &str {
                "bare"
            }
            fn default_model(&self) -> &str {
                "only-one"
            }
            async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
                unimplemented!()
            }
        }
        assert_eq!(Bare.kind(), "bare");
        assert_eq!(Bare.id(), ProviderId::default_instance("bare"));
        assert_eq!(Bare.models().await, ["only-one"]);
        assert_eq!(Bare.model_display_name("only-one").await, None);
        // And readiness defaults to "fine" so a provider needing no login works.
        assert!(Bare.ready().is_ok());
    }

    #[tokio::test]
    async fn an_effort_refusal_tells_an_unavailable_catalog_from_a_missing_model_or_effort() {
        /// A catalog listing `listed`, or failing with `error`; counts list reads.
        struct Catalog {
            listed: Vec<&'static str>,
            error: Option<&'static str>,
            efforts_from_catalog: bool,
            reads: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl Provider for Catalog {
            fn name(&self) -> &str {
                "catalog"
            }
            fn default_model(&self) -> &str {
                "m"
            }
            async fn models(&self) -> Vec<String> {
                self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.listed.iter().map(|s| s.to_string()).collect()
            }
            fn catalog_error(&self) -> Option<String> {
                self.error.map(str::to_string)
            }
            fn efforts_from_catalog(&self) -> bool {
                self.efforts_from_catalog
            }
            async fn stream(&self, _: Request<'_>, _: &EventTx) -> anyhow::Result<Response> {
                unimplemented!()
            }
        }
        let catalog = |listed: Vec<&'static str>, error| Catalog {
            listed,
            error,
            efforts_from_catalog: true,
            reads: Default::default(),
        };
        let none = EffortOptions::default();
        let id = ProviderId::default_instance("catalog");

        // Offered levels answer it without reading the list.
        let offered = catalog(vec!["m"], None);
        let options = EffortOptions {
            levels: vec!["low".into(), "high".into()],
            default: None,
        };
        let refusal = EffortRefusal::explain(&offered, "m", &options).await;
        assert_eq!(
            refusal.message("effort `max`", &id, "m"),
            "effort `max` is not available for m (have: low|high)"
        );
        assert_eq!(offered.reads.load(std::sync::atomic::Ordering::SeqCst), 0);

        let failed = catalog(
            vec![],
            Some("catalog: 401 Unauthorized: revoked; sign in again"),
        );
        let refusal = EffortRefusal::explain(&failed, "m", &none).await;
        assert_eq!(
            refusal,
            EffortRefusal::CatalogUnavailable(
                "catalog: 401 Unauthorized: revoked; sign in again".into()
            )
        );
        assert_eq!(
            refusal.message("effort `max`", &id, "m"),
            "cannot check effort `max` for m: the catalog/default model catalog is \
             unavailable: catalog: 401 Unauthorized: revoked; sign in again"
        );
        assert_eq!(failed.reads.load(std::sync::atomic::Ordering::SeqCst), 0);

        let listed = catalog(vec!["a", "b"], None);
        assert_eq!(
            EffortRefusal::explain(&listed, "m", &none)
                .await
                .message("effort `max`", &id, "m"),
            "effort `max` is not available for m: the catalog/default model catalog does \
             not list m (have: a, b)"
        );

        // A failed list behind built-in efforts is not why there are none, and
        // its fallback cannot say the model is unlisted.
        let advisory = Catalog {
            efforts_from_catalog: false,
            ..catalog(vec!["fallback"], Some("catalog: 404 Not Found"))
        };
        assert_eq!(
            EffortRefusal::explain(&advisory, "m", &none).await,
            EffortRefusal::NotOffered { have: Vec::new() }
        );

        // A listed model, or a provider that lists nothing, offers no effort.
        for (provider, model) in [
            (catalog(vec!["a", "m"], None), "m"),
            (catalog(vec![], None), "x"),
        ] {
            assert_eq!(
                EffortRefusal::explain(&provider, model, &none).await,
                EffortRefusal::NotOffered { have: Vec::new() }
            );
        }
    }

    #[test]
    fn error_body_messages_are_redacted_before_they_are_cut() {
        let key = "sk-secret-key-value";
        let envelope = format!(r#"{{"error":{{"message":"bad key {key}"}}}}"#);
        assert_eq!(
            error_body_message(envelope.as_bytes(), &[key, ""]),
            "bad key [redacted]"
        );
        assert_eq!(
            error_body_message(br#"{"detail":{"message":"expired"}}"#, &[]),
            "expired"
        );
        assert_eq!(error_body_message(br#"{"detail":"gone"}"#, &[]), "gone");
        assert_eq!(error_body_message(b"  plain text \n", &[]), "plain text");
        // A secret straddling the cut is still removed whole.
        let long = format!("{}{key}", "x".repeat(ERROR_MESSAGE_CHARS - 5));
        let message = error_body_message(long.as_bytes(), &[key]);
        assert_eq!(message.chars().count(), ERROR_MESSAGE_CHARS);
        assert!(!message.contains("sk-se"), "{message}");
    }

    #[test]
    fn wire_tool_name_and_reverse_map_escape_reserved_and_nonconforming_names() {
        assert_eq!(wire_tool_name("bash"), "bash");
        let escaped = wire_tool_name("mcp.server/tool");
        assert!(escaped.starts_with("bruh__"));
        assert!(escaped.len() <= 64);
        assert_ne!(wire_tool_name(&escaped), escaped);

        let long_a = format!("{}_a", "x".repeat(70));
        let long_b = format!("{}_b", "x".repeat(70));
        assert_ne!(wire_tool_name(&long_a), wire_tool_name(&long_b));

        let req = Request {
            model: "m",
            system: "",
            items: &[Item::ToolCall {
                id: "1".into(),
                name: "old.tool".into(),
                args: "{}".into(),
                opaque: None,
            }],
            tools: &[ToolSpec {
                name: "mcp.server/tool".into(),
                description: String::new(),
                parameters: serde_json::json!({}),
            }],
            effort: None,
            output: Default::default(),
            conversation_id: None,
        };
        let map = tool_names(&req);
        assert_eq!(
            map.get(&wire_tool_name("old.tool")).map(String::as_str),
            Some("old.tool")
        );
        assert_eq!(
            map.get(&escaped).map(String::as_str),
            Some("mcp.server/tool")
        );
    }

    #[test]
    fn retry_helpers_parse_secs_and_inspect_error_chains() {
        assert_eq!(
            parse_retry_after_secs(" 42 "),
            Some(Duration::from_secs(42))
        );
        assert_eq!(parse_retry_after_secs("abc"), None);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let err = anyhow::Error::new(Interrupted::new(
            "test: failed",
            anyhow::anyhow!("boom"),
            true,
        ))
        .context("outer")
        .context(RetryDeadline::new("test", deadline));
        assert!(is_retryable_interrupted(&err));
        assert_eq!(retry_deadline(&err), Some(deadline));
    }
}
