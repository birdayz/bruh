//! Every nested call of a script, recorded beside the journal (RFC 0036
//! § Every call, recorded; `docs/specs/scripting.md` § The call log).
//!
//! The journal keeps an execution's itemized prefix and its activity; the
//! call log keeps every call, itemized or not, as it settled. It is not
//! provider history, never sent to a model and never read on resume: only a
//! frontend paging one execution's calls reads it. Storage belongs to the
//! session store ([`CallLog`]); core buffers what settles ([`CallQueue`]) and
//! hands it over at the agent boundaries the audit is flushed at, and when an
//! execution ends.

use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::tool::ActivityKind;

/// The most of a call's arguments, and of its result, a record keeps. Longer
/// ones are clipped on a character boundary; the record keeps the full size.
pub const CALL_TEXT_BYTES: usize = 64 * 1024;

/// What one journal's call log holds in full (each agent's journal has its
/// own). Past it, a call is recorded without its arguments and result; past
/// twice it, only counted.
pub const CALL_LOG_BYTES: u64 = 256 * 1024 * 1024;

/// Most calls one page returns, whatever was asked for.
pub const CALL_PAGE_LIMIT: usize = 200;

/// One activity group a call counts in: its kind, and for a tool group the
/// tool's name. Recorded with the call, so selecting a group's calls is a
/// scan, never a second classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallGroup {
    pub kind: ActivityKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One settled call of one execution, as the log records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggedCall {
    /// The execution's own call: the outer tool call's id.
    pub execution: String,
    /// Its place among all the execution's calls, from 0, itemized or not.
    pub ordinal: u64,
    pub name: String,
    /// The activity groups it counts in: one, or each effect its result
    /// carried (a commit and a push).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<CallGroup>,
    /// Its arguments as given, at most [`CALL_TEXT_BYTES`].
    #[serde(default)]
    pub arguments: String,
    /// The arguments' full size in bytes.
    #[serde(default)]
    pub arguments_bytes: u64,
    /// Its result as the script saw it, at most [`CALL_TEXT_BYTES`].
    #[serde(default)]
    pub result: String,
    /// The result's full size in bytes.
    #[serde(default)]
    pub result_bytes: u64,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Recorded without its arguments and result: the journal's log had
    /// passed [`CALL_LOG_BYTES`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bare: bool,
}

impl LoggedCall {
    /// A call as it was admitted, its arguments clipped to
    /// [`CALL_TEXT_BYTES`] with their full size kept.
    pub fn admitted(execution: &str, ordinal: u64, name: &str, arguments: &str) -> Self {
        Self {
            execution: execution.to_owned(),
            ordinal,
            name: name.to_owned(),
            groups: Vec::new(),
            arguments: clipped(arguments),
            arguments_bytes: arguments.len() as u64,
            result: String::new(),
            result_bytes: 0,
            is_error: false,
            computer: None,
            elapsed_ms: None,
            bare: false,
        }
    }

    /// The call as it settled: the groups it counted in and its `result`,
    /// clipped like its arguments.
    pub fn settled(
        mut self,
        groups: Vec<CallGroup>,
        result: &str,
        is_error: bool,
        computer: Option<String>,
        elapsed_ms: Option<u64>,
    ) -> Self {
        self.groups = groups;
        self.result = clipped(result);
        self.result_bytes = result.len() as u64;
        self.is_error = is_error;
        self.computer = computer;
        self.elapsed_ms = elapsed_ms;
        self
    }

    /// Without its arguments and result, sizes kept.
    pub fn bare(mut self) -> Self {
        self.arguments.clear();
        self.result.clear();
        self.bare = true;
        self
    }

    /// Whether it is one of `filter`'s calls.
    pub fn selected(&self, filter: Option<&CallFilter>) -> bool {
        filter.is_none_or(|filter| filter.selects(&self.groups))
    }
}

fn clipped(text: &str) -> String {
    text[..text.floor_char_boundary(CALL_TEXT_BYTES)].to_owned()
}

/// One activity group's calls: those of `kind`, and with
/// [`ActivityKind::Tool`] and a name, only that tool's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallFilter {
    pub kind: ActivityKind,
    pub name: Option<String>,
}

impl CallFilter {
    pub fn selects(&self, groups: &[CallGroup]) -> bool {
        groups.iter().any(|group| {
            group.kind == self.kind
                && (self.kind != ActivityKind::Tool
                    || self.name.is_none()
                    || group.name == self.name)
        })
    }
}

/// A range of one execution's calls, in the order they ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallPage {
    pub calls: Vec<LoggedCall>,
    /// How many calls the selection has, past this page too.
    pub total: u64,
    /// The execution's calls the log only counted, past twice its bound: in
    /// no selection and not in `total`.
    pub unrecorded: u64,
    /// The execution's calls the log holds, in any selection: with
    /// `unrecorded`, every call it knows of under this call id.
    pub recorded: u64,
}

/// A journal's call log (each agent's journal has its own). Blocking I/O;
/// backends own the layout.
pub trait CallLog: Send + Sync {
    /// `execution` starts: whatever the log holds of an earlier execution
    /// with the same call id (ids repeat with some providers) is dropped.
    fn begin(&self, execution: &str) -> Result<()>;
    /// Record settled calls, of any executions, in any order. Once the log
    /// holds [`CALL_LOG_BYTES`] a call is kept [`LoggedCall::bare`], and past
    /// twice that only counted.
    fn append(&self, calls: &[LoggedCall]) -> Result<()>;
    /// `limit` (at most [`CALL_PAGE_LIMIT`]) of `execution`'s calls from
    /// `offset`, counted within `filter`'s selection, in ordinal order.
    /// `None` when the log has nothing of `execution`.
    fn page(
        &self,
        execution: &str,
        filter: Option<&CallFilter>,
        offset: usize,
        limit: usize,
    ) -> Result<Option<CallPage>>;
}

/// Why [`execution_page`] has no page to give.
#[derive(Debug)]
pub enum PageError {
    /// The log has nothing of the execution: it ran before calls were
    /// logged, or its log is gone.
    Missing,
    /// The log knows of a different number of calls under the call id than
    /// the reader's script made: another execution's, or not all of this one.
    Mismatch,
    /// Reading the log failed.
    Failed(anyhow::Error),
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => f.write_str(
                "The call log has no calls of this script: it ran before calls were logged, or its log is gone",
            ),
            Self::Mismatch => f.write_str(
                "The call log holds another execution with this call id, or not all of this script's calls",
            ),
            Self::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for PageError {}

/// A page of `execution`'s calls for a reader that knows how many calls its
/// script made (`expected_total`): refused when the log holds another number
/// under that call id, as a reused id would. One rule for every reader, the
/// web's `ListExecutionCalls` and whatever else reads a store's log.
pub fn execution_page(
    log: &dyn CallLog,
    execution: &str,
    filter: Option<&CallFilter>,
    offset: usize,
    limit: usize,
    expected_total: Option<u64>,
) -> std::result::Result<CallPage, PageError> {
    let page = log
        .page(execution, filter, offset, limit)
        .map_err(PageError::Failed)?
        .ok_or(PageError::Missing)?;
    if expected_total.is_some_and(|expected| page.recorded + page.unrecorded != expected) {
        return Err(PageError::Mismatch);
    }
    Ok(page)
}

/// Pending records past which a flush is started without waiting for the
/// next agent boundary, so a long script does not hold its calls in memory.
const FLUSH_BYTES: usize = 8 * 1024 * 1024;
/// Pending records past which new ones are dropped, when flushes fall behind
/// what settles.
const PENDING_BYTES: usize = 64 * 1024 * 1024;

/// An agent's settled calls on their way to its journal's call log.
#[derive(Clone, Default)]
pub(crate) struct CallQueue(Arc<CallQueueInner>);

#[derive(Default)]
struct CallQueueInner {
    state: Mutex<Pending>,
    /// Held while appending, so batches reach the log one at a time.
    flushing: Mutex<()>,
}

#[derive(Default)]
struct Pending {
    /// The journal's log and the generation it belongs to.
    sink: Option<(u64, Arc<dyn CallLog>)>,
    calls: Vec<LoggedCall>,
    bytes: usize,
}

impl CallQueue {
    /// Calls settled in `generation` from now on go to `log`; what is
    /// pending goes to the log it was for first.
    pub(crate) fn attach(&self, generation: u64, log: Option<Arc<dyn CallLog>>) {
        self.flush();
        let mut state = self.0.state.lock().unwrap();
        state.sink = log.map(|log| (generation, log));
        state.calls.clear();
        state.bytes = 0;
    }

    /// Queue `call`, settled in `generation`. A call of a session no longer
    /// attached, or one with no log, is dropped. Starts a flush when enough
    /// is pending.
    pub(crate) fn push(&self, generation: u64, call: LoggedCall) {
        let full = {
            let mut state = self.0.state.lock().unwrap();
            if state
                .sink
                .as_ref()
                .is_none_or(|(owner, _)| *owner != generation)
            {
                return;
            }
            let size = call.arguments.len() + call.result.len() + call.name.len();
            if state.bytes + size > PENDING_BYTES {
                return;
            }
            state.bytes += size;
            state.calls.push(call);
            state.bytes >= FLUSH_BYTES
        };
        if full {
            self.flush_soon();
        }
    }

    /// Flush off the async executor when there is one, else now.
    pub(crate) fn flush_soon(&self) {
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let queue = self.clone();
                drop(runtime.spawn_blocking(move || queue.flush()));
            }
            Err(_) => self.flush(),
        }
    }

    /// Hand what is pending to the log. A failed append loses that batch: the
    /// log is a record for reading, and the activity still counts its calls.
    pub(crate) fn flush(&self) {
        let _flushing = self.0.flushing.lock().unwrap();
        self.flush_locked();
    }

    fn flush_locked(&self) {
        let (log, calls) = {
            let mut state = self.0.state.lock().unwrap();
            if state.calls.is_empty() {
                return;
            }
            state.bytes = 0;
            let calls = std::mem::take(&mut state.calls);
            match &state.sink {
                Some((_, log)) => (log.clone(), calls),
                None => return,
            }
        };
        let _ = log.append(&calls);
    }

    /// `execution`, of `generation`, starts: the log drops what it holds of
    /// an earlier execution with its call id, after what is pending (which
    /// may be that execution's) has reached it.
    pub(crate) fn begin(&self, generation: u64, execution: &str) {
        let _flushing = self.0.flushing.lock().unwrap();
        self.flush_locked();
        let log = match &self.0.state.lock().unwrap().sink {
            Some((owner, log)) if *owner == generation => log.clone(),
            _ => return,
        };
        let _ = log.begin(execution);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Memory(Mutex<Vec<LoggedCall>>);
    impl CallLog for Memory {
        fn begin(&self, execution: &str) -> Result<()> {
            self.0
                .lock()
                .unwrap()
                .retain(|call| call.execution != execution);
            Ok(())
        }
        fn append(&self, calls: &[LoggedCall]) -> Result<()> {
            self.0.lock().unwrap().extend_from_slice(calls);
            Ok(())
        }
        fn page(
            &self,
            execution: &str,
            _: Option<&CallFilter>,
            offset: usize,
            limit: usize,
        ) -> Result<Option<CallPage>> {
            let calls: Vec<_> = self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|call| call.execution == execution)
                .cloned()
                .collect();
            if calls.is_empty() {
                return Ok(None);
            }
            let recorded = calls.len() as u64;
            Ok(Some(CallPage {
                calls: calls.into_iter().skip(offset).take(limit).collect(),
                total: recorded,
                unrecorded: 0,
                recorded,
            }))
        }
    }

    /// A page is refused when the log holds another number of calls under
    /// the id than the reader's script made, and missing when it holds none.
    #[test]
    fn an_execution_page_checks_the_scripts_call_count() {
        let log = Memory::default();
        log.append(&[call(0), call(1), call(2)]).unwrap();
        let page = execution_page(&log, "x", None, 1, 10, Some(3)).unwrap();
        assert_eq!(
            page.calls.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(execution_page(&log, "x", None, 0, 10, None).is_ok());
        assert!(matches!(
            execution_page(&log, "x", None, 0, 10, Some(4)),
            Err(PageError::Mismatch)
        ));
        assert!(matches!(
            execution_page(&log, "y", None, 0, 10, Some(3)),
            Err(PageError::Missing)
        ));
    }

    fn call(ordinal: u64) -> LoggedCall {
        LoggedCall::admitted("x", ordinal, "read", "{}").settled(
            Vec::new(),
            "ok",
            false,
            None,
            None,
        )
    }

    #[test]
    fn calls_reach_the_attached_log_only_from_its_generation() {
        let queue = CallQueue::default();
        queue.push(1, call(0));
        let log = Arc::new(Memory::default());
        queue.attach(2, Some(log.clone()));
        queue.push(1, call(1));
        queue.push(2, call(2));
        queue.flush();
        let ordinals: Vec<_> = log.0.lock().unwrap().iter().map(|c| c.ordinal).collect();
        assert_eq!(ordinals, [2]);
    }

    #[test]
    fn an_execution_that_begins_drops_an_earlier_one_of_its_id_pending_or_not() {
        let queue = CallQueue::default();
        let log = Arc::new(Memory::default());
        queue.attach(1, Some(log.clone()));
        queue.push(1, call(0));
        queue.flush();
        queue.push(1, call(1));
        queue.begin(1, "x");
        queue.push(1, call(5));
        queue.flush();
        let ordinals: Vec<_> = log.0.lock().unwrap().iter().map(|c| c.ordinal).collect();
        assert_eq!(ordinals, [5]);
    }

    #[test]
    fn texts_are_clipped_with_their_full_size_kept() {
        let long = "é".repeat(CALL_TEXT_BYTES);
        let call = LoggedCall::admitted("x", 0, "bash", &long).settled(
            Vec::new(),
            "ok",
            false,
            None,
            None,
        );
        assert!(call.arguments.len() <= CALL_TEXT_BYTES);
        assert!(long.starts_with(&call.arguments));
        assert_eq!(call.arguments_bytes, long.len() as u64);
        let bare = call.bare();
        assert!(bare.arguments.is_empty() && bare.bare);
        assert_eq!(bare.arguments_bytes, long.len() as u64);
    }

    #[test]
    fn a_tool_filter_selects_by_name_and_other_kinds_by_kind() {
        let groups = vec![
            CallGroup {
                kind: ActivityKind::Commit,
                name: None,
            },
            CallGroup {
                kind: ActivityKind::Push,
                name: None,
            },
        ];
        let push = CallFilter {
            kind: ActivityKind::Push,
            name: None,
        };
        assert!(push.selects(&groups));
        let tool = |name: &str| CallFilter {
            kind: ActivityKind::Tool,
            name: Some(name.into()),
        };
        let zigbee = vec![CallGroup {
            kind: ActivityKind::Tool,
            name: Some("zigbee.list".into()),
        }];
        assert!(tool("zigbee.list").selects(&zigbee));
        assert!(!tool("zigbee.set").selects(&zigbee));
        assert!(!tool("zigbee.list").selects(&groups));
    }
}
