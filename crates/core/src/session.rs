//! Storage contracts and neutral replay/diagnostic data. No storage implementation.

use crate::item::{Item, Usage};
use crate::plugin::PluginRecord;
use crate::provider::ProviderId;
use anyhow::Result;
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
    /// Calls after the itemized prefix, counted but not recorded.
    #[serde(default, skip_serializing_if = "crate::tool::OmittedCalls::is_empty")]
    pub omitted: crate::tool::OmittedCalls,
    /// Completed presentation, including source, retained when the outer result
    /// is observed through a task collector rather than its original tool, and
    /// for a call whose presentation shows what it did (commits it made, tests
    /// it ran) that
    /// its call and result alone cannot rebuild on resume; then `calls` is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<crate::tool::ToolPresentation>,
    /// Journaled on its own (`Some(true)`), not with a result: a nested
    /// call's settlement, or an execution's audit flushed at a boundary (a
    /// background script's final one included). It belongs to no result's
    /// exchange, even when it happens to follow one. A record journaled with
    /// its result (right after it, in the same commit) is `Some(false)`; see
    /// [`result_audit`]. `None` is a journal from before this was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standalone: Option<bool>,
}

/// The audit journaled with the result at `records[at]`: the execution record
/// the agent writes right after it, in the same commit, for that call. Never a
/// [`standalone`](ExecutionTrace::standalone) one.
///
/// Journals from before `standalone` was written do not mark a background
/// script's final audit, which can land right after its receipt. There, a
/// record after a result the task registry worded as a receipt is not taken:
/// a receipt has no audit of its own (what the work did is its collection's).
/// Such journals also flushed some reports later: [`result_audits`] finds
/// those too.
pub fn result_audit(records: &[SessionRecord], at: usize) -> Option<&ExecutionTrace> {
    let SessionRecord::Item(crate::Item::ToolResult { id, output, .. }) = records.get(at)? else {
        return None;
    };
    let SessionRecord::Execution(trace) = records.get(at + 1)? else {
        return None;
    };
    if trace.call_id != *id {
        return None;
    }
    match trace.standalone {
        Some(standalone) => (!standalone).then_some(trace),
        None => (!is_task_receipt(output)).then_some(trace),
    }
}

/// Every result's audit, by the result's index in `records`, in one pass:
/// [`result_audit`]'s, and for a journal from before the mark, a foreground
/// script's report its writer flushed at a later boundary (after its
/// response's other calls): the first unmarked code execution report for
/// its call ID before that ID's next result. Never a receipt's or a
/// repair's, and never a marked record's.
pub fn result_audits(
    records: &[SessionRecord],
) -> std::collections::HashMap<usize, &ExecutionTrace> {
    let mut audits = std::collections::HashMap::new();
    // Results still waiting for a late report, by call ID.
    let mut waiting: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (at, record) in records.iter().enumerate() {
        match record {
            SessionRecord::Item(crate::Item::ToolResult {
                id,
                output,
                synthetic,
                ..
            }) => {
                waiting.remove(id.as_str());
                if let Some(trace) = result_audit(records, at) {
                    audits.insert(at, trace);
                } else if !matches!(
                    records.get(at + 1),
                    Some(SessionRecord::Execution(trace)) if trace.call_id == *id
                ) && synthetic.is_none()
                    && !is_task_receipt(output)
                {
                    waiting.insert(id, at);
                }
            }
            SessionRecord::Execution(trace)
                if trace.standalone.is_none()
                    && matches!(
                        trace.presentation,
                        Some(crate::tool::ToolPresentation::CodeExecution(_))
                    ) =>
            {
                if let Some(at) = waiting.remove(trace.call_id.as_str()) {
                    audits.insert(at, trace);
                }
            }
            _ => {}
        }
    }
    audits
}

/// Whether a result is a background task's receipt, as the task registry
/// words one: a `future_id`, the hint that it is not the result, and a
/// reason saying it went to the background, explicitly or after its
/// foreground wait. It decides only for records from before `standalone`.
fn is_task_receipt(output: &str) -> bool {
    output.trim_start().starts_with('{')
        && output.contains("future_id")
        && serde_json::from_str::<serde_json::Value>(output).is_ok_and(|receipt| {
            receipt.get("future_id").is_some()
                && receipt
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|reason| {
                        reason == "background"
                            || (reason.starts_with("still running after")
                                && reason.ends_with("moved to the background rather than stopped"))
                    })
                && receipt
                    .get("hint")
                    .and_then(serde_json::Value::as_str)
                    // Earlier registries began it "No polling is needed."
                    .is_some_and(|hint| {
                        hint.starts_with("This is not the result")
                            || hint.starts_with("No polling is needed.")
                    })
        })
}

/// Pairs the results in `items`, a history replayed from `records`, with
/// the journal records they came from: for each result in `items`, in order,
/// the index of its record. Results are paired per call ID from the end, as
/// history after a compaction keeps the latest; one with no record is `None`.
/// A call ID reused within one conversation is not otherwise told apart
/// (docs/TODO.md).
pub fn result_records(items: &[crate::Item], records: &[SessionRecord]) -> Vec<Option<usize>> {
    let mut journaled: std::collections::HashMap<&str, Vec<usize>> = Default::default();
    for (at, record) in records.iter().enumerate() {
        if let SessionRecord::Item(crate::Item::ToolResult { id, .. }) = record {
            journaled.entry(id.as_str()).or_default().push(at);
        }
    }
    let mut paired: Vec<Option<usize>> = items
        .iter()
        .rev()
        .filter_map(|item| match item {
            crate::Item::ToolResult { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .map(|id| journaled.get_mut(id).and_then(Vec::pop))
        .collect();
    paired.reverse();
    paired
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
    /// Insert unless an entry with this id exists. Durable when it returns.
    fn put(&self, input: &StoredInput) -> Result<()>;
    /// Forget accepted entries. Missing ids are not an error.
    fn remove(&self, ids: &[String]) -> Result<()>;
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
}

#[cfg(test)]
mod tests;
