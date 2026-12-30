//! Acknowledged, agent-owned settlement of immediate native plugin facts.

use super::{AuditQueue, Collected, Traced};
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
    /// What the call's result carries that makes it a commit, push or test
    /// run in its execution's activity; before it settles.
    pub(super) fn effects(&self, done: &Done) {
        let kinds = super::activity::effects_of(done);
        if !kinds.is_empty() {
            self.collected
                .lock()
                .unwrap()
                .activity
                .effects(self.ordinal, kinds);
        }
    }

    pub(super) fn settle(&self, result: &str, is_error: bool, computer: Option<String>) {
        if self.settled.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut collected = self.collected.lock().unwrap();
        collected.settle(self.traced, result, is_error, computer);
        // Counted ordinary calls update counts only, not a cloned trace.
        match self.traced {
            Traced::Counted(_) => {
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
        let mut effects = Done::default();
        let (skills, skills_omitted) = done.take_skills();
        let (schedules, schedules_omitted) = done.take_schedules();
        let (messages, messages_omitted) = done.take_messages();
        effects = effects
            .with_skills(skills, skills_omitted)
            .with_schedules(schedules, schedules_omitted)
            .with_messages(messages, messages_omitted);
        let (reply, accepted) = oneshot::channel();
        let settlement = NativeSettlement {
            effects,
            owner,
            records,
            bytes,
            trace: self.clone(),
            result,
            computer: done.metadata.computer.clone(),
            reply,
        };
        if let Err(error) = inbox.push_settlement(FactSettlement::native(settlement)) {
            return Done::err(error);
        }
        match accepted.await {
            Ok(Ok(())) => done,
            Ok(Err(error)) => Done::err(error),
            Err(_) => Done::err("native fact settlement was not acknowledged"),
        }
    }
}

/// Once queued this belongs to the agent, not the interpreter or its receiver.
pub(crate) struct FactSettlement {
    pub(crate) bytes: usize,
    kind: SettlementKind,
}

enum SettlementKind {
    Native(Box<NativeSettlement>),
    Task {
        generation: u64,
        start: crate::task::NestedStart,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

impl FactSettlement {
    fn native(native: NativeSettlement) -> Self {
        Self {
            bytes: native.bytes,
            kind: SettlementKind::Native(Box::new(native)),
        }
    }

    pub(super) async fn start_task(
        inbox: &crate::inbox::Inbox,
        generation: u64,
        tasks: &crate::task::Tasks,
        id: u64,
    ) -> Result<(), String> {
        let start = tasks
            .nested_start(id)
            .ok_or("nested command was cancelled")?;
        let bytes = serde_json::to_vec(&start.fact)
            .map_err(|error| error.to_string())?
            .len();
        let (reply, accepted) = oneshot::channel();
        inbox.push_settlement(Self {
            bytes,
            kind: SettlementKind::Task {
                generation,
                start,
                reply,
            },
        })?;
        accepted
            .await
            .map_err(|_| "nested command start was not acknowledged".to_owned())?
    }

    pub(crate) fn generation(&self) -> u64 {
        match &self.kind {
            SettlementKind::Native(native) => native.generation(),
            SettlementKind::Task { generation, .. } => *generation,
        }
    }

    pub(crate) fn task_journal(&self) -> Option<&std::path::Path> {
        match &self.kind {
            SettlementKind::Native(_) => None,
            SettlementKind::Task { start, .. } => Some(std::path::Path::new(&start.fact.journal)),
        }
    }

    pub(crate) fn proposal(&self) -> anyhow::Result<Vec<SessionRecord>> {
        match &self.kind {
            SettlementKind::Native(native) => native.proposal(),
            SettlementKind::Task { start, .. } => {
                anyhow::ensure!(start.pending(), "nested command was cancelled");
                Ok(vec![SessionRecord::Durable(
                    crate::durable::Fact::TaskStarted(start.fact.clone()),
                )])
            }
        }
    }

    pub(crate) fn committed(&self) {
        if let SettlementKind::Task { start, .. } = &self.kind {
            start.confirm();
        }
    }

    pub(crate) fn finish(self, outcome: Result<(), String>) {
        match self.kind {
            SettlementKind::Native(native) => native.finish(outcome),
            SettlementKind::Task { reply, .. } => {
                let _ = reply.send(outcome);
            }
        }
    }
}

struct NativeSettlement {
    /// What the call did, kept once its facts are accepted.
    effects: Done,
    owner: String,
    records: Vec<PluginRecord>,
    pub(crate) bytes: usize,
    trace: NativeTrace,
    result: String,
    computer: Option<String>,
    reply: oneshot::Sender<Result<(), String>>,
}

impl NativeSettlement {
    fn generation(&self) -> u64 {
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

    pub(crate) fn finish(mut self, outcome: Result<(), String>) {
        match &outcome {
            Ok(()) => {
                self.trace
                    .collected
                    .lock()
                    .unwrap()
                    .keep_effects(self.trace.ordinal, &mut self.effects);
                self.trace.settle(&self.result, false, self.computer)
            }
            Err(error) => self.trace.settle(error, true, self.computer),
        }
        let _ = self.reply.send(outcome);
    }
}
