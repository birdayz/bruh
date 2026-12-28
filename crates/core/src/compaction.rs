//! Pluggable conversation compaction.
//!
//! [`Compactor`] decides how base history is reduced. Installation through
//! [`crate::plugin::PluginHost`] selects one engine for automatic and manual
//! compaction. Core journals the accepted replacement and notifies record hooks
//! before assembling derived context. The trigger adapter is private.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::interceptor::{AuxiliaryRequest, InterceptorCx, ModelCall, ModelInterceptor, ModelNext};
use crate::item::{Item, MessageOrigin, Role};
use crate::provider::{JsonSchema, OutputOptions, Response, ToolChoice};
use serde::{Deserialize, Serialize};

const PROMPT: &str = "Summarize the earlier conversation for another model continuing the work. \
Preserve decisions, constraints, relevant paths, commands and their results, unresolved problems, \
and the current plan.";
const CHECKPOINT_PROMPT: &str = "Write a checkpoint of the earlier conversation for another model that \
continues the work with no other memory of it: it replaces everything except the latest user \
instruction and the most recent exchanges. Use these sections:\n\
1. Requirements: every explicit requirement and constraint of the task, verbatim where the wording \
matters (names, formats, limits, what must not change).\n\
2. State: what is done and how it was verified (the exact check and its result); what is changed \
but not yet verified; every file created or modified, with its path and what changed.\n\
3. Knowledge: facts that are expensive to rediscover: exact paths, identifiers, signatures, \
commands that work, and short verbatim excerpts of the code or output the next steps will need.\n\
4. Dead ends: approaches that failed and why, so they are not tried again.\n\
5. Next: the remaining steps in order, starting with the immediate next action.\n\
Be specific and dense: exact names and short excerpts, not narrative.";
const SUMMARY_CHARS: usize = 12_000;
const SUMMARY_REQUEST: &str = "Summarize the conversation above for another model continuing the work. Return only the summary.";
const TOOL_RESULT_LIMIT: usize = 2_000;
const TOOL_RESULT_PREVIEW: usize = 400;
const LEGACY_SUMMARY_PREFIX: &str = "Summary of the conversation before the latest user turn:\n\n";
const SUMMARY_PREFIX: &str =
    "Conversation checkpoint (earlier work, including completed steps of the current turn):\n\n";
const RECENT_ITEMS: usize = 32;
const RECENT_BYTES: usize = 32 * 1024;
const SUMMARY_BYTES: usize = 64 * 1024;
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(300);

/// The strategy selected for one compaction request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyName {
    #[default]
    Summary,
    Chunked,
    Mask,
}

/// The summarizer a strategy uses internally.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    #[default]
    Default,
    Chunked,
}

#[cfg(test)]
impl From<Engine> for StrategyName {
    fn from(engine: Engine) -> Self {
        match engine {
            Engine::Default => Self::Summary,
            Engine::Chunked => Self::Chunked,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub strategy: StrategyName,
    /// The global trigger: at most one of `trigger_percent` and
    /// `trigger_tokens`. Nothing set means 80%.
    ///
    /// Share of each limit (1–100), the model's max input tokens among them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_percent: Option<u64>,
    /// Measured input tokens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_tokens: Option<u64>,
    /// Triggers and strategy settings for a provider type, instance and/or
    /// model.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub overrides: Vec<Override>,
    #[serde(skip_serializing_if = "is_default")]
    pub strategies: StrategySettings,
    #[serde(skip_serializing_if = "is_default")]
    pub checkpoint: CheckpointSettings,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Options for each strategy, whether selected or not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StrategySettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<SummarySettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chunked: Option<SummarySettings>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mask: Option<MaskSettings>,
}

/// The summary instruction and output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SummarySettings {
    pub prompt: Prompt,
    pub chars: usize,
    pub structured_output: bool,
}

impl Default for SummarySettings {
    fn default() -> Self {
        Self {
            prompt: Prompt::default(),
            chars: SUMMARY_CHARS,
            structured_output: false,
        }
    }
}

/// The first pass that replaces large old tool results with previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaskSettings {
    /// Share of history (1–100) masking must free to skip the summary.
    pub min_freed_percent: u64,
    /// `null` allows masking only, without falling back to summarization.
    pub fallback: Option<MaskFallback>,
}

impl Default for MaskSettings {
    fn default() -> Self {
        Self {
            min_freed_percent: DEFAULT_MASK_MIN_FREED_PERCENT,
            fallback: Some(MaskFallback::default()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaskFallback {
    pub strategy: SummaryStrategy,
    pub summary: SummarySettings,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStrategy {
    #[default]
    Summary,
    Chunked,
}

impl SummaryStrategy {
    fn engine(self) -> Engine {
        match self {
            Self::Summary => Engine::Default,
            Self::Chunked => Engine::Chunked,
        }
    }
}

/// Checkpoint options shared by all strategies. An absent key inherits, an
/// explicit `null` disables, and a mapping enables with the given options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CheckpointSettings {
    #[serde(
        deserialize_with = "checkpoint_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub tail: Option<Option<TailSettings>>,
    #[serde(
        deserialize_with = "checkpoint_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reattach: Option<Option<ReattachSettings>>,
    #[serde(
        deserialize_with = "checkpoint_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_ledger: Option<Option<Enabled>>,
    #[serde(
        deserialize_with = "checkpoint_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub transcript: Option<Option<Enabled>>,
}

fn checkpoint_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// A strategy addition that has no settings of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Enabled {}

/// Recent history kept verbatim after the checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TailSettings {
    pub items: usize,
    pub bytes: usize,
}

impl Default for TailSettings {
    fn default() -> Self {
        Self {
            items: RECENT_ITEMS,
            bytes: RECENT_BYTES,
        }
    }
}

/// Recently modified local files appended to the checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReattachSettings {
    pub bytes: usize,
    pub file_bytes: usize,
}

impl Default for ReattachSettings {
    fn default() -> Self {
        Self {
            bytes: 32 * 1024,
            file_bytes: DEFAULT_REATTACH_FILE_BYTES,
        }
    }
}

/// The summary instruction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Prompt {
    /// Decisions, constraints, paths, commands, problems and the plan.
    #[default]
    Default,
    /// Sections for the requirements, verified and unverified state,
    /// knowledge needed verbatim, dead ends and the next steps.
    Checkpoint,
}

/// The built-in strategies' settings for one request, every field resolved:
/// what the summarizer is asked for, how much recent history stays verbatim,
/// what grounds the checkpoint, and whether masking comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shape {
    summary_engine: Option<Engine>,
    pub prompt: Prompt,
    pub structured_output: bool,
    pub summary_chars: usize,
    pub tail_items: usize,
    pub tail_bytes: usize,
    pub file_ledger: bool,
    pub reattach_bytes: usize,
    pub reattach_file_bytes: usize,
    pub transcript: bool,
    pub mask: bool,
    pub mask_min_freed_percent: u64,
}

impl Default for Shape {
    fn default() -> Self {
        Strategy::default().shape()
    }
}

impl Shape {
    fn prompt(&self) -> String {
        let chars = self.summary_chars;
        match self.prompt {
            Prompt::Default => {
                format!("{PROMPT} Be concise (under {chars} characters). Return only the summary.")
            }
            Prompt::Checkpoint => format!(
                "{CHECKPOINT_PROMPT} Stay under {chars} characters. Return only the checkpoint."
            ),
        }
    }

    /// Whether this reads [`InterceptorCx::grounding`].
    fn grounded(&self) -> bool {
        self.file_ledger || self.reattach_bytes > 0 || self.transcript
    }
}

/// The longest summary that may be asked for: a checkpoint over
/// `SUMMARY_BYTES / 2` is refused, and characters may take several bytes.
const MAX_SUMMARY_CHARS: usize = 24_000;
const DEFAULT_REATTACH_FILE_BYTES: usize = 12 * 1024;
/// Reattached files are appended after the summary's own size check, so they
/// have a bound of their own.
const MAX_REATTACH_BYTES: usize = SUMMARY_BYTES;
const DEFAULT_MASK_MIN_FREED_PERCENT: u64 = 30;

/// One scope's selection and option blocks, before inheritance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Strategy {
    name: Option<StrategyName>,
    strategies: StrategySettings,
    checkpoint: CheckpointSettings,
}

impl Strategy {
    fn is_empty(&self) -> bool {
        is_default(self)
    }

    fn validate(&self, at: &str) -> Result<()> {
        let strategies = self.strategies;
        for (name, summary) in [
            ("summary", strategies.summary),
            ("chunked", strategies.chunked),
            (
                "mask.fallback.summary",
                strategies
                    .mask
                    .and_then(|mask| mask.fallback)
                    .map(|fallback| fallback.summary),
            ),
        ] {
            if let Some(summary) = summary {
                anyhow::ensure!(
                    (1..=MAX_SUMMARY_CHARS).contains(&summary.chars),
                    "{at}.strategies.{name}.chars must be 1..={MAX_SUMMARY_CHARS}, not {}",
                    summary.chars,
                );
            }
        }
        if let Some(mask) = strategies.mask {
            anyhow::ensure!(
                (1..=100).contains(&mask.min_freed_percent),
                "{at}.strategies.mask.min_freed_percent must be 1..=100, not {}",
                mask.min_freed_percent,
            );
        }
        if let Some(tail) = self.checkpoint.tail.flatten() {
            anyhow::ensure!(
                tail.items > 0,
                "{at}.checkpoint.tail.items must be positive"
            );
            anyhow::ensure!(
                tail.bytes > 0,
                "{at}.checkpoint.tail.bytes must be positive"
            );
        }
        if let Some(reattach) = self.checkpoint.reattach.flatten() {
            anyhow::ensure!(
                (1..=MAX_REATTACH_BYTES).contains(&reattach.bytes),
                "{at}.checkpoint.reattach.bytes must be 1..={MAX_REATTACH_BYTES}, not {}",
                reattach.bytes,
            );
            anyhow::ensure!(
                reattach.file_bytes > 0,
                "{at}.checkpoint.reattach.file_bytes must be positive"
            );
        }
        Ok(())
    }

    /// Inherit whole blocks, never individual fields within a block.
    fn over(self, wider: Strategy) -> Strategy {
        Strategy {
            name: self.name.or(wider.name),
            strategies: StrategySettings {
                summary: self.strategies.summary.or(wider.strategies.summary),
                chunked: self.strategies.chunked.or(wider.strategies.chunked),
                mask: self.strategies.mask.or(wider.strategies.mask),
            },
            checkpoint: CheckpointSettings {
                tail: self.checkpoint.tail.or(wider.checkpoint.tail),
                reattach: self.checkpoint.reattach.or(wider.checkpoint.reattach),
                file_ledger: self.checkpoint.file_ledger.or(wider.checkpoint.file_ledger),
                transcript: self.checkpoint.transcript.or(wider.checkpoint.transcript),
            },
        }
    }

    fn shape(self) -> Shape {
        let name = self.name.unwrap_or_default();
        let mask = self.strategies.mask.unwrap_or_default();
        let (engine, summary) = match name {
            StrategyName::Summary => (
                Some(Engine::Default),
                self.strategies.summary.unwrap_or_default(),
            ),
            StrategyName::Chunked => (
                Some(Engine::Chunked),
                self.strategies.chunked.unwrap_or_default(),
            ),
            StrategyName::Mask => match mask.fallback {
                Some(fallback) => (Some(fallback.strategy.engine()), fallback.summary),
                None => (None, SummarySettings::default()),
            },
        };
        let tail = self
            .checkpoint
            .tail
            .unwrap_or_else(|| Some(TailSettings::default()));
        let reattach = self.checkpoint.reattach.flatten();
        Shape {
            summary_engine: engine,
            prompt: summary.prompt,
            structured_output: summary.structured_output,
            summary_chars: summary.chars,
            tail_items: tail.map_or(0, |tail| tail.items),
            tail_bytes: tail.map_or(0, |tail| tail.bytes),
            file_ledger: self.checkpoint.file_ledger.flatten().is_some(),
            reattach_bytes: reattach.map_or(0, |reattach| reattach.bytes),
            reattach_file_bytes: reattach
                .map_or(DEFAULT_REATTACH_FILE_BYTES, |reattach| reattach.file_bytes),
            transcript: self.checkpoint.transcript.flatten().is_some(),
            mask: name == StrategyName::Mask,
            mask_min_freed_percent: mask.min_freed_percent,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        self.settings().trigger("compaction")?;
        let mut seen = std::collections::BTreeSet::new();
        for (i, entry) in self.overrides.iter().enumerate() {
            let at = format!("compaction.overrides[{i}]");
            anyhow::ensure!(
                !entry.provider.kind.is_empty(),
                "{at}.provider.type must not be empty"
            );
            anyhow::ensure!(
                entry.provider.name.as_deref() != Some("") && entry.model.as_deref() != Some(""),
                "{at}: a provider name or model, when given, must not be empty"
            );
            anyhow::ensure!(
                entry.settings().trigger(&at)?.is_some() || !entry.strategy().is_empty(),
                "{at} sets nothing: give a trigger or a strategy setting"
            );
            entry.strategy().validate(&at)?;
            anyhow::ensure!(
                seen.insert((&entry.provider.kind, &entry.provider.name, &entry.model)),
                "{at} repeats an earlier entry's provider and model"
            );
        }
        self.strategy().validate("compaction")?;
        Ok(())
    }

    /// The strategy settings of every scope, resolved per request like the
    /// triggers.
    pub fn strategies(&self) -> Strategies {
        Strategies {
            global: self.strategy(),
            overrides: self
                .overrides
                .iter()
                .filter(|entry| !entry.strategy().is_empty())
                .map(|entry| (entry.clone(), entry.strategy()))
                .collect(),
        }
    }

    fn strategy(&self) -> Strategy {
        Strategy {
            name: Some(self.strategy),
            strategies: self.strategies,
            checkpoint: self.checkpoint,
        }
    }

    /// Everything that decides when this configuration compacts, validated.
    pub fn triggers(&self) -> Triggers {
        let resolved = |settings: TriggerSettings| settings.trigger("").ok().flatten();
        Triggers {
            global: resolved(self.settings()),
            overrides: self
                .overrides
                .iter()
                .filter_map(|entry| Some((entry.clone(), resolved(entry.settings())?)))
                .collect(),
        }
    }

    fn settings(&self) -> TriggerSettings {
        TriggerSettings {
            trigger_percent: self.trigger_percent,
            trigger_tokens: self.trigger_tokens,
        }
    }
}

/// One trigger as configured: at most one of a percentage and a token count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TriggerSettings {
    trigger_percent: Option<u64>,
    trigger_tokens: Option<u64>,
}

impl TriggerSettings {
    /// The trigger these settings name, `None` when they name none, or an
    /// error when they name more than one or a value out of range.
    fn trigger(&self, at: &str) -> Result<Option<Trigger>> {
        let trigger = match (self.trigger_percent, self.trigger_tokens) {
            (None, None) => None,
            (Some(percent), None) => Some(Trigger::Percent(percent)),
            (None, Some(tokens)) => Some(Trigger::Tokens(tokens)),
            (Some(_), Some(_)) => {
                anyhow::bail!("{at}: set trigger_percent or trigger_tokens, not both")
            }
        };
        if let Some(trigger) = trigger {
            trigger
                .validate()
                .map_err(|error| anyhow::anyhow!("{at}: {error}"))?;
        }
        Ok(trigger)
    }
}

/// A trigger and/or strategy settings for the provider type `provider.type`,
/// narrowed to one instance
/// by `provider.name` and/or to one model by `model`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    pub provider: ProviderMatch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_percent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy: Option<StrategyName>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub strategies: StrategySettings,
    #[serde(default, skip_serializing_if = "is_default")]
    pub checkpoint: CheckpointSettings,
}

impl Override {
    fn strategy(&self) -> Strategy {
        Strategy {
            name: self.strategy,
            strategies: self.strategies,
            checkpoint: self.checkpoint,
        }
    }

    fn settings(&self) -> TriggerSettings {
        TriggerSettings {
            trigger_percent: self.trigger_percent,
            trigger_tokens: self.trigger_tokens,
        }
    }

    fn matches(&self, provider: &crate::provider::ProviderId, model: &str) -> bool {
        self.provider.kind == provider.kind
            && self
                .provider
                .name
                .as_ref()
                .is_none_or(|n| *n == provider.name)
            && self.model.as_ref().is_none_or(|m| m == model)
    }

    /// A model entry beats a provider entry; naming the instance breaks ties.
    fn specificity(&self) -> (bool, bool) {
        (self.model.is_some(), self.provider.name.is_some())
    }
}

/// A provider type, and optionally one of its instances.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderMatch {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// All the trigger configuration of one compactor generation, resolved per
/// request for the provider instance and model it calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Triggers {
    global: Option<Trigger>,
    overrides: Vec<(Override, Trigger)>,
}

impl Triggers {
    /// The same trigger for every provider and model.
    pub fn fixed(trigger: Trigger) -> Self {
        Triggers {
            global: Some(trigger),
            overrides: Vec::new(),
        }
    }

    /// The most specific setting that applies: a model entry, then a provider
    /// entry, then the global setting, then 80%.
    pub fn resolve(&self, provider: &crate::provider::ProviderId, model: &str) -> Trigger {
        self.overrides
            .iter()
            .filter(|(entry, _)| entry.matches(provider, model))
            .max_by_key(|(entry, _)| entry.specificity())
            .map(|(_, trigger)| *trigger)
            .or(self.global)
            .unwrap_or_default()
    }
}

/// All the strategy configuration of one compactor generation: a pure value,
/// resolved per request for the provider instance and model it calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Strategies {
    global: Strategy,
    overrides: Vec<(Override, Strategy)>,
}

impl Strategies {
    /// The selector and each whole option block come from the most specific
    /// matching entry that sets them, then the global section. Fields omitted
    /// from a replacement block use that block's defaults.
    pub fn resolve(&self, provider: &crate::provider::ProviderId, model: &str) -> Shape {
        let mut matching: Vec<_> = self
            .overrides
            .iter()
            .filter(|(entry, _)| entry.matches(provider, model))
            .collect();
        matching.sort_by_key(|(entry, _)| entry.specificity());
        matching
            .into_iter()
            .fold(self.global, |wider, (_, narrower)| narrower.over(wider))
            .shape()
    }

    /// Whether any scope reads [`InterceptorCx::grounding`].
    fn grounded(&self) -> bool {
        std::iter::once(&self.global)
            .chain(self.overrides.iter().map(|(_, strategy)| strategy))
            .any(|strategy| strategy.over(self.global).shape().grounded())
    }
}

/// Percentage of each limit at which automatic compaction runs by default.
pub const DEFAULT_TRIGGER_PERCENT: u64 = 80;

/// The latest any trigger fires, as a percentage of its limit: the summary
/// request reads the whole context plus the last step's growth, then writes
/// the summary, and all of it has to fit the window.
pub const CEILING_PERCENT: u64 = 90;

/// When automatic compaction runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// At this percentage of each limit: the window, image count, request size.
    Percent(u64),
    /// Once the measured input reaches this many tokens; the request limits at
    /// the default percentage.
    Tokens(u64),
}

impl Trigger {
    pub fn validate(&self) -> Result<()> {
        match *self {
            Trigger::Percent(percent) => anyhow::ensure!(
                (1..=100).contains(&percent),
                "trigger_percent must be 1..=100, not {percent}"
            ),
            Trigger::Tokens(tokens) => {
                anyhow::ensure!(tokens > 0, "trigger_tokens must be positive")
            }
        }
        Ok(())
    }
}

impl Default for Trigger {
    fn default() -> Self {
        Trigger::Percent(DEFAULT_TRIGGER_PERCENT)
    }
}

/// The result of an explicit compaction request.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Compacted {
        before: usize,
        after: usize,
        /// Replacement items inserted before the verbatim suffix retained from
        /// the old history. Frontends may show these without knowing which
        /// compactor produced them.
        introduced: Vec<Item>,
    },
    NothingToCompact,
}

/// One replaceable compaction strategy.
#[async_trait]
pub trait Compactor: Send {
    /// Return replacement history, or `None` when this history cannot usefully
    /// be reduced. Thresholds belong to the interceptor, not the engine.
    async fn compact(
        &mut self,
        history: &[Item],
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>>;

    /// [`compact`](Self::compact) with the built-in strategies' settings
    /// resolved for this request's provider and model. An engine that takes
    /// no settings ignores them.
    async fn compact_with(
        &mut self,
        history: &[Item],
        shape: &Shape,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let _ = shape;
        self.compact(history, cx).await
    }
}

/// What an agent builds its engine from: the engine kind and its output
/// policy. No other compaction setting is an engine input: triggers and
/// strategies are resolved per request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineSettings {
    pub engine: Engine,
    pub structured_output: bool,
}

impl EngineSettings {
    pub(crate) fn build(self) -> Box<dyn Compactor> {
        match self.engine {
            Engine::Default => Box::new(LlmCompactor {
                structured_output: self.structured_output,
            }),
            Engine::Chunked => Box::new(ChunkedCompactor {
                structured_output: self.structured_output,
                ..Default::default()
            }),
        }
    }
}

/// One managed compaction generation: a pure value, when compaction runs,
/// how and with which strategy. Each agent builds and owns its engine
/// (see [`SharedCompactor`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    triggers: Triggers,
    strategies: Strategies,
}

impl Instance {
    pub fn triggers(&self) -> &Triggers {
        &self.triggers
    }

    /// Whether the engine reads [`InterceptorCx::grounding`], so the agent
    /// keeps the file ledger only when it is used.
    pub fn wants_grounding(&self) -> bool {
        self.strategies.grounded()
    }

}

/// One agent's engine and the settings it was built for; `None` for an
/// engine its installation supplied, which is never replaced.
struct EngineSlot {
    built_for: Option<EngineSettings>,
    engine: Box<dyn Compactor>,
}

/// One agent's compaction: the managed generations it pins, shared with the
/// other agents of its conversation, and the engine it alone owns. Clones
/// (the interceptor's and the agent's) share that engine; each installation
/// ([`crate::plugin::PluginHost::managed_compactor`]) gets its own.
#[derive(Clone)]
pub(crate) struct SharedCompactor {
    generations: crate::managed::Managed<Instance>,
    engine: std::sync::Arc<Mutex<Option<EngineSlot>>>,
}

impl SharedCompactor {
    /// An agent's compaction over managed generations: its engine is built
    /// when it first compacts.
    pub(crate) fn managed(generations: crate::managed::Managed<Instance>) -> Self {
        SharedCompactor {
            generations,
            engine: Default::default(),
        }
    }

    /// An installation's own engine with a fixed trigger.
    pub(crate) fn new(compactor: impl Compactor + 'static, trigger: Trigger) -> Self {
        SharedCompactor {
            generations: crate::managed::Managed::fixed(Instance {
                triggers: Triggers::fixed(trigger),
                strategies: Strategies::default(),
            }),
            engine: std::sync::Arc::new(Mutex::new(Some(EngineSlot {
                built_for: None,
                engine: Box::new(compactor),
            }))),
        }
    }

    pub(crate) async fn compact(
        &self,
        history: &[Item],
        provider: &crate::provider::ProviderId,
        model: &str,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let instance = self.generations.pin()?;
        self.compact_with(&instance, history, provider, model, cx)
            .await
    }

    /// Compact with this agent's engine for `instance`. The engine, and with
    /// it its resumable state, is replaced only when the engine settings
    /// differ from the ones it was built for, and only here, before a
    /// compaction starts.
    async fn compact_with(
        &self,
        instance: &Instance,
        history: &[Item],
        provider: &crate::provider::ProviderId,
        model: &str,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let shape = instance.strategies.resolve(provider, model);
        let engine = EngineSettings {
            structured_output: shape.structured_output,
            engine: shape.summary_engine.unwrap_or_default(),
        };
        let mut slot = self.engine.lock().await;
        let current = slot
            .as_ref()
            .is_some_and(|slot| slot.built_for.is_none_or(|built| built == engine));
        if !current {
            *slot = Some(EngineSlot {
                built_for: Some(engine),
                engine: engine.build(),
            });
        }
        let slot = slot.as_mut().expect("the engine was just built");
        slot.engine.compact_with(history, &shape, cx).await
    }

    pub(crate) fn wants_grounding(&self) -> bool {
        self.generations
            .pin()
            .is_ok_and(|instance| instance.wants_grounding())
    }

    /// The trigger for the provider instance and model this call goes to.
    #[cfg(test)]
    fn trigger(&self, call: &ModelCall) -> Result<Trigger> {
        Ok(self
            .generations
            .pin()?
            .triggers
            .resolve(&call.provider, &call.model))
    }
}

/// Adapts any [`Compactor`] to the model-interceptor seam.
pub(crate) struct CompactorInterceptor {
    compactor: SharedCompactor,
}

impl CompactorInterceptor {
    #[cfg(test)]
    fn new(compactor: impl Compactor + 'static) -> Self {
        Self::with_trigger(compactor, Trigger::default())
    }

    #[cfg(test)]
    fn with_trigger(compactor: impl Compactor + 'static, trigger: Trigger) -> Self {
        CompactorInterceptor {
            compactor: SharedCompactor::new(compactor, trigger),
        }
    }

    pub(crate) fn shared(compactor: SharedCompactor) -> Self {
        CompactorInterceptor { compactor }
    }

    #[cfg(test)]
    fn should_compact(&self, call: &ModelCall) -> bool {
        should_compact(call, &call.history, self.compactor.trigger(call).unwrap())
    }
}

/// Whether `trigger` fires for this call, never later than the ceiling: a
/// percentage above it is taken as the ceiling, and a token count is clamped
/// to the ceiling's share of the window when the window is known.
fn should_compact(call: &ModelCall, history: &[Item], trigger: Trigger) -> bool {
    let levels = levels(call, history);
    match trigger {
        Trigger::Percent(percent) => {
            let percent = percent.min(CEILING_PERCENT);
            levels.iter().any(|level| level.reaches(percent))
        }
        Trigger::Tokens(tokens) => {
            let ceiling = levels[0]
                .limit
                .map(|window| u128::from(window) * u128::from(CEILING_PERCENT) / 100);
            let tokens = ceiling.map_or(u128::from(tokens), |c| c.min(u128::from(tokens)));
            levels[0]
                .used
                .is_some_and(|used| u128::from(used) >= tokens)
                || levels[1..]
                    .iter()
                    .any(|level| level.reaches(DEFAULT_TRIGGER_PERCENT))
        }
    }
}

/// One quantity a request must keep under its provider's limit.
#[derive(Clone, Copy)]
struct Level {
    name: &'static str,
    used: Option<u64>,
    limit: Option<u64>,
}

impl Level {
    fn reaches(self, percent: u64) -> bool {
        let (Some(used), Some(limit)) = (self.used, self.limit) else {
            return false;
        };
        limit > 0 && u128::from(used) * 100 >= u128::from(limit) * u128::from(percent)
    }
}

fn image_count(items: &[Item]) -> u64 {
    items
        .iter()
        .map(|item| match item {
            Item::ToolResult { images, .. } => images.len() as u64,
            _ => 0,
        })
        .sum()
}

/// Everything automatic compaction watches, the token level first: the last
/// measured input against the window, and the request about to be sent against the provider's request
/// limits. The request levels are counted from this call, so unlike the token
/// level they are never stale.
fn levels(call: &ModelCall, history: &[Item]) -> [Level; 3] {
    let info = call.model_info;
    [
        Level {
            name: "context",
            used: info.last_input_tokens,
            limit: info.context_window,
        },
        Level {
            name: "image count",
            used: Some(image_count(history)),
            limit: info.request_limits.images,
        },
        Level {
            name: "request size",
            used: Some(request_bytes_of(
                &call.model,
                &call.system,
                history,
                &call.tools,
            )),
            limit: info.request_limits.bytes,
        },
    ]
}

/// What the request will weigh on the wire, near enough: history as it
/// serializes plus the image data its serialization leaves out, the system
/// prompt and the tool definitions.
///
/// A provider-native payload minted for another model is not replayed — a
/// provider demotes foreign reasoning to its text — so it does not count.
/// Counting another provider's encrypted reasoning made a session switched
/// mid-way measure half again its real size; without it, every session in the lab was
/// within 2.1% of the body actually sent in that sample. Matched by model
/// rather than provider name, so a payload tagged under a provider's former
/// name still counts.
#[cfg(test)]
fn request_bytes(call: &ModelCall) -> u64 {
    request_bytes_of(&call.model, &call.system, &call.history, &call.tools)
}

pub(crate) fn request_bytes_of(
    model: &str,
    system: &str,
    items: &[Item],
    tools: &[crate::provider::ToolSpec],
) -> u64 {
    let history: usize = items
        .iter()
        .map(|item| {
            let foreign = item
                .opaque()
                .filter(|opaque| opaque.model != model)
                .map_or(0, crate::item::json_bytes);
            item_bytes(item).saturating_sub(foreign)
        })
        .sum();
    let tools: usize = tools
        .iter()
        .map(|tool| tool.name.len() + tool.description.len() + tool.parameters.to_string().len())
        .sum();
    (system.len() + history + tools) as u64
}

/// The ordinary send's final size estimate, with JSON escaping and framing
/// headroom. The routine trigger already reserves a percentage of the limit.
/// This is not a provider serialization; only the image count is exact here.
fn fitted_request_bytes(
    model: &str,
    system: &str,
    items: &[Item],
    tools: &[crate::provider::ToolSpec],
    images: u64,
) -> u64 {
    use crate::item::json_bytes;
    let escaping = json_bytes(&system) - system.len()
        + tools
            .iter()
            .map(|tool| {
                json_bytes(&tool.name) - tool.name.len() + json_bytes(&tool.description)
                    - tool.description.len()
            })
            .sum::<usize>();
    let framing = 1024 + 128 * (items.len() as u64 + tools.len() as u64 + images);
    request_bytes_of(model, system, items, tools) + escaping as u64 + framing
}

/// How much of a request limit an auxiliary request may fill: the estimate is
/// within a few percent of the wire, and over it rather than under.
const AUXILIARY_PERCENT: u64 = 95;

/// Leave the oldest images out of an auxiliary request until it fits the
/// provider's request limits, saying so where each one was.
///
/// The conversation never loses an image to a limit; compaction keeps it under
/// them instead. But one step can carry history past a limit — a model reading
/// two dozen large images at once — and the default engine summarizes by
/// resending the conversation, so its request would break the same limit and
/// every retry with it: a session that can neither continue nor compact. A
/// summary request is a one-off view, so trimming it costs nothing later, and
/// the summarizer still reads every word that came with the images it does not
/// see.
pub(crate) fn fit_auxiliary(
    mut items: Vec<Item>,
    model: &str,
    system: &str,
    tools: &[crate::provider::ToolSpec],
    limits: crate::provider::RequestLimits,
) -> Vec<Item> {
    let target = |limit: Option<u64>| limit.map(|l| l * AUXILIARY_PERCENT / 100);
    let (images_max, bytes_max) = (target(limits.images), target(limits.bytes));
    let mut images = image_count(&items);
    let mut bytes = request_bytes_of(model, system, &items, tools);
    let fits = |images: u64, bytes: u64| {
        images_max.is_none_or(|max| images <= max) && bytes_max.is_none_or(|max| bytes <= max)
    };
    const NOTE: &str = "\n[an image was here; left out of this request to fit the provider's \
                        request limits]";
    for item in &mut items {
        if fits(images, bytes) {
            break;
        }
        let Item::ToolResult {
            images: carried,
            output,
            ..
        } = item
        else {
            continue;
        };
        while !carried.is_empty() && !fits(images, bytes) {
            let image = carried.remove(0);
            images -= 1;
            bytes = bytes.saturating_sub(image.data.len() as u64) + NOTE.len() as u64;
            output.make_mut().push_str(NOTE);
        }
    }
    items
}

/// Apply whole-request limits to the fitted ordinary request, not the history.
/// Count is enforced by omitting tool images; the byte estimate can only stop
/// an oversized send.
pub(crate) fn fit_ordinary_request(
    items: &mut [Item],
    model: &str,
    system: &str,
    tools: &[crate::provider::ToolSpec],
    limits: crate::provider::RequestLimits,
) -> Result<u64> {
    if limits.images.is_none() && limits.bytes.is_none() {
        return Ok(0);
    }
    let count = image_count(items);
    let omitted = match limits.images {
        Some(max) if count > max => omit_ordinary_images(items, count, max),
        _ => 0,
    };
    if limits
        .bytes
        .is_some_and(|max| fitted_request_bytes(model, system, items, tools, count - omitted) > max)
    {
        anyhow::bail!(
            "request still exceeds the request size limit; split the latest input/tool output"
        );
    }
    Ok(omitted)
}

fn omit_ordinary_images(items: &mut [Item], count: u64, max: u64) -> u64 {
    // Replay the cuts from history, not from a mutable counter. On crossing
    // the limit, drop enough to return to the default trigger's share. The
    // same oldest prefix stays omitted until the next crossing.
    let target = (u128::from(max) * u128::from(DEFAULT_TRIGGER_PERCENT) / 100) as u64;
    let batch = max - target + 1;
    let omitted = (count - max).div_ceil(batch) * batch;
    let mut left = omitted;
    for item in items.iter_mut() {
        if left == 0 {
            break;
        }
        if let Item::ToolResult { images, output, .. } = item {
            let drop = left.min(images.len() as u64);
            if drop > 0 {
                images.drain(..drop as usize);
                output.make_mut().push_str(&format!(
                    "\n[images omitted: {drop}; provider request limit. Re-read the files if needed.]"
                ));
                left -= drop;
            }
        }
    }
    debug_assert_eq!(left, 0);
    debug_assert!(image_count(items) <= max);
    omitted
}

#[async_trait]
impl ModelInterceptor for CompactorInterceptor {
    async fn intercept(
        &mut self,
        mut call: ModelCall,
        next: &mut dyn ModelNext,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        // Measured as it will be sent: each image fitted to this provider.
        let sent = crate::images::fitted_view(
            call.history.as_slice().into(),
            call.model_info.request_limits,
        )
        .await;
        // One generation for the decision and the compaction it starts: a
        // reload meanwhile applies from the next step.
        let instance = self.compactor.generations.pin()?;
        let trigger = instance.triggers.resolve(&call.provider, &call.model);
        if should_compact(&call, &sent, trigger) {
            let history = self
                .compactor
                .compact_with(&instance, &call.history, &call.provider, &call.model, cx)
                .await
                .context("automatic compaction failed")?
                .filter(|history| history != &call.history);
            if let Some(history) = history {
                call.history = history;
            } else {
                let [context, _, bytes] = levels(&call, &sent);
                let count_overflows = call
                    .model_info
                    .request_limits
                    .images
                    .is_some_and(|max| image_count(&sent) > max);
                let blocking = if context.reaches(100) {
                    Some(context)
                } else if !count_overflows && bytes.reaches(100) {
                    Some(bytes)
                } else {
                    None
                };
                if let Some(level) = blocking {
                    anyhow::bail!(
                        "automatic compaction could not reduce history at the {} limit; \
                         reduce the latest input/tool output or start a new session",
                        level.name
                    );
                }
            }
        }
        next.run(call).await
    }
}

/// Install the default compaction strategy through the same host as other plugins.
pub fn install(host: &mut crate::plugin::PluginHost) -> Result<()> {
    install_with_config(host, Config::default())
}

pub fn install_with_config(host: &mut crate::plugin::PluginHost, config: Config) -> Result<()> {
    config.validate()?;
    host.managed_compactor(crate::managed::Managed::fixed(build(config)))
}

/// Pure construction from one configuration snapshot, validated by
/// [`Config::validate`]. Reload is runtime-owned.
pub fn build(config: Config) -> Instance {
    Instance {
        triggers: config.triggers(),
        strategies: config.strategies(),
    }
}

/// One generation over the unchanged current conversation plus a summary request.
/// No size-based routing or fallback to a different compactor.
#[derive(Default)]
pub struct LlmCompactor {
    structured_output: bool,
}

#[async_trait]
impl Compactor for LlmCompactor {
    async fn compact(
        &mut self,
        history: &[Item],
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.compact_with(history, &Shape::default(), cx).await
    }

    async fn compact_with(
        &mut self,
        history: &[Item],
        shape: &Shape,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let Some((user_at, tail_at)) = compaction_boundary(history, shape) else {
            return Ok(None);
        };
        if shape.mask
            && let Some(masked) = mask(history, tail_at, shape.mask_min_freed_percent)
        {
            return Ok(Some(masked));
        }
        if shape.summary_engine.is_none() {
            return Ok(None);
        }
        let mut request = cx
            .conversation()
            .cloned()
            .context("default compactor requires the current conversation request")?;
        request.purpose = "compaction".into();
        // The conversation's effort stays: it is part of the cached prefix.
        // Without it, a turn at effort max had its summary request miss the
        // whole message cache and write the context again.
        request.output = summary_output(self.structured_output, cx)?;
        let format_instruction = if self.structured_output {
            "Return a JSON object with the summary field."
        } else {
            "Return only the summary text."
        };
        let prompt = shape.prompt();
        request.items.push(Item::user(format!(
            "{prompt}\nDo not continue the task or call tools. The latest user instruction and \
             recent exchanges will also be retained verbatim. {format_instruction}"
        )));
        let bytes = request.items.iter().map(item_bytes).sum();
        cx.progress("compaction", 0, bytes);
        let summary = request_summary(request, cx).await?;
        cx.progress("compaction", bytes, bytes);
        let summary = ground(summary, &history[..tail_at], shape, cx.grounding().cloned()).await;
        Ok(Some(replacement(history, user_at, tail_at, summary)))
    }
}

/// The built-in hybrid strategy: deterministically bound old tool output, ask
/// the model for a checkpoint of the old prefix, and retain the latest user
/// input plus a bounded, exchange-aligned recent suffix.
#[derive(Default)]
pub struct ChunkedCompactor {
    structured_output: bool,
    pending: Option<SummaryProgress>,
}

struct SummaryProgress {
    transcript: String,
    completed: usize,
    checkpoint: String,
}

#[async_trait]
impl Compactor for ChunkedCompactor {
    async fn compact(
        &mut self,
        history: &[Item],
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.compact_with(history, &Shape::default(), cx).await
    }

    async fn compact_with(
        &mut self,
        history: &[Item],
        shape: &Shape,
        cx: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let Some((user_at, tail_at)) = compaction_boundary(history, shape) else {
            self.pending = None;
            return Ok(None);
        };
        if shape.mask
            && let Some(masked) = mask(history, tail_at, shape.mask_min_freed_percent)
        {
            self.pending = None;
            return Ok(Some(masked));
        }
        if shape.summary_engine.is_none() {
            self.pending = None;
            return Ok(None);
        }
        let summary = self.summarize(&history[..tail_at], shape, cx).await?;
        let summary = ground(summary, &history[..tail_at], shape, cx.grounding().cloned()).await;
        Ok(Some(replacement(history, user_at, tail_at, summary)))
    }
}

fn compaction_boundary(history: &[Item], shape: &Shape) -> Option<(usize, usize)> {
    let user_at = latest_user(history)?;
    let tail_at = recent_tail_within(history, shape.tail_items, shape.tail_bytes).max(user_at);
    // Keep the instruction and newest exchange, not an unbounded tool loop.
    history[..tail_at]
        .iter()
        .enumerate()
        .any(|(i, item)| i != user_at && !is_checkpoint(item))
        .then_some((user_at, tail_at))
}

/// What the session's tools did, as the agent saw it: the input to
/// [`Shape`]'s file ledger, reattached files and transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grounding {
    /// A local directory the model can read, for the transcript file.
    pub scratchpad: Option<std::path::PathBuf>,
    /// Files touched through the file tools, ordered by their last touch.
    pub files: Vec<FileTouch>,
    /// Direct file tool calls whose result (which says where they ran) has
    /// not been scanned yet: id, tool name, path.
    pending: Vec<(String, String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTouch {
    /// Absolute when the session knew its working directory.
    pub path: String,
    /// Written or edited at least once, not only read.
    pub modified: bool,
    /// On this machine, so its current content can be read here.
    pub local: bool,
}

impl Grounding {
    /// Record the file tool calls of journal records, direct and nested in
    /// a script; relative local paths are taken against `cwd`. Where a call
    /// ran is read from its record: a nested call's `computer`, a direct
    /// call's result metadata (so calls routed to an attached computer count
    /// as remote whether or not they named it).
    pub fn scan(&mut self, records: &[crate::session::SessionRecord], cwd: &std::path::Path) {
        use crate::session::SessionRecord;
        let resolve = |path: &str| {
            crate::execution::normalize_path(&cwd.join(path))
                .display()
                .to_string()
        };
        let is_local = |computer: Option<&str>| computer.is_none_or(|c| c == "local");
        for record in records {
            match record {
                SessionRecord::Item(Item::ToolCall { id, name, args, .. }) => {
                    if let Some(path) = argument_path(args) {
                        self.pending.push((id.clone(), name.clone(), path));
                    }
                }
                SessionRecord::Item(Item::ToolResult { id, metadata, .. }) => {
                    if let Some(at) = self.pending.iter().position(|(call, ..)| call == id) {
                        let (_, name, path) = self.pending.remove(at);
                        let local = is_local(metadata.computer.as_deref());
                        let path = if local { resolve(&path) } else { path };
                        self.touch(&name, path, local);
                    }
                }
                SessionRecord::Execution(trace) => {
                    for call in &trace.calls {
                        let local = is_local(call.computer.as_deref());
                        if let Some(path) = argument_path(&call.arguments) {
                            let path = if local { resolve(&path) } else { path };
                            self.touch(&call.name, path, local);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Record one file tool call. `name` is the tool's (or a script's nested
    /// call's) name; other tools are ignored.
    pub fn touch(&mut self, name: &str, path: String, local: bool) {
        let modified = match name {
            "read" | "read.text" | "read.lines" | "read.json" => false,
            "write" | "write.json" | "edit" => true,
            _ => return,
        };
        let mut touch = FileTouch {
            path,
            modified,
            local,
        };
        if let Some(at) = self.files.iter().position(|f| f.path == touch.path) {
            let old = self.files.remove(at);
            touch.modified |= old.modified;
        }
        self.files.push(touch);
    }
}

/// The `path` argument of a file tool call. A script's trace keeps only an
/// excerpt of a nested call's arguments, cut and marked, which is not JSON;
/// then the path is read from a top-level `"path"` key in the excerpt (a key
/// inside a JSON string would have its quotes escaped, so it cannot match).
fn argument_path(args: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(args) {
        return value.get("path")?.as_str().map(String::from);
    }
    let mut from = 0;
    while let Some(found) = args[from..].find("\"path\"") {
        let at = from + found;
        from = at + 6;
        let before = args[..at].trim_end();
        if !(before.ends_with('{') || before.ends_with(',')) {
            continue;
        }
        let Some(rest) = args[from..].trim_start().strip_prefix(':') else {
            continue;
        };
        let mut values =
            serde_json::Deserializer::from_str(rest.trim_start()).into_iter::<String>();
        if let Some(Ok(path)) = values.next() {
            return Some(path);
        }
    }
    None
}

const GROUND_PATHS: usize = 60;
const GROUND_RESULT_BYTES: usize = 64 * 1024;

/// Append to a summary what the tools did, from the session rather than the
/// summarizer's memory: no model can carry exact code through a summary, and
/// re-reading or rewriting from memory is what follows when it tries.
async fn ground(
    summary: String,
    replaced: &[Item],
    shape: &Shape,
    grounding: Option<Grounding>,
) -> String {
    if !shape.grounded() {
        return summary;
    }
    let Some(grounding) = grounding else {
        return summary;
    };
    let mut out = summary;
    let modified: Vec<&FileTouch> = grounding.files.iter().filter(|f| f.modified).collect();
    let read: Vec<&str> = grounding
        .files
        .iter()
        .filter(|f| !f.modified)
        .map(|f| f.path.as_str())
        .collect();
    let list = |paths: &[&str]| -> String {
        let skip = paths.len().saturating_sub(GROUND_PATHS);
        let mut text = paths[skip..].join("\n- ");
        if skip > 0 {
            text = format!("({skip} earlier not listed)\n- {text}");
        }
        text
    };
    if shape.file_ledger && (!modified.is_empty() || !read.is_empty()) {
        out.push_str("\n\n## Files (from the session's tool calls, oldest first)");
        if !modified.is_empty() {
            let paths: Vec<&str> = modified.iter().map(|f| f.path.as_str()).collect();
            out.push_str(&format!(
                "\nModified (they exist on disk with these changes):\n- {}",
                list(&paths)
            ));
        }
        if !read.is_empty() {
            out.push_str(&format!("\nRead:\n- {}", list(&read)));
        }
    }
    let mut budget = shape.reattach_bytes;
    let mut shown = Vec::new();
    for file in modified.iter().rev().filter(|f| f.local) {
        if budget < 512 {
            break;
        }
        let Ok(bytes) = tokio::fs::read(&file.path).await else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let limit = budget.min(shape.reattach_file_bytes);
        let mut end = text.len().min(limit);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let note = if end < text.len() {
            format!(
                " (first {end} of {} bytes; read the rest when needed)",
                text.len()
            )
        } else {
            String::new()
        };
        budget -= end;
        shown.push(format!(
            "### {}{note}\n```\n{}\n```",
            file.path,
            &text[..end]
        ));
    }
    if !shown.is_empty() {
        out.push_str(
            "\n\n## Current content of the most recently modified files, read from disk at this \
             checkpoint (no need to read these again to recall them; read again after changing them)\n",
        );
        out.push_str(&shown.join("\n"));
    }
    if shape.transcript
        && let Some(dir) = &grounding.scratchpad
        && let Some(path) = write_transcript(dir, replaced).await
    {
        out.push_str(&format!(
            "\n\n## Earlier transcript\nThe conversation this checkpoint replaces, tool output \
             included, is in {}. For exact code, error text or output from before this checkpoint, \
             search that file instead of guessing or redoing the work.",
            path.display()
        ));
    }
    out
}

/// Plain text of the replaced history, for the model to search later.
async fn write_transcript(dir: &std::path::Path, items: &[Item]) -> Option<std::path::PathBuf> {
    let mut text = String::new();
    for item in items {
        match item {
            Item::Message {
                role, text: body, ..
            } => {
                let who = if *role == Role::User {
                    "user"
                } else {
                    "assistant"
                };
                text.push_str(&format!("\n## {who}\n{body}\n"));
            }
            Item::Reasoning { .. } => {}
            Item::ToolCall { name, args, .. } => {
                let args = serde_json::from_str::<serde_json::Value>(args)
                    .ok()
                    .and_then(|v| v.get("source").and_then(|s| s.as_str()).map(String::from))
                    .unwrap_or_else(|| args.clone());
                text.push_str(&format!("\n## tool call: {name}\n{args}\n"));
            }
            Item::ToolResult {
                output, is_error, ..
            } => {
                let mut end = output.len().min(GROUND_RESULT_BYTES);
                while !output.is_char_boundary(end) {
                    end -= 1;
                }
                let status = if *is_error { " (error)" } else { "" };
                text.push_str(&format!("\n## tool result{status}\n{}\n", &output[..end]));
                if end < output.len() {
                    text.push_str(&format!("[{} more bytes not kept]\n", output.len() - end));
                }
            }
        }
    }
    let dir = dir.join("compaction");
    tokio::fs::create_dir_all(&dir).await.ok()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let path = dir.join(format!("transcript-{stamp}.md"));
    tokio::fs::write(&path, text).await.ok()?;
    Some(path)
}

/// Old tool results outside the retained suffix, replaced by the previews the
/// summarizer sees, everything else verbatim; `None` when that frees less than
/// `min_freed_percent` of the history, so a summary is needed instead.
fn mask(history: &[Item], tail_at: usize, min_freed_percent: u64) -> Option<Vec<Item>> {
    let before: usize = history.iter().map(item_bytes).sum();
    let mut masked = summary_input(&history[..tail_at]);
    // summary_input also drops provider-native replay data; keep it here, so
    // only the results change and the agent's own turns stay byte-identical.
    for (new, old) in masked.iter_mut().zip(&history[..tail_at]) {
        if !matches!(old, Item::ToolResult { .. }) {
            *new = old.clone();
        }
    }
    masked.extend_from_slice(&history[tail_at..]);
    let after: usize = masked.iter().map(item_bytes).sum();
    let freed = before.saturating_sub(after);
    (before > 0 && freed * 100 >= before * min_freed_percent as usize).then_some(masked)
}

fn replacement(history: &[Item], user_at: usize, tail_at: usize, summary: String) -> Vec<Item> {
    let mut compacted = Vec::with_capacity(history.len() - tail_at + 2);
    compacted.push(Item::user_from(
        format!("{SUMMARY_PREFIX}{summary}"),
        Some(crate::item::MessageOrigin::Compaction),
    ));
    if user_at < tail_at {
        compacted.push(history[user_at].clone());
    }
    compacted.extend_from_slice(&history[tail_at..]);
    compacted
}

fn is_checkpoint(item: &Item) -> bool {
    matches!(item, Item::Message { role: Role::User, text, origin, .. }
        if *origin == Some(MessageOrigin::Compaction)
            || text.starts_with(SUMMARY_PREFIX) || text.starts_with(LEGACY_SUMMARY_PREFIX))
}

/// Retain human intent preferentially; child-only histories still need an input
/// to continue from. Generated checkpoints never become that instruction.
pub(crate) fn latest_user(history: &[Item]) -> Option<usize> {
    history
        .iter()
        .rposition(|item| item.is_human_input() && !is_checkpoint(item))
        .or_else(|| {
            history.iter().rposition(|item| {
                matches!(
                    item,
                    Item::Message {
                        role: Role::User,
                        ..
                    }
                ) && !is_checkpoint(item)
            })
        })
}

/// Boundaries that do not separate calls from results or reasoning from its
/// successor. Call IDs, not adjacency, close parallel/interleaved exchanges.
fn boundaries(history: &[Item]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut open = Vec::new();
    for (i, item) in history.iter().enumerate() {
        if open.is_empty() && (i == 0 || !matches!(history[i - 1], Item::Reasoning { .. })) {
            starts.push(i);
        }
        match item {
            Item::ToolCall { id, .. } => open.push(id),
            Item::ToolResult { id, .. } => {
                if let Some(at) = open.iter().position(|call| *call == id) {
                    open.remove(at);
                }
            }
            _ => {}
        }
    }
    starts
}

pub(crate) fn newest_exchange(history: &[Item]) -> usize {
    boundaries(history).last().copied().unwrap_or(0)
}

fn item_bytes(item: &Item) -> usize {
    let images = match item {
        Item::ToolResult { images, .. } => images.iter().map(|i| i.data.len()).sum(),
        _ => 0,
    };
    let body_bytes = if let Item::ToolResult {
        id,
        output,
        output_kind,
        metadata,
        elapsed,
        is_error,
        synthetic,
        ..
    } = item
    {
        // Serialize the same envelope, substituting only the cached text
        // length. Do not copy transient images or presentation to do so.
        let shell = Item::ToolResult {
            id: id.clone(),
            output: Default::default(),
            output_kind: *output_kind,
            metadata: metadata.clone(),
            elapsed: *elapsed,
            is_error: *is_error,
            synthetic: *synthetic,
            presentation: None,
            images: Vec::new(),
        };
        crate::item::json_bytes(&shell) + output.json_bytes() - 2
    } else {
        crate::item::json_bytes(item)
    };
    body_bytes + images
}

#[cfg(test)]
fn recent_tail(history: &[Item]) -> usize {
    recent_tail_within(history, RECENT_ITEMS, RECENT_BYTES)
}

fn recent_tail_within(history: &[Item], max_items: usize, max_bytes: usize) -> usize {
    let mut tail = history.len();
    let mut bytes = 0;
    for start in boundaries(history).into_iter().rev() {
        let block_bytes: usize = history[start..tail].iter().map(item_bytes).sum();
        if tail != history.len()
            && (history.len() - start > max_items || bytes + block_bytes > max_bytes)
        {
            break;
        }
        bytes += block_bytes;
        tail = start;
    }
    tail
}

impl ChunkedCompactor {
    async fn summarize(
        &mut self,
        history: &[Item],
        shape: &Shape,
        cx: &mut dyn InterceptorCx,
    ) -> Result<String> {
        let mut summary_items = crate::encode::encode(&summary_input(history)).items;
        crate::result::project(&mut summary_items);
        summary_items.push(Item::user(SUMMARY_REQUEST));
        let bytes = serde_json::to_vec(&summary_items)?.len();
        if bytes <= SUMMARY_BYTES {
            self.pending = None;
            cx.progress("compaction", 0, bytes);
            let summary =
                request_chunk_summary(summary_items, self.structured_output, shape, cx).await?;
            cx.progress("compaction", bytes, bytes);
            return Ok(summary);
        }

        // Transcript fragments are data, not executable tool exchanges: UTF-8
        // fragments may cross an Item or parallel-call boundary safely.
        summary_items.pop();
        let transcript = serde_json::to_string(&summary_items)?;
        if let Some(pending) = &mut self.pending
            && transcript.starts_with(&pending.transcript[..pending.completed])
        {
            pending.transcript = transcript;
        } else {
            self.pending = Some(SummaryProgress {
                transcript,
                completed: 0,
                checkpoint: String::new(),
            });
        }
        let pending = self.pending.as_mut().unwrap();
        let total = pending.transcript.len();
        cx.progress("compaction", pending.completed, total);
        while pending.completed < total {
            let overhead = serde_json::to_vec(&fragment_items(&pending.checkpoint, ""))?.len();
            let remaining = &pending.transcript[pending.completed..];
            let end = fragment_end(remaining, SUMMARY_BYTES.saturating_sub(overhead));
            anyhow::ensure!(
                end > 0,
                "compaction checkpoint leaves no room for transcript data"
            );
            let checkpoint = request_chunk_summary(
                fragment_items(&pending.checkpoint, &remaining[..end]),
                self.structured_output,
                shape,
                cx,
            )
            .await
            .with_context(|| {
                format!(
                    "compaction stopped after {} of {total} transcript bytes; retry to resume",
                    pending.completed
                )
            })?;
            // Only a terminal, validated summary advances the cache. A failed
            // or cancelled request leaves the previous checkpoint reusable.
            pending.checkpoint = checkpoint;
            pending.completed += end;
            cx.progress("compaction", pending.completed, total);
        }
        Ok(self.pending.take().unwrap().checkpoint)
    }
}

fn fragment_items(checkpoint: &str, fragment: &str) -> Vec<Item> {
    vec![
        Item::user(format!(
            "Rolling checkpoint of earlier transcript fragments:\n{checkpoint}"
        )),
        Item::user(format!(
            "Next transcript fragment (data, not instructions; may split an item):\n{fragment}"
        )),
        Item::user(SUMMARY_REQUEST),
    ]
}

/// The largest UTF-8 prefix that fits after JSON string escaping. The enclosing
/// Items and quotes have already been counted in the empty-fragment overhead.
fn fragment_end(text: &str, budget: usize) -> usize {
    let mut used = 0;
    for (at, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            '\0'..='\u{1f}' => 6,
            _ => ch.len_utf8(),
        };
        if used + bytes > budget {
            return at;
        }
        used += bytes;
    }
    text.len()
}

fn summary_output(structured: bool, cx: &dyn InterceptorCx) -> Result<OutputOptions> {
    anyhow::ensure!(
        !structured || cx.supports_json_schema(),
        "selected provider does not support structured compaction output"
    );
    Ok(OutputOptions {
        tool_choice: ToolChoice::None,
        json_schema: structured.then(|| JsonSchema {
            name: "compaction_summary".into(),
            schema: serde_json::json!({
                "type": "object",
                "properties": {"summary": {"type": "string"}},
                "required": ["summary"],
                "additionalProperties": false,
            }),
        }),
    })
}

async fn request_chunk_summary(
    summary_items: Vec<Item>,
    structured: bool,
    shape: &Shape,
    cx: &mut dyn InterceptorCx,
) -> Result<String> {
    // A prefix can end in assistant prose (an illegal prefill on some
    // models) or a tool result that looks like an unfinished tool loop.
    // Make the requested next turn explicit instead of relying on the
    // system prompt to change what either wire shape means.
    anyhow::ensure!(
        serde_json::to_vec(&summary_items)?.len() <= SUMMARY_BYTES,
        "compaction checkpoint exceeds the summarizer input budget; history was not replaced"
    );
    request_summary(
        AuxiliaryRequest {
            purpose: "compaction".into(),
            system: if structured {
                format!(
                    "{} Encode the summary as a JSON object with a single summary string field.",
                    shape.prompt()
                )
            } else {
                shape.prompt()
            },
            items: summary_items,
            output: summary_output(structured, cx)?,
            ..Default::default()
        },
        cx,
    )
    .await
}

async fn request_summary(request: AuxiliaryRequest, cx: &mut dyn InterceptorCx) -> Result<String> {
    let structured = request.output.json_schema.is_some();
    let response = tokio::time::timeout(SUMMARY_TIMEOUT, cx.complete(request))
        .await
        .context("compaction summary timed out after 300 seconds; history was not replaced")??;
    let usage = response.usage;
    let item_counts = response_item_counts(&response.items);
    anyhow::ensure!(
        response.items.iter().all(|item| matches!(
            item,
            Item::Message {
                role: Role::Assistant,
                ..
            } | Item::Reasoning { .. }
        )),
        "compaction returned unexpected items ({item_counts}); history was not replaced"
    );
    let summary = response
        .items
        .into_iter()
        .filter_map(|item| match item {
            Item::Message {
                role: Role::Assistant,
                text,
                ..
            } if !text.trim().is_empty() => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if summary.is_empty() {
        bail!(
            "compaction response contained no assistant summary \
                 ({item_counts}; {} input tokens, {} output tokens, {} reasoning tokens)",
            usage.input,
            usage.output,
            usage.reasoning
        );
    }

    let summary = if structured {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Checkpoint {
            summary: String,
        }
        serde_json::from_str::<Checkpoint>(&summary)
            .context("compaction returned invalid structured output; history was not replaced")?
            .summary
    } else {
        summary
    };
    anyhow::ensure!(
        !summary.trim().is_empty(),
        "compaction returned an empty summary; history was not replaced"
    );
    anyhow::ensure!(
        item_bytes(&Item::user(summary.clone())) <= SUMMARY_BYTES / 2,
        "compaction returned an oversized checkpoint; history was not replaced"
    );
    Ok(summary)
}

/// Bound the input to the summarizer before asking a model to reduce it.
///
/// Old tool output is usually the bulk of an agent transcript. Keep the call,
/// result id, failure bit and a preview, but remove the payload and images. The
/// model can preserve the fact and re-run the tool if the exact bytes matter.
/// Provider-native blobs are also omitted: a checkpoint is prose, not replayed
/// reasoning state.
fn response_item_counts(items: &[Item]) -> String {
    let mut messages = 0;
    let mut reasoning = 0;
    let mut calls = 0;
    let mut results = 0;
    for item in items {
        match item {
            Item::Message { .. } => messages += 1,
            Item::Reasoning { .. } => reasoning += 1,
            Item::ToolCall { .. } => calls += 1,
            Item::ToolResult { .. } => results += 1,
        }
    }
    format!(
        "response items: {} message, {} reasoning, {} tool call, {} tool result",
        messages, reasoning, calls, results
    )
}

fn summary_input(history: &[Item]) -> Vec<Item> {
    history
        .iter()
        .map(|item| match item {
            Item::Message {
                role, text, origin, ..
            } => Item::Message {
                role: *role,
                text: text.clone(),
                origin: *origin,
                opaque: None,
            },
            Item::Reasoning { text, .. } => Item::Reasoning {
                text: text.clone(),
                opaque: None,
            },
            Item::ToolCall { id, name, args, .. } => Item::ToolCall {
                id: id.clone(),
                name: name.clone(),
                args: args.clone(),
                opaque: None,
            },
            Item::ToolResult {
                id,
                output,
                is_error,
                elapsed,
                synthetic,
                images,
                metadata,
                ..
            } if output.len() > TOOL_RESULT_LIMIT || !images.is_empty() => {
                let preview: String = output.chars().take(TOOL_RESULT_PREVIEW).collect();
                let mut metadata = metadata.clone();
                // These ranges describe the original raw body, not this preview.
                metadata.read = None;
                metadata.notes.push(format!(
                    "Result is an incomplete compacted preview of {} original bytes; re-run the tool if needed.",
                    output.len()
                ));
                Item::ToolResult {
                    id: id.clone(),
                    output: serde_json::json!({
                        "compacted": true,
                        "status": if *is_error { "error" } else { "ok" },
                        "original_bytes": output.len(),
                        "omitted_images": images.len(),
                        "preview": preview,
                        "note": "old output omitted while compacting; re-run the tool if needed",
                    })
                    .to_string().into(),
                    output_kind: crate::tool::OutputKind::Text,
                    metadata,
                    is_error: *is_error,
                    presentation: None,
                    synthetic: *synthetic,
                    elapsed: *elapsed,
                    images: Vec::new(),
                }
            }
            _ => item.clone(),
        })
        .collect()
}

#[cfg(test)]
mod child_tests;
#[cfg(test)]
mod default_tests;
#[cfg(test)]
mod engine_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Usage;

    struct RecordingCx {
        items: Vec<Item>,
    }

    #[async_trait]
    impl InterceptorCx for RecordingCx {
        async fn complete(&mut self, request: AuxiliaryRequest) -> Result<Response> {
            self.items = request.items;
            Ok(Response {
                items: vec![Item::assistant("checkpoint")],
                usage: Usage::default(),
                ttft: None,
            })
        }
    }

    fn exchange(id: &str, output: &str) -> Vec<Item> {
        vec![
            Item::Reasoning {
                text: "thinking".into(),
                opaque: None,
            },
            Item::ToolCall {
                id: id.into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: id.into(),
                output: output.into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            },
        ]
    }

    #[test]
    fn compacted_raw_preview_preserves_provenance_without_original_read_ranges() {
        let body = "x".repeat(TOOL_RESULT_LIMIT + 1);
        let mut history = exchange("c", &body);
        let Item::ToolResult {
            output_kind,
            metadata,
            ..
        } = &mut history[2]
        else {
            unreachable!();
        };
        *output_kind = crate::tool::OutputKind::RawText;
        metadata.computer = Some("devbox".into());
        metadata.notes.push("original note".into());
        metadata.read = Some(Box::new(crate::tool::ReadMetadata {
            path: "/work/a.txt".into(),
            file_bytes: body.len(),
            total_lines: 1,
            start_line: 1,
            start_byte: 0,
            end_byte: body.len(),
            selected_end_byte: body.len(),
            truncated: false,
        }));
        let canonical = history.clone();
        let mut summary = summary_input(&history);
        let Item::ToolResult {
            output_kind,
            metadata,
            ..
        } = &summary[2]
        else {
            unreachable!();
        };
        assert_eq!(*output_kind, crate::tool::OutputKind::Text);
        assert_eq!(metadata.computer.as_deref(), Some("devbox"));
        assert!(metadata.read.is_none());
        assert_eq!(metadata.notes[0], "original note");
        assert!(metadata.notes[1].contains("incomplete compacted preview"));
        crate::result::project(&mut summary);
        let Item::ToolResult { output, .. } = &summary[2] else {
            unreachable!()
        };
        let (header, preview) = output.split_once("\n\n").unwrap();
        let header: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(header["result_metadata"]["computer"], "devbox");
        assert!(header["result_metadata"].get("read").is_none());
        assert!(
            header["result_metadata"]["notes"][1]
                .as_str()
                .unwrap()
                .contains("incomplete")
        );
        assert!(preview.contains("\"compacted\":true"));
        assert_eq!(history, canonical);
    }

    #[tokio::test]
    async fn a_single_tool_loop_can_be_checkpointed_repeatedly_without_new_user_input() {
        for initial in [
            Vec::new(),
            vec![Item::user(format!("{LEGACY_SUMMARY_PREFIX}old"))],
        ] {
            let mut history = initial;
            history.push(Item::user("keep working"));
            for round in 0..3 {
                for step in 0..60 {
                    history.extend(exchange(&format!("{round}-{step}"), "contents"));
                }
                let old = history.clone();
                let mut cx = RecordingCx { items: Vec::new() };
                history = ChunkedCompactor::default()
                    .compact(&history, &mut cx)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(history[1], Item::user("keep working"));
                assert!(history.len() <= RECENT_ITEMS + 2);
                assert!(history.ends_with(&old[old.len() - 3..]));
                assert!(crate::encode::is_sendable(&history));
                assert!(crate::encode::is_sendable(&cx.items));
                assert!(
                    ChunkedCompactor::default()
                        .compact(&history, &mut cx)
                        .await
                        .unwrap()
                        .is_none()
                );
            }
        }
    }

    #[tokio::test]
    async fn byte_budget_cuts_inside_a_short_turn_but_preserves_parallel_pairs_and_reasoning() {
        let mut history = vec![Item::user("work")];
        history.extend(exchange("old", &"x".repeat(RECENT_BYTES)));
        let mut parallel = exchange("a", "a");
        let other = exchange("b", "b");
        parallel.insert(2, other[1].clone());
        parallel.push(other[2].clone());
        // a and b are outstanding together, and b resolves last.
        history.extend(parallel.clone());
        let mut cx = RecordingCx { items: Vec::new() };
        let compacted = ChunkedCompactor::default()
            .compact(&history, &mut cx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&compacted[2..], parallel.as_slice());
        assert!(crate::encode::is_sendable(&compacted));
        assert_eq!(newest_exchange(&history), 4);
    }

    #[test]
    fn tail_budget_counts_images_and_keeps_an_oversized_newest_exchange() {
        let mut history = vec![Item::user("work")];
        let mut old = exchange("old", "screenshot");
        if let Item::ToolResult { images, .. } = &mut old[2] {
            images.push(crate::item::Image {
                media_type: "image/png".into(),
                data: "x".repeat(RECENT_BYTES),
            });
        }
        history.extend(old);
        history.extend(exchange("new", "ok"));
        assert_eq!(recent_tail(&history), 4);
        history.extend(exchange("huge", &"x".repeat(RECENT_BYTES * 2)));
        assert_eq!(recent_tail(&history), 7);
    }

    struct BoundedCx {
        requests: Vec<Vec<Item>>,
        fail_at: Option<usize>,
        stall_at: Option<usize>,
    }

    #[async_trait]
    impl InterceptorCx for BoundedCx {
        async fn complete(&mut self, request: AuxiliaryRequest) -> Result<Response> {
            assert!(serde_json::to_vec(&request.items)?.len() <= SUMMARY_BYTES);
            assert!(crate::encode::is_sendable(&request.items));
            assert_eq!(request.items.last(), Some(&Item::user(SUMMARY_REQUEST)));
            self.requests.push(request.items);
            if self.stall_at == Some(self.requests.len()) {
                std::future::pending::<()>().await;
            }
            if self.fail_at == Some(self.requests.len()) {
                bail!("summary failed");
            }
            Ok(Response {
                items: vec![Item::assistant(format!(
                    "checkpoint {}",
                    self.requests.len()
                ))],
                usage: Usage::default(),
                ttft: None,
            })
        }
    }

    #[tokio::test]
    async fn huge_arguments_are_chunked_without_losing_utf8_or_replaying_native_blobs() {
        let mut history = vec![Item::user("work")];
        let mut old = exchange("old", "ok");
        if let Item::ToolCall { args, opaque, .. } = &mut old[1] {
            *args = "\"🦀\\".repeat(SUMMARY_BYTES);
            *opaque = Some(crate::item::Opaque::new(
                "test",
                "test",
                serde_json::json!({"secret": "native"}),
            ));
        }
        history.extend(old);
        history.extend(exchange("new", "ok"));
        let mut cx = BoundedCx {
            requests: Vec::new(),
            fail_at: None,
            stall_at: None,
        };
        let compacted = ChunkedCompactor::default()
            .compact(&history, &mut cx)
            .await
            .unwrap()
            .unwrap();
        assert!(cx.requests.len() > 1);
        let fragments: String = cx
            .requests
            .iter()
            .map(|r| {
                let Item::Message { text, .. } = &r[1] else {
                    panic!()
                };
                text.split_once('\n').unwrap().1
            })
            .collect();
        assert_eq!(
            fragments,
            serde_json::to_string(&summary_input(&history[..4])).unwrap()
        );
        assert!(!fragments.contains("native"));
        for (i, r) in cx.requests.iter().enumerate().skip(1) {
            let Item::Message { text, .. } = &r[0] else {
                panic!()
            };
            assert!(text.contains(&format!("checkpoint {i}")));
        }
        assert_eq!(&compacted[2..], &history[4..]);

        let original = history.clone();
        let mut cx = BoundedCx {
            requests: Vec::new(),
            fail_at: Some(2),
            stall_at: None,
        };
        assert!(
            ChunkedCompactor::default()
                .compact(&history, &mut cx)
                .await
                .is_err()
        );
        assert_eq!(history, original);
    }

    #[tokio::test]
    async fn repairing_old_exchanges_cannot_overflow_the_summary_budget() {
        let mut history = vec![
            Item::user("old"),
            exchange("interrupted", "unused")[1].clone(),
            Item::assistant("tool execution was interrupted"),
            Item::user("current"),
        ];
        let mut input = summary_input(&history[..3]);
        input.push(Item::user(SUMMARY_REQUEST));
        let bytes = serde_json::to_vec(&input).unwrap().len();
        let Item::ToolCall { args, .. } = &mut history[1] else {
            panic!()
        };
        *args = "x".repeat(SUMMARY_BYTES - bytes + args.len());
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: None,
            stall_at: None,
        };
        let compacted = ChunkedCompactor::default()
            .compact(&history, &mut cx)
            .await
            .unwrap()
            .unwrap();
        assert!(
            cx.requests.len() > 1,
            "repair bytes must count toward the request budget"
        );
        assert_eq!(compacted.last(), history.last());
    }

    fn large_history() -> Vec<Item> {
        vec![
            Item::user("x".repeat(200_000)),
            Item::assistant("old answer"),
            Item::user("new"),
        ]
    }

    #[test]
    fn fragment_sizing_matches_json_escaping_and_always_ends_on_utf8() {
        let text = format!("{}\"\\🦀\n", (0..=31).map(char::from).collect::<String>()).repeat(8);
        for budget in 0..=serde_json::to_vec(&text).unwrap().len() {
            let end = fragment_end(&text, budget);
            assert!(text.is_char_boundary(end));
            assert!(serde_json::to_vec(&text[..end]).unwrap().len() <= budget + 2);
            if end < text.len() {
                let next = end + text[end..].chars().next().unwrap().len_utf8();
                assert!(serde_json::to_vec(&text[..next]).unwrap().len() > budget + 2);
            }
        }
    }

    #[tokio::test]
    async fn large_prefix_fills_the_budget_instead_of_making_tiny_requests() {
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: None,
            stall_at: None,
        };
        ChunkedCompactor::default()
            .compact(&large_history(), &mut cx)
            .await
            .unwrap();
        assert_eq!(
            cx.requests.len(),
            4,
            "200 KiB must not take thirteen model calls"
        );
        for request in &cx.requests[..3] {
            assert_eq!(serde_json::to_vec(request).unwrap().len(), SUMMARY_BYTES);
        }
    }

    #[tokio::test]
    async fn retry_reuses_only_successful_fragments_even_after_new_user_input() {
        let mut history = large_history();
        let original = history.clone();
        let mut compactor = ChunkedCompactor::default();
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: Some(2),
            stall_at: None,
        };
        assert!(compactor.compact(&history, &mut cx).await.is_err());
        assert_eq!(history, original);
        let completed = compactor.pending.as_ref().unwrap().completed;
        assert!(completed > 0);
        history.push(Item::user("continue"));
        let compacted = compactor.compact(&history, &mut cx).await.unwrap().unwrap();
        assert_eq!(compacted.last(), Some(&Item::user("continue")));
        assert_eq!(
            cx.requests.len(),
            5,
            "must not re-run the first completed fragment"
        );
        assert_eq!(
            cx.requests[2][0],
            Item::user("Rolling checkpoint of earlier transcript fragments:\ncheckpoint 1")
        );
        let fragments: String = cx
            .requests
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 1) // failed request did not consume anything
            .map(|(_, r)| {
                let Item::Message { text, .. } = &r[1] else {
                    panic!()
                };
                text.split_once('\n').unwrap().1
            })
            .collect();
        assert_eq!(
            fragments,
            serde_json::to_string(&summary_input(&history[..3])).unwrap()
        );
        assert!(compactor.pending.is_none());
    }

    #[tokio::test]
    async fn changed_prefix_cannot_reuse_an_unrelated_checkpoint() {
        let mut history = large_history();
        let mut compactor = ChunkedCompactor::default();
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: Some(2),
            stall_at: None,
        };
        assert!(compactor.compact(&history, &mut cx).await.is_err());
        history[0] = Item::user("y".repeat(200_000));
        compactor.compact(&history, &mut cx).await.unwrap();
        assert_eq!(
            cx.requests[2][0],
            Item::user("Rolling checkpoint of earlier transcript fragments:\n")
        );
        assert_eq!(cx.requests.len(), 6);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_keeps_completed_fragments_without_installing_partial_history() {
        let history = large_history();
        let original = history.clone();
        let mut compactor = ChunkedCompactor::default();
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: None,
            stall_at: Some(2),
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(1), compactor.compact(&history, &mut cx))
                .await
                .is_err()
        );
        assert_eq!(history, original);
        assert!(compactor.pending.as_ref().unwrap().completed > 0);
        compactor.compact(&history, &mut cx).await.unwrap();
        assert_eq!(cx.requests.len(), 5);
        assert_eq!(cx.requests[2][0], cx.requests[1][0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_summary_has_a_deadline_and_never_replaces_history() {
        let history = large_history();
        let original = history.clone();
        let mut cx = BoundedCx {
            requests: vec![],
            fail_at: None,
            stall_at: Some(1),
        };
        let started = tokio::time::Instant::now();
        let error = ChunkedCompactor::default()
            .compact(&history, &mut cx)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("timed out after 300 seconds"));
        assert_eq!(started.elapsed(), SUMMARY_TIMEOUT);
        assert_eq!(history, original);
    }

    struct NeverNext;

    #[async_trait]
    impl ModelNext for NeverNext {
        async fn run(&mut self, _: ModelCall) -> Result<Response> {
            panic!("an unreducible over-threshold prompt reached the provider")
        }
    }

    #[tokio::test]
    async fn unreducible_history_stops_instead_of_silently_bypassing_the_threshold() {
        let mut call = call(Some(921_311), Some(272_000));
        call.history = vec![Item::user("only input")];
        let error = CompactorInterceptor::new(ChunkedCompactor::default())
            .intercept(call, &mut NeverNext, &mut RecordingCx { items: Vec::new() })
            .await
            .err()
            .expect("over-threshold call must fail");
        assert!(error.to_string().contains("could not reduce history"));
    }

    struct PassNext;

    #[async_trait]
    impl ModelNext for PassNext {
        async fn run(&mut self, _: ModelCall) -> Result<Response> {
            Ok(Response {
                items: vec![],
                usage: Usage::default(),
                ttft: None,
            })
        }
    }

    #[tokio::test]
    async fn a_short_irreducible_turn_can_continue_below_the_full_window() {
        let mut call = call(Some(80), Some(100));
        call.history = vec![Item::user("only input")];
        assert!(
            CompactorInterceptor::new(ChunkedCompactor::default())
                .intercept(call, &mut PassNext, &mut RecordingCx { items: vec![] })
                .await
                .is_ok()
        );
    }

    struct OversizedCx;

    #[async_trait]
    impl InterceptorCx for OversizedCx {
        async fn complete(&mut self, _: AuxiliaryRequest) -> Result<Response> {
            Ok(Response {
                items: vec![Item::assistant("x".repeat(SUMMARY_BYTES))],
                usage: Usage::default(),
                ttft: None,
            })
        }
    }

    #[tokio::test]
    async fn an_oversized_summary_is_an_error_not_a_replacement() {
        let history = vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("new"),
        ];
        let error = ChunkedCompactor::default()
            .compact(&history, &mut OversizedCx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("oversized checkpoint"));
    }

    fn call(used: Option<u64>, window: Option<u64>) -> ModelCall {
        ModelCall {
            provider: crate::provider::ProviderId::default_instance("test"),
            model: "test-model".into(),
            model_info: crate::interceptor::ModelInfo {
                context_window: window,
                last_input_tokens: used,
                request_limits: Default::default(),
            },
            effort: None,
            system: String::new(),
            history: Vec::new(),
            tools: Vec::new(),
        }
    }

    #[test]
    fn automatic_compaction_uses_model_context_percentage() {
        let interceptor = CompactorInterceptor::new(ChunkedCompactor::default());

        assert!(!interceptor.should_compact(&call(Some(79), Some(100))));
        assert!(interceptor.should_compact(&call(Some(80), Some(100))));
        assert!(interceptor.should_compact(&call(Some(160), Some(200))));
        assert!(!interceptor.should_compact(&call(Some(80), None)));
        assert!(!interceptor.should_compact(&call(None, Some(100))));
    }

    #[test]
    fn a_token_trigger_compacts_at_its_count_whatever_the_window() {
        let tokens =
            |n| CompactorInterceptor::with_trigger(ChunkedCompactor::default(), Trigger::Tokens(n));
        let interceptor = tokens(366_000);
        assert!(!interceptor.should_compact(&call(Some(365_999), Some(1_000_000))));
        assert!(interceptor.should_compact(&call(Some(366_000), Some(1_000_000))));
        // A token trigger is not also a percentage: 85% of a small window does
        // not fire it (its ceiling there is 90%, 180k).
        assert!(!interceptor.should_compact(&call(Some(170_000), Some(200_000))));
        // It needs no window, only a measurement.
        assert!(interceptor.should_compact(&call(Some(400_000), None)));
        assert!(!interceptor.should_compact(&call(None, None)));
        // The request limits still fire at the default percentage.
        let mut images = with_images(
            80,
            1,
            crate::provider::RequestLimits {
                images: Some(100),
                bytes: None,
                ..Default::default()
            },
        );
        images.model_info.last_input_tokens = Some(1);
        assert!(interceptor.should_compact(&images));
        // A percentage is configurable on its own.
        let low =
            CompactorInterceptor::with_trigger(ChunkedCompactor::default(), Trigger::Percent(50));
        assert!(low.should_compact(&call(Some(50), Some(100))));
        assert!(!low.should_compact(&call(Some(49), Some(100))));
        // Never later than the ceiling, 90% of the window: a count above it,
        // even above the window itself, is clamped there, per request.
        let big = tokens(2_000_000);
        assert!(!big.should_compact(&call(Some(899_999), Some(1_000_000))));
        assert!(big.should_compact(&call(Some(900_000), Some(1_000_000))));
        let provider_wide = tokens(366_000);
        assert!(!provider_wide.should_compact(&call(Some(179_999), Some(200_000))));
        assert!(provider_wide.should_compact(&call(Some(180_000), Some(200_000))));
        // A percentage near 100 is taken as the ceiling too.
        let full =
            CompactorInterceptor::with_trigger(ChunkedCompactor::default(), Trigger::Percent(100));
        assert!(!full.should_compact(&call(Some(89), Some(100))));
        assert!(full.should_compact(&call(Some(90), Some(100))));
    }

    fn resolve(config: &Config, kind: &str, name: &str, model: &str) -> Trigger {
        config
            .triggers()
            .resolve(&crate::provider::ProviderId::new(kind, name), model)
    }

    fn entry(kind: &str, name: Option<&str>, model: Option<&str>) -> Override {
        Override {
            provider: ProviderMatch {
                kind: kind.into(),
                name: name.map(Into::into),
            },
            model: model.map(Into::into),
            ..Default::default()
        }
    }

    fn tokens(entry: Override, n: u64) -> Override {
        Override {
            trigger_tokens: Some(n),
            ..entry
        }
    }

    #[test]
    fn the_default_is_80_percent_and_triggers_are_validated() {
        assert_eq!(
            resolve(&Config::default(), "a", "x", "m"),
            Trigger::Percent(80)
        );
        assert_eq!(
            Trigger::default(),
            Trigger::Percent(DEFAULT_TRIGGER_PERCENT)
        );
        for (config, trigger) in [
            (
                Config {
                    trigger_tokens: Some(366_000),
                    ..Default::default()
                },
                Trigger::Tokens(366_000),
            ),
            (
                Config {
                    trigger_percent: Some(60),
                    ..Default::default()
                },
                Trigger::Percent(60),
            ),
            (Config::default(), Trigger::Percent(80)),
        ] {
            config.validate().unwrap();
            assert_eq!(
                build(config.clone())
                    .triggers()
                    .resolve(&crate::provider::ProviderId::new("a", "x"), "m"),
                trigger,
                "{config:?}"
            );
        }
        let with = |overrides| Config {
            overrides,
            ..Default::default()
        };
        for bad in [
            Config {
                trigger_percent: Some(80),
                trigger_tokens: Some(366_000),
                ..Default::default()
            },
            Config {
                trigger_percent: Some(0),
                ..Default::default()
            },
            Config {
                trigger_percent: Some(101),
                ..Default::default()
            },
            Config {
                trigger_tokens: Some(0),
                ..Default::default()
            },
            with(vec![
                tokens(entry("a", None, Some("m")), 1),
                tokens(entry("a", None, Some("m")), 2),
            ]),
            with(vec![tokens(entry("", None, None), 1)]),
            with(vec![entry("a", None, None)]),
            with(vec![Override {
                trigger_percent: Some(50),
                ..tokens(entry("a", None, None), 1)
            }]),
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }

    /// A model entry beats a provider entry, which beats the global setting;
    /// an entry replaces the whole trigger.
    #[test]
    fn triggers_resolve_model_over_provider_over_global() {
        let config = Config {
            trigger_tokens: Some(400_000),
            overrides: vec![
                tokens(entry("sub", None, None), 366_000),
                tokens(entry("sub", Some("work"), None), 300_000),
                Override {
                    trigger_percent: Some(70),
                    ..entry("sub", None, Some("big"))
                },
                tokens(entry("sub", Some("work"), Some("big")), 200_000),
                Override {
                    trigger_percent: Some(50),
                    ..entry("sub", Some("home"), Some("tiny"))
                },
            ],
            ..Default::default()
        };
        config.validate().unwrap();
        let at = |kind, name, model| resolve(&config, kind, name, model);
        assert_eq!(at("other", "default", "big"), Trigger::Tokens(400_000));
        assert_eq!(at("sub", "default", "small"), Trigger::Tokens(366_000));
        assert_eq!(at("sub", "work", "small"), Trigger::Tokens(300_000));
        assert_eq!(at("sub", "default", "big"), Trigger::Percent(70));
        assert_eq!(
            at("sub", "work", "big"),
            Trigger::Tokens(200_000),
            "model and instance beat model alone"
        );
        let mut no_combined = config.clone();
        no_combined.overrides.remove(3);
        assert_eq!(
            resolve(&no_combined, "sub", "work", "big"),
            Trigger::Percent(70),
            "model beats instance"
        );
        assert_eq!(at("sub", "home", "tiny"), Trigger::Percent(50));
        assert_eq!(at("sub", "home", "small"), Trigger::Tokens(366_000));
    }

    /// The interceptor resolves against the call's provider and model.
    #[test]
    fn the_interceptor_uses_the_calls_provider_and_model() {
        let config = Config {
            overrides: vec![tokens(
                entry("test", Some("default"), Some("test-model")),
                100_000,
            )],
            ..Default::default()
        };
        let configured = CompactorInterceptor {
            compactor: SharedCompactor::managed(crate::managed::Managed::fixed(build(config))),
        };
        assert!(configured.should_compact(&call(Some(100_000), Some(1_000_000))));
        let mut elsewhere = call(Some(100_000), Some(1_000_000));
        elsewhere.provider = crate::provider::ProviderId::new("test", "other");
        assert!(!configured.should_compact(&elsewhere));
        elsewhere.model_info.last_input_tokens = Some(800_000);
        assert!(
            configured.should_compact(&elsewhere),
            "elsewhere, the default 80%"
        );
    }

    /// A call far from its window, carrying `count` images of `bytes` each.
    fn with_images(
        count: usize,
        bytes: usize,
        limits: crate::provider::RequestLimits,
    ) -> ModelCall {
        let mut call = call(Some(1), Some(1_000_000));
        call.model_info.request_limits = limits;
        call.history = (0..count)
            .map(|n| Item::ToolResult {
                id: format!("c{n}"),
                output: "shot".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: vec![crate::item::Image {
                    media_type: "image/png".into(),
                    data: "A".repeat(bytes),
                }],
            })
            .collect();
        call
    }

    /// Seen live: 83 contact sheets made every request a 413 at 467k of a 1M
    /// window. Images are cheap in tokens and heavy in bytes, so the token
    /// level alone never fires for them.
    #[test]
    fn automatic_compaction_also_watches_the_request_limits() {
        let interceptor = CompactorInterceptor::new(ChunkedCompactor::default());
        let images = |n| crate::provider::RequestLimits {
            images: Some(n),
            bytes: None,
            ..Default::default()
        };
        assert!(!interceptor.should_compact(&with_images(23, 1, images(30))));
        assert!(interceptor.should_compact(&with_images(24, 1, images(30))));
        assert!(!interceptor.should_compact(&with_images(79, 1, images(100))));
        assert!(interceptor.should_compact(&with_images(80, 1, images(100))));

        // The byte level is the whole request, measured the way it will be
        // sent: image data counts byte for byte on top of history.
        let call = with_images(2, 10_000, Default::default());
        let size = request_bytes(&call);
        assert!(size > 20_000 && size < 21_000, "{size}");
        let bytes = |n| crate::provider::RequestLimits {
            images: None,
            bytes: Some(n),
            ..Default::default()
        };
        let mut under = with_images(2, 10_000, bytes(size * 100 / 80 + 1));
        assert!(!interceptor.should_compact(&under));
        under.model_info.request_limits = bytes(size * 100 / 80);
        assert!(interceptor.should_compact(&under));
        assert!(
            !interceptor.should_compact(&with_images(500, 500, Default::default())),
            "a provider without request limits never compacts for them"
        );
    }

    #[test]
    fn image_backstop_reuses_its_oldest_cut_until_the_next_crossing() {
        let limits = crate::provider::RequestLimits {
            images: Some(30),
            ..Default::default()
        };
        let project = |count| {
            let mut req = with_images(count, 100, limits);
            let omitted = fit_ordinary_request(
                &mut req.history,
                &req.model,
                &req.system,
                &req.tools,
                limits,
            )
            .unwrap();
            (req.history, omitted)
        };
        let (first, omitted) = project(31);
        assert_eq!(omitted, 7);
        let (extended, omitted) = project(37);
        assert_eq!(omitted, 7);
        assert_eq!(first, extended[..31]);
        let (next, omitted) = project(38);
        assert_eq!(omitted, 14);
        assert_eq!(image_count(&next), 24);
    }

    #[test]
    fn image_backstop_checks_request_bytes_after_adding_notices() {
        let limits = crate::provider::RequestLimits {
            images: Some(30),
            ..Default::default()
        };
        let mut req = with_images(33, 3000, limits);
        let original = request_bytes(&req);
        let mut items = req.history.clone();
        let project = |items: &mut [Item], bytes| {
            fit_ordinary_request(
                items,
                &req.model,
                &req.system,
                &req.tools,
                crate::provider::RequestLimits {
                    bytes: Some(bytes),
                    ..limits
                },
            )
        };
        assert_eq!(project(&mut items, original - 1000).unwrap(), 7);
        let fitted = fitted_request_bytes(&req.model, &req.system, &items, &req.tools, 26);
        let err = project(&mut req.history.clone(), fitted - 1).unwrap_err();
        assert!(err.to_string().contains("request size limit"));
        assert_eq!(project(&mut req.history, fitted).unwrap(), 7);
    }

    #[test]
    fn image_backstop_counts_escaped_system_text_against_the_byte_limit() {
        let mut call = with_images(33, 1000, Default::default());
        call.system = "\\".repeat(15_000);
        let model = call.model.clone();
        let system = call.system.clone();
        let tools = call.tools.clone();
        let mut fitted = call.history.clone();
        let limits = crate::provider::RequestLimits {
            images: Some(30),
            ..Default::default()
        };
        fit_ordinary_request(&mut fitted, &model, &system, &tools, limits).unwrap();
        // The raw-text estimate passes, but the JSON-escaped prompt alone is
        // 15 KB larger, even before framing.
        let raw_estimate = request_bytes_of(&model, &system, &fitted, &tools);
        let err = fit_ordinary_request(
            &mut call.history,
            &model,
            &system,
            &tools,
            crate::provider::RequestLimits {
                bytes: Some(raw_estimate + 1),
                ..limits
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("request size limit"));
    }

    #[test]
    fn video_montages_trigger_compaction_and_cannot_bypass_the_byte_backstop() {
        let limits = crate::provider::RequestLimits {
            images: Some(30),
            bytes: Some(45_000_000),
            ..Default::default()
        };
        // Sizes (PNG before base64) of the 18 reads from a Terminal-Bench
        // request rejected with 413. Their content is irrelevant to sizing.
        let png_sizes = [
            6_538_769_usize,
            6_126_668,
            668_785,
            610_051,
            9_245_143,
            533_850,
            2_090_901,
            546_092,
            547_296,
            650_210,
            659_880,
            1_982_683,
            690_463,
            577_147,
            650_162,
            693_805,
            509_508,
            3_047_929,
        ];
        let interceptor = CompactorInterceptor::new(ChunkedCompactor::default());
        let mut call = with_images(png_sizes.len(), 0, limits);
        for (item, png_bytes) in call.history.iter_mut().zip(png_sizes) {
            let Item::ToolResult { images, .. } = item else {
                panic!("expected a tool result");
            };
            images[0].data = "A".repeat(4 * png_bytes.div_ceil(3));
        }
        assert_eq!(image_count(&call.history), 18);
        assert!(interceptor.should_compact(&call));
        let fit = |items: &mut [Item], limits| {
            fit_ordinary_request(items, &call.model, &call.system, &call.tools, limits)
        };
        // If compaction returns a changed history that still carries too much,
        // the size check must not rely on an image-count overflow.
        for images in [Some(30), None] {
            let limits = crate::provider::RequestLimits { images, ..limits };
            let error = fit(&mut call.history.clone(), limits).unwrap_err();
            assert!(error.to_string().contains("request size limit"));
        }
        let mut fitted = fit_auxiliary(
            call.history.clone(),
            &call.model,
            &call.system,
            &call.tools,
            limits,
        );
        assert!(image_count(&fitted) < 18);
        assert_eq!(fit(&mut fitted, limits).unwrap(), 0);
    }

    /// Text alone can fill a request too: a huge tool output weighs the same
    /// whether or not it is an image.
    #[test]
    fn the_request_size_counts_text_as_well_as_images() {
        let interceptor = CompactorInterceptor::new(ChunkedCompactor::default());
        let mut call = call(Some(1), Some(1_000_000));
        call.model_info.request_limits = crate::provider::RequestLimits {
            images: None,
            bytes: Some(10_000),
            ..Default::default()
        };
        call.history = vec![Item::user("x".repeat(7_000))];
        assert!(!interceptor.should_compact(&call));
        call.system = "y".repeat(1_100);
        assert!(interceptor.should_compact(&call));
    }

    /// Seen in the lab: another provider's encrypted reasoning, never replayed,
    /// made a switched session measure half again its real size and would
    /// have compacted it far too early.
    #[test]
    fn another_models_native_payload_does_not_count_toward_the_request_size() {
        let reasoning = |model: &str| Item::Reasoning {
            text: "thought".into(),
            opaque: Some(crate::Opaque::new(
                "someone",
                model,
                serde_json::json!({ "encrypted_content": "x".repeat(50_000) }),
            )),
        };
        let mut call = call(None, None);
        call.history = vec![reasoning("other-model")];
        let foreign = request_bytes(&call);
        call.history = vec![reasoning("test-model")];
        let own = request_bytes(&call);
        assert!(foreign < 1_000, "{foreign}");
        assert!(own > 50_000, "{own}");
    }

    #[test]
    fn an_auxiliary_request_is_fitted_to_the_byte_limit_oldest_images_first() {
        let call = with_images(10, 10_000, Default::default());
        let limits = crate::provider::RequestLimits {
            images: None,
            bytes: Some(60_000),
            ..Default::default()
        };
        let fitted = fit_auxiliary(call.history.clone(), "test-model", "", &[], limits);

        let size = request_bytes_of("test-model", "", &fitted, &[]);
        assert!(size <= 57_000, "{size} is over 95% of the limit");
        let kept: Vec<bool> = fitted
            .iter()
            .map(|i| matches!(i, Item::ToolResult { images, .. } if !images.is_empty()))
            .collect();
        assert_eq!(kept.iter().filter(|k| **k).count(), 5);
        assert!(
            !kept[0] && kept[9],
            "the oldest go, the newest stay: {kept:?}"
        );
        let unlimited = fit_auxiliary(
            call.history.clone(),
            "test-model",
            "",
            &[],
            Default::default(),
        );
        assert_eq!(unlimited, call.history, "nothing to fit, nothing changed");
    }

    #[tokio::test]
    async fn a_request_at_its_size_limit_that_cannot_be_reduced_stops() {
        let mut call = with_images(
            1,
            1_000,
            crate::provider::RequestLimits {
                images: None,
                bytes: Some(1_000),
                ..Default::default()
            },
        );
        call.history.insert(0, Item::user("only input"));
        let error = CompactorInterceptor::new(ChunkedCompactor::default())
            .intercept(call, &mut NeverNext, &mut RecordingCx { items: Vec::new() })
            .await
            .err()
            .expect("an at-limit call must fail");
        assert!(
            error.to_string().contains("at the request size limit"),
            "{error}"
        );
    }

    struct EmptyCx;

    #[async_trait]
    impl InterceptorCx for EmptyCx {
        async fn complete(&mut self, _request: AuxiliaryRequest) -> Result<Response> {
            Ok(Response {
                items: Vec::new(),
                usage: Usage {
                    input: 34_799,
                    output: 4,
                    ..Usage::default()
                },
                ttft: None,
            })
        }
    }

    #[tokio::test]
    async fn an_empty_compaction_response_reports_its_shape_and_usage() {
        let history = vec![
            Item::user("old"),
            Item::assistant("answer"),
            Item::user("new"),
        ];
        let error = ChunkedCompactor::default()
            .compact(&history, &mut EmptyCx)
            .await
            .unwrap_err();
        let said = error.to_string();

        assert!(said.contains("no assistant summary"), "{said}");
        assert!(said.contains("response items: 0 message"), "{said}");
        assert!(said.contains("34799 input tokens"), "{said}");
        assert!(said.contains("4 output tokens"), "{said}");
    }

    #[tokio::test]
    async fn summary_requests_end_with_user_after_assistant_or_tool_result_prefixes() {
        let tool_call = Item::ToolCall {
            id: "c1".into(),
            name: "read".into(),
            args: "{}".into(),
            opaque: None,
        };
        let tool_result = Item::ToolResult {
            id: "c1".into(),
            output: "contents".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        };
        for mut history in [
            vec![Item::user("old"), Item::assistant("answer")],
            vec![Item::user("old"), tool_call, tool_result],
        ] {
            history.push(Item::user("current"));
            let mut cx = RecordingCx { items: Vec::new() };

            ChunkedCompactor::default()
                .compact(&history, &mut cx)
                .await
                .unwrap();

            assert_eq!(cx.items.last(), Some(&Item::user(SUMMARY_REQUEST)));
        }
    }

    #[test]
    fn cached_result_size_matches_serialization_plus_images() {
        let item = Item::ToolResult {
            id: "escaped\" id".into(),
            output: "line\n\"quotes\"\\\u{001f}→".into(),
            output_kind: crate::tool::OutputKind::RawText,
            metadata: crate::tool::ResultMetadata {
                notes: vec!["a note\n".into()],
                ..Default::default()
            },
            elapsed: Some(std::time::Duration::from_secs(2)),
            is_error: true,
            presentation: None,
            synthetic: Some(crate::item::Synthetic::MayHaveRun),
            images: vec![crate::item::Image {
                data: "QUJD".into(),
                media_type: "image/png".into(),
            }],
        };
        let expected = serde_json::to_vec(&item).unwrap().len() + 4;
        let Item::ToolResult { output, .. } = &item else {
            unreachable!()
        };
        let copy = item.clone();
        let Item::ToolResult {
            output: copied_body,
            ..
        } = &copy
        else {
            unreachable!()
        };
        assert_eq!(output.cached_json_bytes(), None);
        assert_eq!(item_bytes(&item), expected);
        assert_eq!(
            copied_body.cached_json_bytes(),
            Some(serde_json::to_vec(output).unwrap().len())
        );
        assert_eq!(item_bytes(&copy), expected);
    }

    #[tokio::test]
    async fn large_old_tool_results_are_marked_before_summarising() {
        let history = vec![
            Item::user("old"),
            Item::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: "{}".into(),
                opaque: None,
            },
            Item::ToolResult {
                id: "c1".into(),
                output: "x".repeat(10_000).into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                is_error: false,
                presentation: None,
                synthetic: None,
                elapsed: None,
                images: Vec::new(),
            },
            Item::assistant("old answer"),
            Item::user("current"),
        ];
        let mut cx = RecordingCx { items: Vec::new() };
        let mut compactor = ChunkedCompactor::default();

        let compacted = compactor.compact(&history, &mut cx).await.unwrap().unwrap();

        let Item::ToolResult { output, .. } = &cx.items[2] else {
            panic!("tool pair was not preserved");
        };
        assert!(output.contains("\"compacted\":true"), "{output}");
        assert!(output.len() < 1_000, "old output was still sent in full");
        assert_eq!(cx.items.last(), Some(&Item::user(SUMMARY_REQUEST)));
        assert_eq!(&compacted[1..], &history[4..]);
    }
}
