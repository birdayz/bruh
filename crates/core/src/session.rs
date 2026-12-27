//! Storage contracts and neutral replay/diagnostic data. No storage implementation.

use crate::item::{Item, Usage};
use crate::plugin::PluginRecord;
use crate::provider::ProviderId;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Content-free shape of an auxiliary model request or response.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemShape {
    pub items: usize,
    pub messages: usize,
    pub reasoning: usize,
    pub tool_calls: usize,
    pub tool_results: usize,
    pub serialized_bytes: usize,
}

impl ItemShape {
    pub fn of(items: &[Item]) -> Self {
        let mut shape = ItemShape {
            items: items.len(),
            serialized_bytes: serde_json::to_vec(items).map_or(0, |bytes| bytes.len()),
            ..Default::default()
        };
        for item in items {
            match item {
                Item::Message { .. } => shape.messages += 1,
                Item::Reasoning { .. } => shape.reasoning += 1,
                Item::ToolCall { .. } => shape.tool_calls += 1,
                Item::ToolResult { .. } => shape.tool_results += 1,
            }
        }
        shape
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuxiliaryOutcome {
    Completed { response: ItemShape, usage: Usage },
    Failed { error: String },
}

/// Durable diagnostics for an interceptor-owned provider call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuxiliaryCall {
    pub purpose: String,
    pub provider: ProviderId,
    pub model: String,
    pub system_bytes: usize,
    pub request: ItemShape,
    pub elapsed_ms: u64,
    pub outcome: AuxiliaryOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Meta {
    pub provider: ProviderId,
    pub model: String,
    pub cwd: String,
}

/// Host-observed nested operations, associated with their outer tool call.
/// This audit is replayed as data only: it is never provider-facing conversation
/// and loading it must not execute the source or repeat any nested operation.
/// It also keeps a presentation its call and result cannot rebuild (a shell
/// command's commits or the tests it ran), then with no calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTrace {
    pub call_id: String,
    pub calls: Vec<crate::tool::ExecutionCall>,
    /// Calls after the itemized prefix: counted in the audit, not itemized;
    /// the call log records them.
    #[serde(default, skip_serializing_if = "crate::tool::OmittedCalls::is_empty")]
    pub omitted: crate::tool::OmittedCalls,
    /// Completed presentation, including source, retained when the outer result
    /// is observed through a task collector rather than its original tool, and
    /// for a call whose presentation shows what it did (commits it made, tests
    /// it ran) that
    /// its call and result alone cannot rebuild on resume; then `calls` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<crate::tool::ToolPresentation>,
}

/// One measured provider round trip as journaled: the provider's counts, and
/// our own observation of the request around them.
///
/// Timing rides beside [`Usage`] rather than inside it for the reason
/// `Event::Usage` gives: `Usage` is what the provider measured and nothing else.
/// Both are `None` in journals written before timing was recorded, which is
/// not the same fact as a fast request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSample {
    pub usage: Usage,
    /// Client-observed request time, the scope of `Event::Usage::elapsed`, to
    /// the millisecond.
    pub elapsed: Option<Duration>,
    /// Time to first nonempty generated output, when the provider reported any.
    pub ttft: Option<Duration>,
    /// Each reasoning item's thinking time, in the order of the step's
    /// reasoning items: from the output before its stretch of streamed text
    /// (the request's start for the first) to that stretch's last text. `None`
    /// for an item that streamed no text of its own (redacted thinking, or a
    /// second item inside one stretch). Empty when nothing was measured.
    pub thinking: Vec<Option<Duration>>,
}

impl UsageSample {
    /// To the millisecond: the precision the journal keeps, so a sample reads
    /// back exactly as it was recorded.
    pub fn timed(usage: Usage, elapsed: Duration, ttft: Option<Duration>) -> Self {
        let whole_ms =
            |d: Duration| Duration::from_millis(u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Self {
            usage,
            elapsed: Some(whole_ms(elapsed)),
            ttft: ttft.map(whole_ms),
            thinking: Vec::new(),
        }
    }

    /// The same sample with its reasoning times, to the millisecond.
    pub fn thinking(mut self, thinking: Vec<Option<Duration>>) -> Self {
        self.thinking = thinking
            .into_iter()
            .map(|d| {
                d.map(|d| Duration::from_millis(u64::try_from(d.as_millis()).unwrap_or(u64::MAX)))
            })
            .collect();
        self
    }
}

impl From<Usage> for UsageSample {
    /// A sample with no timing: restored, migrated or synthesized usage.
    fn from(usage: Usage) -> Self {
        Self {
            usage,
            elapsed: None,
            ttft: None,
            thinking: Vec::new(),
        }
    }
}

/// Logical journal facts. Storage owns their codec and atomic batch envelopes.
/// Plugin and execution facts are deliberately not provider-facing `Item`s.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionRecord {
    Item(Item),
    Plugin(PluginRecord),
    Usage(UsageSample),
    AuxiliaryUsage(UsageSample),
    Auxiliary(AuxiliaryCall),
    Execution(ExecutionTrace),
    Compacted(Vec<Item>),
    /// A durable execution fact ([`crate::durable`]).
    Durable(crate::durable::Fact),
}

/// A session reconstructed by a storage backend.
///
/// A struct rather than a tuple because the answer keeps growing a field, and
/// `let (_, _, items)` at three call sites is how the wrong one gets used.
#[derive(Debug, Clone)]
pub struct Loaded {
    pub meta: Meta,
    /// All logical records, including superseded conversation, in journal order.
    pub records: Vec<SessionRecord>,
    pub items: Vec<Item>,
    /// One sample per provider round trip, in the order they happened.
    pub usage: Vec<Usage>,
    /// Interceptor-owned provider calls, retained for diagnostics but excluded
    /// from conversation projection and resumed accounting.
    pub auxiliary: Vec<AuxiliaryCall>,
}

/// The facts are durable, but a derived backend index/metadata update failed.
/// Callers must apply the committed facts and must not repeat the append.
#[derive(Debug)]
pub struct PostCommitError(pub String);

impl std::fmt::Display for PostCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "journal committed; derived metadata update failed: {}",
            self.0
        )
    }
}
impl std::error::Error for PostCommitError {}

/// A required working marker could not be written. No batch append was
/// attempted, so input can be put back without poisoning the session.
#[derive(Debug)]
pub(crate) struct IndexMarkError;

impl std::fmt::Display for IndexMarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not index work before committing it")
    }
}
impl std::error::Error for IndexMarkError {}

/// Another writer holds the journal's lease: the session is open elsewhere, in
/// this process or another. Nothing was opened, read or changed, and opening it
/// again once that writer has gone succeeds. Frontends tell this apart from a
/// journal that cannot be opened at all.
#[derive(Debug)]
pub struct InUse;

impl std::fmt::Display for InUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("session already has a writer")
    }
}
impl std::error::Error for InUse {}

/// A requester owed a reply, carried with a durable request (RFC 0035).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRequest {
    /// The requesting agent's name in the session's agents table.
    pub from: String,
    /// The request id the reply answers.
    pub id: String,
}

/// What a durable inbox entry carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StoredInputKind {
    /// Human input.
    User { text: String },
    /// Agent, runtime or other non-human message text.
    Message {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<crate::item::MessageOrigin>,
        #[serde(default)]
        answer_optional: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<StoredRequest>,
    },
}

/// One durable inbox entry: queued input that is not history yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredInput {
    /// Unique and stable: delivery is keyed by it, acceptance records it.
    pub id: String,
    /// Enqueue order; entries are restored in ascending `(seq, id)`.
    pub seq: u64,
    #[serde(flatten)]
    pub input: StoredInputKind,
}

/// A journal's durable inbox (RFC 0035). Anyone may put; only the journal's
/// lease holder accepts. Implementations live in the storage crate.
pub trait DurableInbox: Send + Sync {
    /// Whether this handle has a backing inbox now, without creating one.
    /// Availability does not promise that any later write will succeed.
    fn available(&self) -> bool {
        true
    }

    /// Insert unless an entry with this id exists. Durable when it returns.
    fn put(&self, input: &StoredInput) -> Result<()>;
    /// Forget accepted entries. Missing ids are not an error.
    fn remove(&self, ids: &[String]) -> Result<()>;
    /// Roll back an unaccepted prepare. A handle that cannot verify absence
    /// (for example after its backing writer retires) must return an error.
    fn cancel_prepared(&self, id: &str) -> Result<()> {
        self.remove(&[id.to_owned()])
    }
    /// Every entry, in enqueue order.
    fn list(&self) -> Result<Vec<StoredInput>>;
}

/// A backend-owned journal writer. No database or terminal types cross this seam.
pub trait SessionWriter: Send + Sync {
    fn path(&self) -> &Path;
    /// Lazily prepare backend-owned working storage, only after the journal
    /// exists. Supported backends return a safe canonical absolute directory;
    /// unsupported or not-yet-created journals return `None`.
    fn scratchpad(&self) -> Result<Option<PathBuf>> {
        Ok(None)
    }
    /// Commit an entire group of facts atomically. Never retry an uncertain write
    /// on the same handle. Backends must not implement this as separate appends.
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()>;
    fn append(&mut self, item: &Item) -> Result<()> {
        self.append_records(&[SessionRecord::Item(item.clone())])
    }
    fn append_usage(&mut self, usage: &Usage) -> Result<()> {
        self.append_records(&[SessionRecord::Usage((*usage).into())])
    }
    fn append_auxiliary(&mut self, call: &AuxiliaryCall) -> Result<()> {
        self.append_records(&[SessionRecord::Auxiliary(call.clone())])
    }
    fn append_compaction(&mut self, items: &[Item]) -> Result<()> {
        self.append_records(&[SessionRecord::Compacted(items.to_vec())])
    }
    fn sync(&mut self) -> Result<()>;
    /// This journal's durable inbox, when the backend keeps one.
    fn durable_inbox(&self) -> Option<std::sync::Arc<dyn DurableInbox>> {
        None
    }
    /// Maintain the backend's index of journals that may need work (RFC
    /// 0035). The index is derived and conservative: a stale entry costs one
    /// load at startup, a missing one loses a resume.
    fn set_working(&mut self, _working: bool) -> Result<()> {
        Ok(())
    }
    /// Ensure the marker actually exists before accepting input. A lazy
    /// writer may need to materialize the journal header first, but must
    /// not append pending input as part of this prerequisite.
    fn prepare_working(&mut self) -> Result<()> {
        self.set_working(true).context(IndexMarkError)
    }
    /// This journal's call log (RFC 0036 § Every call, recorded), when the
    /// backend keeps one: every nested call of its scripts, beside the
    /// journal and never part of it.
    fn call_log(&self) -> Option<std::sync::Arc<dyn crate::call_log::CallLog>> {
        None
    }
}

#[cfg(test)]
mod tests;
