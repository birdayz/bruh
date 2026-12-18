//! Acknowledged, agent-owned settlement of immediate native plugin facts.

use super::{AuditQueue, Collected, Effects, Traced};
use crate::plugin::PluginRecord;
use crate::session::{ExecutionTrace, SessionRecord};
use crate::tool::Done;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// Pending facts are bounded independently of the interpreter's own limits.
pub(crate) const MAX_PENDING: usize = 128;
pub(crate) const MAX_PENDING_BYTES: usize = 1024 * 1024;
const MAX_RECORDS: usize = 128;

/// The host's identity for one nested call. No part of this authority reaches
/// guest code, including the plugin owner attached by the native wrapper.
#[derive(Clone)]
pub(super) struct NativeTrace {
    /// The call's place in the audit's order.
    pub(super) ordinal: u64,
    pub(super) audit: AuditQueue,
    pub(super) generation: u64,
    pub(super) call_id: String,
    pub(super) collected: Arc<Mutex<Collected>>,
    pub(super) traced: Traced,
    pub(super) settled: Arc<AtomicBool>,
}

impl NativeTrace {
    pub(super) fn settle(&self, result: &str, is_error: bool, computer: Option<String>) {
        let mut collected = self.collected.lock().unwrap();
        self.settle_locked(&mut collected, result, is_error, computer);
    }

    /// [`Self::settle`] under a guard the caller already holds.
    fn settle_locked(
        &self,
        collected: &mut Collected,
        result: &str,
        is_error: bool,
        computer: Option<String>,
    ) {
        if self.settled.swap(true, Ordering::AcqRel) {
            return;
        }
        collected.settle(self.traced, result, is_error, computer);
        // Counted ordinary calls update counts only, not a cloned trace.
        match self.traced {
            Traced::Counted => {
                if let Some(trace) = self
                    .audit
                    .0
                    .lock()
                    .unwrap()
                    .get_mut(&(self.generation, self.call_id.clone()))
                {
                    trace.omitted = collected.omitted;
                }
            }
            Traced::Itemized(..) => {
                self.audit.0.lock().unwrap().insert(
                    (self.generation, self.call_id.clone()),
                    ExecutionTrace {
                        call_id: self.call_id.clone(),
                        calls: collected.trace.clone(),
                        omitted: collected.omitted,
                        presentation: None,
                        standalone: Some(true),
                    },
                );
            }
        }
    }

    /// Only actual fact acceptance needs a durable copy. Build the proposed
    /// success without publishing it before preflight and append succeed.
    fn proposal(&self, result: &str, computer: Option<String>) -> ExecutionTrace {
        let collected = self.collected.lock().unwrap();
        let mut proposed = Collected {
            trace: collected.trace.clone(),
            trace_bytes: collected.trace_bytes,
            omitted: collected.omitted,
            ..Default::default()
        };
        proposed.settle(self.traced, result, false, computer);
        ExecutionTrace {
            call_id: self.call_id.clone(),
            calls: proposed.trace,
            omitted: proposed.omitted,
            presentation: None,
            standalone: Some(true),
        }
    }

    /// Called in the tracked native completion, before delivering its Done to
    /// the observer. A cancelled observer therefore cannot lose submitted facts.
    pub(super) async fn accept(
        &self,
        mut done: Done,
        inbox: &crate::inbox::Inbox,
        declared: bool,
    ) -> Done {
        let owner = match done.records_owner.take() {
            Some(owner) => owner,
            None => return Done::err("tool is not registered to emit plugin records"),
        };
        let records = std::mem::take(&mut done.records);
        if let Err(error) = crate::plugin::validate_owned(&owner, &records) {
            return Done::err(crate::diagnostics::model_error(&error));
        }
        if records.len() > MAX_RECORDS {
            return Done::err(format!(
                "native fact settlement exceeds {MAX_RECORDS} records"
            ));
        }
        let bytes = records.iter().try_fold(0usize, |bytes, record| {
            serde_json::to_vec(record)
                .ok()
                .and_then(|record| bytes.checked_add(record.len()))
        });
        let Some(bytes) = bytes.filter(|bytes| *bytes <= MAX_PENDING_BYTES) else {
            return Done::err(format!(
                "native fact settlement exceeds {MAX_PENDING_BYTES} bytes"
            ));
        };
        let result = match done.code_value(declared) {
            Ok(value) => super::excerpt(&value.to_string(), 4096),
            Err(error) => return Done::err(error),
        };
        // What the call did goes with its facts and is kept by the agent when
        // it accepts them, before replying: a caller dropped after that (a
        // script that timed out) cannot lose what the conversation now holds.
        let effects = Effects::take(&mut done);
        // Counted before submission, so the execution's result waits for it.
        {
            let mut collected = self.collected.lock().unwrap();
            if collected.closed {
                return Done::err("the execution ended before its facts were submitted");
            }
            collected.settling += 1;
        }
        let fence = Fence(self.collected.clone());
        let (reply, accepted) = oneshot::channel();
        let settlement = FactSettlement {
            fence,
            effects,
            owner,
            records,
            bytes,
            trace: self.clone(),
            result,
            computer: done.metadata.computer.clone(),
            reply,
        };
        if let Err(error) = inbox.push_settlement(settlement) {
            return Done::err(error);
        }
        match accepted.await {
            Ok(Ok(())) => done,
            Ok(Err(error)) => Done::err(error),
            Err(_) => Done::err("native fact settlement was not acknowledged"),
        }
    }
}

/// One submitted settlement its execution's result waits for, released when
/// the agent has answered it or dropped it unanswered.
struct Fence(std::sync::Arc<Mutex<Collected>>);

impl Drop for Fence {
    fn drop(&mut self) {
        let fence = {
            let mut collected = self.0.lock().unwrap();
            collected.settling -= 1;
            collected.fence.clone()
        };
        fence.notify_waiters();
    }
}

/// Once queued this belongs to the agent, not the interpreter or its receiver.
pub(crate) struct FactSettlement {
    /// Released after the outcome is in the collector.
    fence: Fence,
    /// What the call did, kept once its facts are accepted.
    effects: Effects,
    owner: String,
    records: Vec<PluginRecord>,
    pub(crate) bytes: usize,
    trace: NativeTrace,
    result: String,
    computer: Option<String>,
    reply: oneshot::Sender<Result<(), String>>,
}

impl FactSettlement {
    pub(crate) fn generation(&self) -> u64 {
        self.trace.generation
    }

    pub(crate) fn proposal(&self) -> anyhow::Result<Vec<SessionRecord>> {
        crate::plugin::validate_owned(&self.owner, &self.records)?;
        let mut records = Vec::with_capacity(self.records.len() + 1);
        records.push(SessionRecord::Execution(
            self.trace.proposal(&self.result, self.computer.clone()),
        ));
        records.extend(self.records.iter().cloned().map(SessionRecord::Plugin));
        Ok(records)
    }

    pub(crate) fn finish(self, outcome: Result<(), String>) {
        // The load and its call's success are kept under one guard: the
        // execution's result has both or, refused, neither.
        {
            let mut collected = self.trace.collected.lock().unwrap();
            match &outcome {
                Ok(()) => {
                    collected.keep(self.trace.ordinal, self.effects);
                    self.trace
                        .settle_locked(&mut collected, &self.result, false, self.computer)
                }
                Err(error) => self
                    .trace
                    .settle_locked(&mut collected, error, true, self.computer),
            }
        }
        drop(self.fence);
        let _ = self.reply.send(outcome);
    }
}
