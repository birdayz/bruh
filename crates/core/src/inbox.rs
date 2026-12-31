//! Conversation input and immediate session controls.
//!
//! Producers can enqueue while [`Agent`](crate::Agent) is mutably borrowed by a
//! provider or tool future. The queue is not conversation history: only the
//! agent drains it, through [`State`](crate::state::State), at a point where no
//! tool call is missing its result. A separate control mailbox accepts plugin
//! facts during asynchronous work, without adding conversation items.

use crate::action::{Action, Desired, PendingAction, Settings, Snapshot};
use crate::item::MessageOrigin;
use crate::plugin::{PluginControl, PluginInput};
use crate::provider::{EffortOptions, ProviderId};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, watch};

/// The most entries one provider request may acquire from the inbox.
pub const MAX_DRAIN_ENTRIES: usize = 32;
/// The most human/feedback text one provider request normally acquires from the inbox.
pub const MAX_DRAIN_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Entry {
    User(String),
    Plugin { input: PluginInput, generation: u64 },
    TaskFinished(u64),
    Action(PendingAction),
}

impl Entry {
    fn is_feedback(&self) -> bool {
        matches!(
            self,
            Self::TaskFinished(_)
                | Self::Plugin {
                    input: PluginInput {
                        origin: Some(MessageOrigin::Agent | MessageOrigin::Runtime),
                        ..
                    },
                    ..
                }
        )
    }

    fn is_stale(&self, current_generation: u64) -> bool {
        matches!(self, Self::Plugin { generation, .. } if *generation != current_generation)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Envelope {
    order: u64,
    pub input_id: Option<u64>,
    pub entry: Entry,
    /// The entry's durable inbox identity, even if its put failed (RFC 0035).
    pub stored: Option<Stored>,
}

/// A conversation's journal path and its durable inbox, replaced together.
type SessionIdentity = (
    Option<std::path::PathBuf>,
    Option<Arc<dyn crate::session::DurableInbox>>,
);

/// The id and inbox assigned to a queued entry, not proof it reached disk.
#[derive(Clone)]
pub(crate) struct Stored {
    pub id: String,
    pub request: Option<crate::session::StoredRequest>,
    /// The inbox the put targeted, for cleanup even after a session switch.
    pub store: Arc<dyn crate::session::DurableInbox>,
}

impl std::fmt::Debug for Stored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stored")
            .field("id", &self.id)
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Stored {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.request == other.request
            && Arc::ptr_eq(&self.store, &other.store)
    }
}

impl Eq for Stored {}

impl Stored {
    /// Forget entries that were accepted or will never be.
    pub(crate) fn forget(stored: impl IntoIterator<Item = Stored>) {
        let mut by_store: Vec<(Arc<dyn crate::session::DurableInbox>, Vec<String>)> = Vec::new();
        for entry in stored {
            match by_store
                .iter_mut()
                .find(|(store, _)| Arc::ptr_eq(store, &entry.store))
            {
                Some((_, ids)) => ids.push(entry.id),
                None => by_store.push((entry.store, vec![entry.id])),
            }
        }
        for (store, ids) in by_store {
            // Best effort: an entry left behind is restored once and then
            // skipped, because its acceptance is in the journal.
            let _ = store.remove(&ids);
        }
    }
}

impl std::ops::Deref for Envelope {
    type Target = Entry;
    fn deref(&self) -> &Entry {
        &self.entry
    }
}

/// A producer has reserved this stored id but has not finished enqueueing it.
struct Putting {
    store: Arc<dyn crate::session::DurableInbox>,
    generation: u64,
    /// A replay into the original journal claimed a put invalidated by a switch.
    restored_input: Option<u64>,
}

#[derive(Default)]
struct Queue {
    entries: VecDeque<Envelope>,
    next_entry: u64,
    /// The current journal's durable inbox, when it has one.
    durable: Option<Arc<dyn crate::session::DurableInbox>>,
    durable_epoch: u64,
    putting: HashMap<String, Putting>,
    owned_replies: std::collections::BTreeSet<String>,
    reply_inventory_unknown: bool,
    /// A keyed reply can cross reload generations, never this boundary.
    reply_generation_floor: u64,
    staged_replies: HashMap<String, Stored>,
    blocked_request_inputs: std::collections::BTreeSet<String>,
    blocked_request_deliveries: std::collections::BTreeSet<u64>,
    delivery: crate::delivery::Ledger,
    messages: crate::messaging::Ledger,
    controls: VecDeque<PluginControl>,
    settlements: VecDeque<crate::execution::FactSettlement>,
    settlement_bytes: usize,
    control_work: std::collections::BTreeSet<String>,
    generation: u64,
    next_action: u64,
    revision: u64,
    running: Option<PendingAction>,
    running_base: Option<Settings>,
    boundary_compaction: Option<u64>,
    catalogs: std::collections::BTreeMap<(ProviderId, String), EffortOptions>,
    settings: Option<Settings>,
    session_path: Option<std::path::PathBuf>,
    pending_switch: Option<crate::switching::SwitchRequest>,
    sealed_for_switch: bool,
    turn_from_handoff: bool,
    next_switch: u64,
}

impl Queue {
    fn enqueue(&mut self, entry: Entry) -> Option<u64> {
        self.enqueue_stored(entry, None)
    }

    fn enqueue_stored(&mut self, entry: Entry, stored: Option<Stored>) -> Option<u64> {
        let input_id = match &entry {
            Entry::User(text) => Some(self.delivery.enqueue(self.generation, None, text, None)),
            Entry::Plugin { input, generation } => input
                .text
                .as_ref()
                .map(|text| self.delivery.enqueue(*generation, input.origin, text, None)),
            Entry::TaskFinished(id) => Some(self.delivery.enqueue(
                self.generation,
                Some(MessageOrigin::Runtime),
                &format!("Task {id} completion"),
                Some(*id),
            )),
            Entry::Action(_) => None,
        };
        self.next_entry += 1;
        self.entries.push_back(Envelope {
            order: self.next_entry,
            input_id,
            entry,
            stored,
        });
        input_id
    }

    fn delivery_snapshot(&self) -> crate::delivery::Snapshot {
        let mut inputs: Vec<_> = self.delivery.inputs.iter().cloned().collect();
        let mut blocked = self.running.as_ref().map(|action| action.id);
        for envelope in &self.entries {
            if let Entry::Action(action) = &envelope.entry {
                blocked = blocked.or(Some(action.id));
            }
            if !envelope.is_feedback()
                && let Some(input) = inputs
                    .iter_mut()
                    .find(|input| Some(input.id) == envelope.input_id)
            {
                input.blocked_by_action = blocked;
            }
        }
        crate::delivery::Snapshot {
            owner: self.delivery.owner.clone(),
            generation: self.generation,
            revision: self.delivery.revision,
            inputs,
            waits: self.delivery.waits.clone(),
        }
    }

    fn publish_delivery(&mut self) {
        self.delivery.prune();
        self.delivery.revision += 1;
        if let Some((_, tx)) = &self.delivery.reporter {
            let _ = tx.send(crate::Event::Delivery(self.delivery_snapshot()));
        }
    }

    /// Feedback cannot postpone an idle command, but preceding user intent can.
    fn next_action_index(&self) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .find(|(_, entry)| !entry.is_feedback() && !entry.is_stale(self.generation))
            .filter(|(_, entry)| matches!(entry.entry, Entry::Action(_)))
            .map(|(index, _)| index)
    }

    fn claim_action(&mut self, index: usize) -> PendingAction {
        let Some(Envelope {
            entry: Entry::Action(mut action),
            ..
        }) = self.entries.remove(index)
        else {
            unreachable!()
        };
        if self.boundary_compaction == Some(action.id) {
            self.boundary_compaction = None;
        }
        action.running = true;
        self.running_base = self.settings.clone();
        self.running = Some(action.clone());
        action
    }

    /// Queue positions the next boundary can take, respecting both budgets
    /// and command ordering. Waiting for input must not consume the slice.
    fn next_slice(&self) -> Vec<usize> {
        let mut user_blocked = self.user_intents_blocked();
        let generation = self.generation;
        let entries = &self.entries;
        let mut out = Vec::new();
        let mut bytes: usize = 0;
        let mut index = 0;

        while out.len() < MAX_DRAIN_ENTRIES {
            let Some(next) = entries.get(index) else {
                break;
            };
            if matches!(next.entry, Entry::Action(_)) {
                user_blocked = true;
                index += 1;
                continue;
            }
            let stale = next.is_stale(generation);
            if user_blocked && !next.is_feedback() && !stale {
                index += 1;
                continue;
            }
            let next_bytes = match &next.entry {
                Entry::User(text) => text.len(),
                Entry::Plugin { input, .. } if !stale => input.text.as_ref().map_or(0, String::len),
                Entry::Plugin { .. } | Entry::TaskFinished(_) => 0,
                Entry::Action(_) => unreachable!(),
            };
            if !out.is_empty() && bytes.saturating_add(next_bytes) > MAX_DRAIN_BYTES {
                break;
            }
            bytes = bytes.saturating_add(next_bytes);
            out.push(index);
            index += 1;
        }
        out
    }

    fn user_intents_blocked(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|action| action.generation == self.generation)
    }

    fn desired(&self) -> Option<Desired> {
        // A running command may have published effective settings but not yet
        // finished. Project it from its original base, never cycle it twice.
        let running = self
            .running
            .as_ref()
            .filter(|action| action.generation == self.generation);
        let mut settings = running
            .and(self.running_base.as_ref())
            .or(self.settings.as_ref())?
            .clone();
        let mut model_pending = false;
        let mut effort_pending = false;
        let mut resolved = true;
        for pending in running
            .into_iter()
            .chain(self.entries.iter().filter_map(|entry| {
                if let Entry::Action(action) = &entry.entry {
                    Some(action)
                } else {
                    None
                }
            }))
        {
            match &pending.action {
                Action::Select {
                    provider,
                    model,
                    effort,
                } => {
                    settings = Settings {
                        provider: provider.clone(),
                        model: model.clone(),
                        effort: effort.clone(),
                    };
                    model_pending = true;
                    effort_pending = true;
                    resolved = true;
                }
                Action::Effort(Some(effort)) => {
                    settings.effort = Some(effort.clone());
                    effort_pending = true;
                    resolved = true;
                }
                Action::CycleEffort => {
                    effort_pending = true;
                    if let Some(options) = self
                        .catalogs
                        .get(&(settings.provider.clone(), settings.model.clone()))
                    {
                        if resolved && !options.levels.is_empty() {
                            let current = settings.effort.as_deref().or(options.default.as_deref());
                            let next = current
                                .and_then(|value| {
                                    options.levels.iter().position(|level| level == value)
                                })
                                .map_or(0, |at| (at + 1) % options.levels.len());
                            settings.effort = Some(options.levels[next].clone());
                        } else {
                            resolved = false;
                        }
                    } else {
                        resolved = false;
                    }
                }
                Action::Resume(_) => break,
                _ => {}
            }
        }
        let effort_label = resolved.then(|| {
            settings
                .effort
                .clone()
                .or_else(|| {
                    self.catalogs
                        .get(&(settings.provider.clone(), settings.model.clone()))
                        .and_then(|options| options.default.clone())
                })
                .unwrap_or_else(|| "default".into())
        });
        Some(Desired {
            settings,
            effort_label,
            model_pending,
            effort_pending,
        })
    }
}

fn validate_message_identity(
    queue: &Queue,
    identity: &crate::messaging::Identity,
) -> Result<(), String> {
    if !queue.messages.live {
        return Err("session owner has ended".into());
    }
    if queue.delivery.owner != identity.owner
        || queue.generation != identity.generation
        || queue.session_path != identity.session
    {
        return Err("session incarnation changed".into());
    }
    Ok(())
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageSettlement {
    Waiting,
    Acquired,
    Returned,
}

struct Inner {
    queue: Mutex<Queue>,
    message_settlement: Mutex<()>,
    agent_message_order: Mutex<()>,
    // Serialize a restore snapshot through enqueue with deleting a prepared file.
    prepared_restore: Mutex<()>,
    #[cfg(test)]
    prepared_cancel_waiting: Mutex<Option<Arc<Notify>>>,
    #[cfg(test)]
    message_settlement_observer: Mutex<Option<std::sync::mpsc::Sender<MessageSettlement>>>,
    wake: Notify,
    control_wake: Notify,
    changes: watch::Sender<u64>,
}

impl Default for Inner {
    fn default() -> Self {
        Self {
            queue: Mutex::new(Queue::default()),
            message_settlement: Mutex::new(()),
            agent_message_order: Mutex::new(()),
            prepared_restore: Mutex::new(()),
            #[cfg(test)]
            prepared_cancel_waiting: Mutex::new(None),
            #[cfg(test)]
            message_settlement_observer: Mutex::new(None),
            wake: Notify::new(),
            control_wake: Notify::new(),
            changes: watch::channel(0).0,
        }
    }
}

/// Frontend projection, without exposing runtime task markers as chat text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingInput {
    Message(String),
    Action(PendingAction),
}

/// One agent's ordered user intents, current-work feedback and control mailbox.
///
/// Clone this handle before starting a turn. A frontend can then submit text
/// while the turn future owns the agent, and can wait on the same handle while
/// the agent is idle. Clones all address the same session.
#[derive(Clone, Default)]
pub struct Inbox {
    inner: Arc<Inner>,
}

/// A local agent message prepared for one inbox generation but not runnable yet.
#[must_use = "publish the prepared input or cancel its durable copy"]
pub struct PreparedAgentMessage {
    inbox: Inbox,
    generation: u64,
    durable_epoch: u64,
    input: Option<PluginInput>,
    stored: Option<Stored>,
}

impl PreparedAgentMessage {
    /// Publish without storage I/O. The caller serializes this with installing
    /// the request obligation. A generation change leaves the copy for cancel.
    pub fn enqueue(&mut self) -> Option<u64> {
        let mut queue = self.inbox.inner.queue.lock().unwrap();
        if queue.generation != self.generation || queue.durable_epoch != self.durable_epoch {
            return None;
        }
        let input = self.input.take().expect("prepared message already admitted");
        if let Some(stored) = &self.stored {
            queue.putting.remove(&stored.id);
        }
        queue.revision += 1;
        let id = queue.enqueue_stored(
            Entry::Plugin { input, generation: self.generation },
            self.stored.take(),
        );
        drop(queue);
        self.inbox.wake_observers();
        Some(id.expect("local agent text has a delivery id"))
    }

    pub fn may_have_durable_copy(&self) -> bool {
        self.stored.is_some()
    }

    /// Withdraw before releasing the put reservation. On failure it remains
    /// hidden from this inbox's reloads; a fresh executor may recover the file.
    pub fn cancel(self) -> anyhow::Result<()> {
        if let Some(stored) = self.stored {
            #[cfg(not(test))]
            let _restore = self.inbox.inner.prepared_restore.lock().unwrap();
            #[cfg(test)]
            let _restore = self.inbox.lock_prepared_cancel();
            stored.store.cancel_prepared(&stored.id)?;
            let mut queue = self.inbox.inner.queue.lock().unwrap();
            queue.putting.remove(&stored.id);
            anyhow::ensure!(queue.durable_epoch == self.durable_epoch,
                "the inbox backing changed; a fresh executor may already have read the input");
        }
        Ok(())
    }
}

impl Inbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recipient(&self) -> crate::messaging::Recipient {
        crate::messaging::Recipient {
            inbox: self.clone(),
            identity: self.message_identity(),
        }
    }

    pub fn sender(&self, agent: impl Into<String>) -> crate::messaging::Sender {
        crate::messaging::Sender {
            inbox: self.clone(),
            source: crate::messaging::Source {
                identity: self.message_identity(),
                agent: agent.into(),
            },
        }
    }

    fn message_identity(&self) -> crate::messaging::Identity {
        let queue = self.inner.queue.lock().unwrap();
        crate::messaging::Identity {
            owner: queue.delivery.owner.clone(),
            generation: queue.generation,
            session: queue.session_path.clone(),
        }
    }

    pub(crate) fn validate_message_identity(
        &self,
        identity: &crate::messaging::Identity,
    ) -> Result<(), String> {
        let queue = self.inner.queue.lock().unwrap();
        validate_message_identity(&queue, identity)
    }

    pub(crate) fn with_message_source<T>(
        &self,
        source: &crate::messaging::Source,
        work: impl FnOnce(&crate::messaging::Source) -> T,
    ) -> Result<T, String> {
        #[cfg(test)]
        let _settlement = self.lock_message_settlement();
        #[cfg(not(test))]
        let _settlement = self.inner.message_settlement.lock().unwrap();
        {
            let queue = self.inner.queue.lock().unwrap();
            validate_message_identity(&queue, &source.identity)?;
        }
        Ok(work(source))
    }

    pub(crate) fn admit_message(
        &self,
        identity: &crate::messaging::Identity,
        envelope: crate::messaging::Envelope,
        observer: Arc<dyn crate::messaging::Observer>,
    ) -> Result<crate::messaging::Receipt, String> {
        use crate::messaging::{Kind, Receipt};
        if envelope.request_id.is_empty() || envelope.message.trim().is_empty() {
            return Err("session messages require an id and nonblank message".into());
        }
        // The sending session's id, as `sessions` names it, so the receiver
        // can answer or read it (resolved before the queue is locked).
        let session = envelope
            .source
            .identity
            .session
            .as_deref()
            .map(|path| format!(" ({})", crate::switching::session_handle(path)))
            .unwrap_or_default();
        let mut queue = self.inner.queue.lock().unwrap();
        validate_message_identity(&queue, identity)?;
        if envelope.source.identity == *identity {
            return Err("a session cannot send a message to itself".into());
        }
        if queue.messages.contains(&envelope.request_id) {
            return Err("this message is already queued; inspect its existing receipt".into());
        }
        let kind = match envelope.kind {
            Kind::Note => "note",
            Kind::Request => "request",
        };
        let mut input = PluginInput::new(
            format!(
                "[session {kind} #{} from {}@{}{session}]\n{}",
                envelope.request_id,
                envelope.source.agent,
                envelope.source.identity.owner,
                envelope.message,
            ),
            Vec::new(),
        );
        input.origin = Some(MessageOrigin::Agent);
        input.answer_optional = envelope.kind == Kind::Note;
        let receipt = Receipt {
            request_id: envelope.request_id,
            recipient: identity.clone(),
            kind: envelope.kind,
        };
        let generation = queue.generation;
        let input_id = queue
            .enqueue(Entry::Plugin { input, generation })
            .expect("session messages carry text");
        queue.messages.insert(input_id, receipt.clone(), observer);
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
        Ok(receipt)
    }

    pub(crate) fn commit_message_response(
        &self,
        records: &[crate::SessionRecord],
        final_text: Option<Option<String>>,
        commit: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let _settlement = self.inner.message_settlement.lock().unwrap();
        commit()?;
        let mut queue = self.inner.queue.lock().unwrap();
        queue.messages.record(records);
        if let Some(final_text) = final_text {
            queue.messages.response(final_text);
        }
        Ok(())
    }

    pub(crate) fn finish_message_turn(
        &self,
        status: crate::messaging::OutcomeStatus,
        reason: &str,
    ) {
        self.settle_messages(status, reason, false, None);
    }

    pub(crate) fn revoke_messages(&self, identity: &crate::messaging::Identity) {
        self.settle_messages(
            crate::messaging::OutcomeStatus::Interrupted,
            "recipient messaging owner closed before answering",
            true,
            Some(identity),
        );
    }

    pub(crate) fn close_messages(&self) {
        self.close_messages_with(
            crate::messaging::OutcomeStatus::Interrupted,
            "recipient ended with its session before answering",
        );
    }

    pub(crate) fn close_messages_with(
        &self,
        status: crate::messaging::OutcomeStatus,
        reason: &str,
    ) {
        self.settle_messages(status, reason, true, None);
    }

    #[cfg(test)]
    pub(crate) fn observe_message_settlement(
        &self,
        observer: std::sync::mpsc::Sender<MessageSettlement>,
    ) {
        *self.inner.message_settlement_observer.lock().unwrap() = Some(observer);
    }

    #[cfg(test)]
    fn lock_message_settlement(&self) -> std::sync::MutexGuard<'_, ()> {
        match self.inner.message_settlement.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                let observer = self
                    .inner
                    .message_settlement_observer
                    .lock()
                    .unwrap()
                    .take();
                if let Some(observer) = &observer {
                    let _ = observer.send(MessageSettlement::Waiting);
                }
                let guard = self.inner.message_settlement.lock().unwrap();
                if let Some(observer) = observer {
                    let _ = observer.send(MessageSettlement::Acquired);
                }
                guard
            }
            Err(std::sync::TryLockError::Poisoned(error)) => panic!("{error}"),
        }
    }

    fn settle_messages(
        &self,
        status: crate::messaging::OutcomeStatus,
        reason: &str,
        close: bool,
        identity: Option<&crate::messaging::Identity>,
    ) {
        #[cfg(test)]
        let settlement = self.lock_message_settlement();
        #[cfg(not(test))]
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        if identity.is_some_and(|identity| validate_message_identity(&queue, identity).is_err()) {
            return;
        }
        if close {
            queue.messages.live = false;
        }
        let (ids, notices) = queue.messages.settle(
            status,
            reason,
            status != crate::messaging::OutcomeStatus::Completed,
            close,
        );
        queue
            .entries
            .retain(|entry| !entry.input_id.is_some_and(|id| ids.contains(&id)));
        for input in &mut queue.delivery.inputs {
            if ids.contains(&input.id) && input.state == crate::delivery::State::Queued {
                input.state = crate::delivery::State::Discarded;
                input.reason = Some(reason.into());
            }
        }
        if !ids.is_empty() {
            queue.publish_delivery();
        }
        drop(queue);
        crate::messaging::publish_notices(notices, settlement);
        if close {
            self.notify_changed();
        }
    }

    /// Current runtime-only delivery state, including accepted input waiting
    /// for dispatch. Reading it never drains input or schedules model work.
    pub fn delivery(&self) -> crate::delivery::Snapshot {
        self.inner.queue.lock().unwrap().delivery_snapshot()
    }

    pub(crate) fn report_delivery(&self, tx: crate::EventTx) -> crate::delivery::Reporting {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.delivery.next_reporter += 1;
        let id = queue.delivery.next_reporter;
        queue.delivery.reporter = Some((id, tx));
        queue.publish_delivery();
        crate::delivery::Reporting {
            inbox: self.clone(),
            id,
        }
    }

    pub(crate) fn stop_reporting_delivery(&self, id: u64) {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue
            .delivery
            .reporter
            .as_ref()
            .is_some_and(|(active, _)| *active == id)
        {
            queue.delivery.reporter = None;
        }
    }

    pub(crate) fn accepted_delivery(&self, ids: &[u64], record: usize) {
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        for input in &mut queue.delivery.inputs {
            if ids.contains(&input.id) && input.state == crate::delivery::State::Queued {
                input.state = crate::delivery::State::Accepted;
                input.record = Some(record as u64);
                input.blocked_by_action = None;
            }
        }
        let notices = queue.messages.accept(ids, record as u64);
        queue.publish_delivery();
        drop(queue);
        crate::messaging::publish_notices(notices, settlement);
    }

    pub(crate) fn discard_unaccepted(&self, ids: &[u64], reason: &str) {
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        let mut changed = false;
        for input in &mut queue.delivery.inputs {
            if ids.contains(&input.id) && input.state == crate::delivery::State::Queued {
                input.state = crate::delivery::State::Discarded;
                input.reason = Some(reason.into());
                changed = true;
            }
        }
        let notices = queue.messages.discard(ids, reason);
        if changed {
            queue.publish_delivery();
        }
        drop(queue);
        crate::messaging::publish_notices(notices, settlement);
    }

    pub(crate) fn wait_delivery(
        &self,
        call_id: Option<&str>,
        name: &str,
    ) -> crate::delivery::Waiting {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.delivery.next_wait += 1;
        let id = queue.delivery.next_wait;
        queue.delivery.waits.push(crate::delivery::Wait {
            id,
            kind: if call_id.is_some() {
                crate::delivery::WaitKind::Tool
            } else {
                crate::delivery::WaitKind::Preparing
            },
            name: name.into(),
            call_id: call_id.map(str::to_owned),
            operation_id: None,
            request: None,
        });
        queue.publish_delivery();
        crate::delivery::Waiting {
            inbox: self.clone(),
            id,
        }
    }

    pub(crate) fn observe_delivery_wait(&self, id: u64, operation: u64) {
        let mut queue = self.inner.queue.lock().unwrap();
        if let Some(wait) = queue.delivery.waits.iter_mut().find(|wait| wait.id == id) {
            wait.kind = crate::delivery::WaitKind::Observer;
            wait.operation_id = Some(operation);
        }
        queue.publish_delivery();
    }

    pub(crate) fn prepare_delivery_wait(&self, id: u64) {
        let mut queue = self.inner.queue.lock().unwrap();
        if let Some(wait) = queue.delivery.waits.iter_mut().find(|wait| wait.id == id) {
            wait.kind = if wait.call_id.is_some() {
                crate::delivery::WaitKind::Tool
            } else {
                crate::delivery::WaitKind::Preparing
            };
            wait.operation_id = None;
            wait.request = None;
        }
        queue.publish_delivery();
    }

    pub(crate) fn submit_delivery(&self, id: u64, model: &str) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.delivery.next_request += 1;
        let request = queue.delivery.next_request;
        for input in &mut queue.delivery.inputs {
            if input.state == crate::delivery::State::Accepted {
                input.state = crate::delivery::State::Submitted;
                input.request = Some(request);
            }
        }
        if let Some(wait) = queue.delivery.waits.iter_mut().find(|wait| wait.id == id) {
            wait.kind = crate::delivery::WaitKind::Provider;
            wait.name = model.into();
            wait.request = Some(request);
        }
        queue.publish_delivery();
    }

    pub(crate) fn end_delivery_wait(&self, id: u64) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.delivery.waits.retain(|wait| wait.id != id);
        queue.publish_delivery();
    }

    /// Queue one human-authored message, preserving its boundary.
    pub fn push_user(&self, text: impl Into<String>) {
        let text = text.into();
        let persisted = crate::session::StoredInputKind::User { text: text.clone() };
        self.push_input(None, |_| Entry::User(text), Some(persisted), false);
    }

    /// Keep input in the durable inbox until it is accepted (RFC 0035).
    /// Best effort: input that cannot be kept is still queued.
    fn push_input(
        &self,
        mut target: Option<u64>,
        entry: impl FnOnce(u64) -> Entry,
        persist: Option<crate::session::StoredInputKind>,
        same_journal: bool,
    ) -> Option<u64> {
        let mut queue = self.inner.queue.lock().unwrap();
        if same_journal {
            let original = target?;
            if !(queue.reply_generation_floor..=queue.generation).contains(&original) { return None; }
            target = Some(queue.generation);
        }
        let stored = if let Some(input) = persist
            && target.is_none_or(|generation| generation == queue.generation)
            && let Some(store) = queue.durable.clone()
        {
            let id = uuid::Uuid::new_v4().to_string();
            let generation = queue.generation;
            queue.putting.insert(
                id.clone(),
                Putting {
                    store: store.clone(),
                    generation,
                    restored_input: None,
                },
            );
            let input = crate::session::StoredInput {
                id: id.clone(),
                seq: durable_seq(),
                input,
            };
            // File I/O doesn't hold the queue lock. The reservation prevents
            // replay from claiming the put even if it is already on disk.
            drop(queue);
            let _ = store.put(&input);
            queue = self.inner.queue.lock().unwrap();
            let putting = queue.putting.remove(&id).expect("put was reserved");
            if putting.restored_input.is_some() {
                return putting.restored_input;
            }
            target = target.map(|_| putting.generation);
            if same_journal && target != Some(queue.generation) { return None; }
            let request = match input.input {
                crate::session::StoredInputKind::Message { request, .. } => request,
                _ => None,
            };
            // A put can fail after publishing its file. Keep the assigned
            // id even on error so the accepted input cannot replay later.
            Some(Stored { id, request, store })
        } else {
            None
        };
        let generation = target.unwrap_or(queue.generation);
        queue.revision += 1;
        let id = queue.enqueue_stored(entry(generation), stored);
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
        id
    }

    /// Use `store` as this conversation's durable inbox.
    pub fn set_durable_inbox(&self, store: Option<Arc<dyn crate::session::DurableInbox>>) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.durable_epoch += 1;
        queue.durable = store;
    }

    #[cfg(test)]
    pub(crate) fn observe_prepared_cancel(&self, waiting: Arc<Notify>) {
        *self.inner.prepared_cancel_waiting.lock().unwrap() = Some(waiting);
    }

    #[cfg(test)]
    fn lock_prepared_cancel(&self) -> std::sync::MutexGuard<'_, ()> {
        match self.inner.prepared_restore.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::WouldBlock) => {
                if let Some(waiting) = self.inner.prepared_cancel_waiting.lock().unwrap().as_ref() {
                    waiting.notify_one();
                }
                self.inner.prepared_restore.lock().unwrap()
            }
            Err(error) => panic!("prepared input restore lock: {error}"),
        }
    }

    /// Serialize only local agent sends to this inbox, not its driver or other targets.
    pub fn agent_message_order(&self) -> &Mutex<()> {
        &self.inner.agent_message_order
    }

    /// Prepare a local send/ask, leaving the put reserved but not queued.
    /// The caller holds the per-inbox order lock, not the agents table.
    pub fn prepare_agent_message(
        &self,
        generation: u64,
        text: String,
        request: Option<crate::session::StoredRequest>,
    ) -> Option<PreparedAgentMessage> {
        let mut input = PluginInput::new(text.clone(), Vec::new());
        input.origin = Some(MessageOrigin::Agent);
        input.answer_optional = request.is_none();
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.generation != generation { return None; }
        let durable_epoch = queue.durable_epoch;
        let stored = queue.durable.clone().map(|store| {
            let id = uuid::Uuid::new_v4().to_string();
            queue.putting.insert(id.clone(), Putting { store: store.clone(), generation, restored_input: None });
            Stored { id, request: request.clone(), store }
        });
        drop(queue);
        if let Some(stored) = &stored {
            // As for other inputs, a put may report failure after publishing
            // the file. Keep the assigned id through enqueue or cancellation.
            let _ = stored.store.put(&crate::session::StoredInput {
                id: stored.id.clone(),
                seq: durable_seq(),
                input: crate::session::StoredInputKind::Message {
                    text, origin: input.origin, answer_optional: input.answer_optional, request,
                },
            });
        }
        Some(PreparedAgentMessage { inbox: self.clone(), generation, durable_epoch, input: Some(input), stored })
    }

    /// Queue a request from another agent that owes `request.from` a reply.
    /// Its acceptance records the obligation in the journal, so the reply is
    /// delivered even if this agent's executor goes away first (RFC 0035).
    pub fn push_request(
        &self,
        input: PluginInput,
        request: crate::session::StoredRequest,
    ) -> Option<u64> {
        let persist = input
            .text
            .clone()
            .map(|text| crate::session::StoredInputKind::Message {
                text,
                origin: input.origin,
                answer_optional: input.answer_optional,
                request: Some(request),
            });
        self.push_input(
            input.generation,
            |generation| Entry::Plugin { input, generation },
            persist,
            false,
        )
    }

    /// Queued requests with a durable inbox identity, including those whose
    /// put failed: their delivery id (if any) and who is owed their reply.
    /// A host that restores agents uses this to identify queued requests,
    /// since acceptance is what records the obligation (RFC 0035).
    pub fn stored_requests(&self) -> Vec<(Option<u64>, crate::session::StoredRequest)> {
        let queue = self.inner.queue.lock().unwrap();
        queue
            .entries
            .iter()
            .filter_map(|envelope| {
                let request = envelope.stored.as_ref()?.request.clone()?;
                Some((envelope.input_id, request))
            })
            .collect()
    }

    /// Restore eligible durable entries in order. The caller includes both
    /// accepted and discarded IDs in `accepted`; skip those even if removing
    /// their files fails. Locally blocked requests and live stages stay put.
    pub(crate) fn restore_durable(
        &self,
        store: Arc<dyn crate::session::DurableInbox>,
        accepted: &std::collections::BTreeSet<String>,
    ) -> anyhow::Result<usize> {
        let _restore = self.inner.prepared_restore.lock().unwrap();
        let mut restored = 0;
        let mut done = Vec::new();
        // Use the handle already shared by producers if one was installed.
        let store = self
            .inner
            .queue
            .lock()
            .unwrap()
            .durable
            .clone()
            .unwrap_or(store);
        self.inner.queue.lock().unwrap().reply_inventory_unknown = true;
        let entries = store.list()?;
        let mut queue = self.inner.queue.lock().unwrap();
        queue.reply_inventory_unknown = false;
        let generation = queue.generation;
        let mut queued: std::collections::HashSet<_> = queue
            .entries
            .iter()
            .filter(|entry| !entry.is_stale(generation))
            .filter_map(|entry| entry.stored.as_ref().map(|stored| stored.id.clone()))
            .collect();
        let order = (!queued.is_empty() && entries.len() > 1).then(|| {
            entries
                .iter()
                .enumerate()
                .map(|(index, entry)| (entry.id.clone(), index))
                .collect::<std::collections::HashMap<_, _>>()
        });
        let mut missing = Vec::new();
        for (rank, entry) in entries.into_iter().enumerate() {
            if queue.blocked_request_inputs.contains(&entry.id) { continue; }
            if queue.staged_replies.contains_key(&entry.id) { continue; }
            if entry.id.starts_with("agent-reply:") {
                queue.owned_replies.insert(entry.id.clone());
            }
            if accepted.contains(&entry.id) {
                done.push(entry.id);
                continue;
            }
            if queue
                .putting
                .get(&entry.id)
                .is_some_and(|putting| putting.generation == generation)
                || !queued.insert(entry.id.clone())
            {
                continue;
            }
            let (item, request) = match entry.input {
                crate::session::StoredInputKind::User { text } => (Entry::User(text), None),
                crate::session::StoredInputKind::Message {
                    text,
                    origin,
                    answer_optional,
                    request,
                } => {
                    let mut input = PluginInput::new(text, Vec::new());
                    input.origin = origin;
                    input.answer_optional = answer_optional;
                    (Entry::Plugin { input, generation }, request)
                }
            };
            let stored = Stored {
                id: entry.id.clone(),
                request,
                store: store.clone(),
            };
            let input_id = queue.enqueue_stored(item, Some(stored));
            if let Some(putting) = queue.putting.get_mut(&entry.id) {
                putting.restored_input = input_id;
            }
            if order.is_some() {
                missing.push((rank, queue.entries.pop_back().expect("just enqueued")));
            }
            restored += 1;
        }
        if let Some(order) = order
            && !missing.is_empty()
        {
            // Splice missing inputs before their first later live entry in
            // store order. Never reorder retained entries: in particular,
            // agent feedback and task markers share a FIFO across commands.
            let mut merged = VecDeque::with_capacity(queue.entries.len() + missing.len());
            let mut missing = missing.into_iter().peekable();
            for entry in queue.entries.drain(..) {
                if !entry.is_stale(generation)
                    && let Some(rank) = entry
                        .stored
                        .as_ref()
                        .and_then(|stored| order.get(&stored.id))
                {
                    while missing.peek().is_some_and(|(earlier, _)| earlier < rank) {
                        merged.push_back(missing.next().expect("peeked missing entry").1);
                    }
                }
                merged.push_back(entry);
            }
            merged.extend(missing.map(|(_, entry)| entry));
            // A subsequent failed drain restores envelopes by queue order.
            // Delivery IDs are separate and do not change on reload.
            for entry in &mut merged {
                queue.next_entry += 1;
                entry.order = queue.next_entry;
            }
            queue.entries = merged;
        }
        // A deferred writer can open its store late. Publish it only after
        // enqueuing the snapshot, so a first producer's put cannot appear
        // both in this snapshot and in its own enqueue.
        queue.durable.get_or_insert(store.clone());
        if restored > 0 {
            queue.revision += 1;
        }
        drop(queue);
        if restored > 0 {
            self.notify_changed();
            self.inner.wake.notify_one();
        }
        if !done.is_empty() {
            let _ = store.remove(&done);
        }
        Ok(restored)
    }

    /// Queue prepared native input, not a string interpreted as plugin data.
    /// Returns the queued message's delivery ID; record-only input has none.
    pub fn push_plugin(&self, input: PluginInput) -> Option<u64> {
        self.push_plugin_at(None, input, false)
    }

    /// Queue feedback for the conversation its producer belongs to, rather than
    /// silently retargeting an old producer when this inbox changes session.
    /// Kept in the durable inbox like `push_plugin` while that conversation is
    /// still the current one: a reply or note to the root is owed to it as
    /// much as to any child (agents.md "Durable agents").
    pub fn push_plugin_for(&self, generation: u64, input: PluginInput) -> Option<u64> {
        self.push_plugin_at(Some(generation), input, false)
    }

    /// Journal identity only when there is a backing durable inbox.
    pub fn durable_journal_path(&self) -> Option<std::path::PathBuf> {
        let (path, store) = {
            let queue = self.inner.queue.lock().unwrap();
            (queue.session_path.clone()?, queue.durable.clone()?)
        };
        store.available().then_some(path)
    }

    /// Save a reply before its waiter sees it, without also waking the recipient.
    pub fn stage_durable_reply(&self, generation: u64, key: &str, text: String) -> anyhow::Result<()> {
        let store = {
            let mut queue = self.inner.queue.lock().unwrap();
            anyhow::ensure!(
                (queue.reply_generation_floor..=queue.generation).contains(&generation),
                "the requester changed conversations"
            );
            let generation = queue.generation;
            let store = queue.durable.clone().ok_or_else(|| anyhow::anyhow!("the requester has no durable inbox"))?;
            anyhow::ensure!(!queue.putting.contains_key(key), "reply put already in progress");
            queue.putting.insert(key.to_owned(), Putting { store: store.clone(), generation, restored_input: None });
            store
        };
        let result = store.put(&crate::session::StoredInput {
            id: key.to_owned(),
            seq: durable_seq(),
            input: crate::session::StoredInputKind::Message {
                text, origin: Some(MessageOrigin::Agent), answer_optional: true, request: None,
            },
        });
        let mut queue = self.inner.queue.lock().unwrap();
        let putting = queue.putting.remove(key).expect("stage reserved");
        result?;
        if queue.generation == putting.generation {
            queue.owned_replies.insert(key.to_owned());
            queue.staged_replies.insert(key.to_owned(), Stored {
                id: key.to_owned(), request: None, store,
            });
        }
        Ok(())
    }

    /// Wake the recipient with its existing stage. Do not write it again.
    pub fn push_durable_reply(&self, generation: u64, key: &str, input: PluginInput) -> Option<u64> {
        let mut queue = self.inner.queue.lock().unwrap();
        // A live stage survives only same-journal reloads; replacement clears
        // it, so an older generation may enqueue only its own retained key.
        if !(queue.reply_generation_floor..=queue.generation).contains(&generation) { return None; }
        let stored = queue.staged_replies.remove(key)?;
        let generation = queue.generation;
        queue.revision += 1;
        let id = queue.enqueue_stored(Entry::Plugin { input, generation }, Some(stored));
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
        id
    }

    pub fn reply_watermark(&self, prefix: &str) -> u64 {
        self.inner.queue.lock().unwrap().owned_replies.iter()
            .filter_map(|key| key.strip_prefix(prefix)?.parse().ok()).max().unwrap_or(0)
    }

    pub fn reply_inventory_known(&self) -> bool {
        !self.inner.queue.lock().unwrap().reply_inventory_unknown
    }

    pub fn has_taken_reply(&self, key: &str) -> bool {
        let queue = self.inner.queue.lock().unwrap();
        queue.owned_replies.contains(key) || queue.entries.iter().any(|entry| {
            entry.stored.as_ref().is_some_and(|stored| stored.id == key)
        })
    }

    pub(crate) fn replace_taken_replies(&self, keys: std::collections::BTreeSet<String>) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.staged_replies.retain(|key, _| !keys.contains(key));
        queue.owned_replies.extend(keys);
    }

    pub(crate) fn confirm_taken_replies(&self, records: &[crate::session::SessionRecord]) {
        let keys: Vec<String> = records.iter().filter_map(|record| match record {
            crate::session::SessionRecord::Durable(crate::durable::Fact::InputAccepted { ids }) => Some(ids),
            _ => None,
        }).flatten().filter(|id| id.starts_with("agent-reply:")).cloned().collect();
        if keys.is_empty() { return; }
        let store = {
            let mut queue = self.inner.queue.lock().unwrap();
            queue.owned_replies.extend(keys.iter().cloned());
            for key in &keys { queue.staged_replies.remove(key); }
            queue.durable.clone()
        };
        if let Some(store) = store {
            let _ = store.remove(&keys);
        }
    }

    /// An agent reply may cross reloads of this journal, never a replacement.
    pub fn push_agent_reply_for(&self, generation: u64, input: PluginInput) -> Option<u64> {
        self.push_plugin_at(Some(generation), input, true)
    }

    fn push_plugin_at(&self, producer: Option<u64>, input: PluginInput, same_journal: bool) -> Option<u64> {
        let target = producer.or(input.generation);
        // Another agent's message is kept until accepted; runtime notes are
        // regenerated by whoever resumes, and record-carrying input belongs
        // to its plugin's own lifecycle.
        let persist = match (&input.text, input.origin) {
            (Some(text), Some(MessageOrigin::Agent))
                if input.records.is_empty() && !input.is_handoff =>
            {
                Some(crate::session::StoredInputKind::Message {
                    text: text.clone(),
                    origin: input.origin,
                    answer_optional: input.answer_optional,
                    request: None,
                })
            }
            _ => None,
        };
        self.push_input(
            target,
            |generation| Entry::Plugin { input, generation },
            persist,
            same_journal,
        )
    }

    /// An exact discard could not be committed. Do not retry the input in
    /// this executor or forget its durable copy.
    pub fn block_request_discard(&self, delivery: u64, input: String) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.blocked_request_inputs.insert(input);
        queue.blocked_request_deliveries.insert(delivery);
        queue.entries.retain(|entry| entry.input_id != Some(delivery));
        queue.revision += 1;
        drop(queue);
        self.discard_unaccepted(&[delivery], "request parked until reopen: discard did not commit");
        self.notify_changed();
    }

    pub fn request_discard_blocked(&self, delivery: u64) -> bool {
        self.inner.queue.lock().unwrap().blocked_request_deliveries.contains(&delivery)
    }

    /// Exact disposition facts for unread durable requests. Callers commit
    /// these before withdrawing inputs or publishing their rejection.
    pub fn request_discards(&self, ids: &[u64], reason: &str) -> Vec<(u64, crate::durable::Fact)> {
        let queue = self.inner.queue.lock().unwrap();
        queue.entries.iter().filter_map(|envelope| {
            let id = envelope.input_id.filter(|id| ids.contains(id))?;
            let stored = envelope.stored.as_ref()?;
            let request = stored.request.as_ref()?;
            Some((id, crate::durable::Fact::RequestDiscarded {
                input: stored.id.clone(), from: request.from.clone(), id: request.id.clone(),
                reason: reason.to_owned(),
            }))
        }).collect()
    }

    /// Remove still-queued input by delivery ID, so a producer can cancel work
    /// it owns. Returns the IDs actually withdrawn; input the agent already
    /// drained is not, and belongs to whatever turn took it.
    pub fn withdraw(&self, ids: &[u64], reason: &str) -> Vec<u64> {
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        let mut withdrawn = Vec::new();
        let mut forgotten = Vec::new();
        queue.entries.retain(|entry| match entry.input_id {
            Some(id) if ids.contains(&id) => {
                withdrawn.push(id);
                forgotten.extend(entry.stored.clone());
                false
            }
            _ => true,
        });
        Stored::forget(forgotten);
        if withdrawn.is_empty() {
            return withdrawn;
        }
        queue.revision += 1;
        for input in &mut queue.delivery.inputs {
            if withdrawn.contains(&input.id) && input.state == crate::delivery::State::Queued {
                input.state = crate::delivery::State::Discarded;
                input.reason = Some(reason.into());
            }
        }
        let notices = queue.messages.discard(&withdrawn, reason);
        drop(queue);
        crate::messaging::publish_notices(notices, settlement);
        self.notify_changed();
        withdrawn
    }

    /// Submit a session control independently of conversation FIFO barriers.
    pub fn push_control(&self, control: PluginControl) {
        let mut queue = self.inner.queue.lock().unwrap();
        if control.generation != queue.generation {
            return;
        }
        queue.revision += 1;
        queue.controls.push_back(control);
        drop(queue);
        self.notify_changed();
        self.inner.control_wake.notify_one();
        self.inner.wake.notify_one();
    }

    /// Trusted native facts bypass conversation FIFO barriers, but must be
    /// acknowledged by the agent before their nested call can succeed.
    pub(crate) fn push_settlement(
        &self,
        settlement: crate::execution::FactSettlement,
    ) -> Result<(), String> {
        let mut queue = self.inner.queue.lock().unwrap();
        let error = if settlement.generation() != queue.generation {
            Some("session changed")
        } else if queue.settlements.len() >= crate::execution::MAX_PENDING
            || queue.settlement_bytes.saturating_add(settlement.bytes)
                > crate::execution::MAX_PENDING_BYTES
        {
            Some("native fact settlement queue is full")
        } else {
            None
        };
        if let Some(error) = error {
            drop(queue);
            settlement.finish(Err(error.into()));
            return Err(error.into());
        }
        queue.settlement_bytes += settlement.bytes;
        queue.settlements.push_back(settlement);
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        self.inner.control_wake.notify_one();
        self.inner.wake.notify_one();
        Ok(())
    }

    pub(crate) fn take_settlement(&self) -> Option<crate::execution::FactSettlement> {
        let mut queue = self.inner.queue.lock().unwrap();
        let settlement = queue.settlements.pop_front()?;
        queue.settlement_bytes -= settlement.bytes;
        if !queue.settlements.is_empty() {
            self.inner.control_wake.notify_one();
        }
        Some(settlement)
    }

    pub(crate) async fn control_notified(&self) {
        self.inner.control_wake.notified().await;
    }

    pub(crate) fn drain_controls(&self) -> Vec<PluginControl> {
        let mut queue = self.inner.queue.lock().unwrap();
        let count = queue.controls.len().min(MAX_DRAIN_ENTRIES);
        let controls = queue.controls.drain(..count).collect();
        if !queue.controls.is_empty() {
            self.inner.control_wake.notify_one();
        }
        controls
    }

    pub(crate) fn control_applied(&self, owner: String, wake: bool) {
        let mut queue = self.inner.queue.lock().unwrap();
        if wake {
            queue.control_work.insert(owner);
        } else {
            queue.control_work.remove(&owner);
        }
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
    }

    pub(crate) fn has_control_work(&self) -> bool {
        !self.inner.queue.lock().unwrap().control_work.is_empty()
    }

    /// Owners whose controls asked for work no request has carried yet.
    pub(crate) fn control_owners(&self) -> Vec<String> {
        let queue = self.inner.queue.lock().unwrap();
        queue.control_work.iter().cloned().collect()
    }

    /// Consume the work controls asked for; whether there was any.
    pub(crate) fn take_control_work(&self) -> bool {
        let mut queue = self.inner.queue.lock().unwrap();
        let changed = !queue.control_work.is_empty();
        queue.control_work.clear();
        drop(queue);
        if changed {
            self.notify_changed();
        }
        changed
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inner.queue.lock().unwrap().generation
    }
    #[cfg(test)]
    pub(crate) fn new_session(&self) {
        self.replace_session_identity(None, None);
    }

    /// Reload the same journal (`Agent::resume` or `Agent::recover`).
    /// Keep queued durable entries and delivery IDs unless accepted or
    /// discarded. `restore_durable` adds any other eligible entries.
    pub(crate) fn reload_session(&self, accepted: &std::collections::BTreeSet<String>) {
        self.replace_session_identity(None, Some(accepted));
    }

    /// Start the conversation at `path`, whose durable inbox is `durable`.
    /// The generation and the store change under one lock, so input for the
    /// old conversation is never kept in the new one's inbox, nor the reverse.
    pub(crate) fn new_session_at(
        &self,
        path: Option<std::path::PathBuf>,
        durable: Option<Arc<dyn crate::session::DurableInbox>>,
    ) {
        self.replace_session_identity(Some((path, durable)), None);
    }

    fn replace_session_identity(
        &self,
        session: Option<SessionIdentity>,
        reload: Option<&std::collections::BTreeSet<String>>,
    ) {
        #[cfg(test)]
        let settlement = self.lock_message_settlement();
        #[cfg(not(test))]
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        if let Some((path, durable)) = session {
            queue.session_path = path;
            queue.durable_epoch += 1;
            queue.durable = durable;
        }
        let (_, notices) = queue.messages.settle(
            crate::messaging::OutcomeStatus::Discarded,
            "conversation replaced; not delivered to the replacement",
            true,
            true,
        );
        let previous_generation = queue.generation;
        queue.generation += 1;
        if reload.is_none() || queue.durable.is_none() {
            queue.owned_replies.clear();
            queue.staged_replies.clear();
            queue.blocked_request_inputs.clear();
            queue.blocked_request_deliveries.clear();
            queue.reply_inventory_unknown = false;
            queue.reply_generation_floor = queue.generation;
        }
        queue.messages.live = true;
        queue.revision += 1;
        queue.boundary_compaction = None;
        queue.pending_switch = None;
        queue.sealed_for_switch = false;
        queue.turn_from_handoff = false;
        queue.controls.clear();
        queue.control_work.clear();
        let settlements = std::mem::take(&mut queue.settlements);
        queue.settlement_bytes = 0;
        // Retain invalidated native input until the agent can publish its
        // disposition. It is never eligible in the replacement conversation.
        let mut forgotten = Vec::new();
        let mut retained = std::collections::HashSet::new();
        let mut accepted_on_reload = std::collections::HashSet::new();
        let generation = queue.generation;
        let store = queue.durable.clone();
        if reload.is_some()
            && let Some(store) = &store
        {
            // Keep the scope of inputs whose producers overlap a reload, just
            // as for the entries already enqueued below. A switch never retags.
            for putting in queue.putting.values_mut() {
                if putting.generation == previous_generation && Arc::ptr_eq(store, &putting.store) {
                    putting.generation = generation;
                }
            }
        }
        queue.entries.retain_mut(|entry| {
            // A put can complete just as the inbox switches to another store.
            // Do not retag an entry that still belongs to the old one.
            if let Some(accepted) = reload
                && !entry.is_stale(previous_generation)
                && let Some(stored) = &entry.stored
                && store.as_ref().is_some_and(|store| Arc::ptr_eq(store, &stored.store))
            {
                if accepted.contains(&stored.id) {
                    accepted_on_reload.extend(entry.input_id);
                    return false;
                }
                if let Entry::Plugin { generation: tagged, .. } = &mut entry.entry {
                    *tagged = generation;
                }
                retained.extend(entry.input_id);
                return true;
            }
            let keep = matches!(entry.entry, Entry::TaskFinished(_) | Entry::Plugin { .. });
            if !keep {
                forgotten.extend(entry.stored.clone());
            }
            keep
        });
        queue.delivery.inputs.retain(|input| !accepted_on_reload.contains(&input.id));
        for input in &mut queue.delivery.inputs {
            if retained.contains(&input.id) {
                input.generation = generation;
            } else if input.state == crate::delivery::State::Accepted
                || (input.state == crate::delivery::State::Queued && input.operation_id.is_none())
            {
                input.state = crate::delivery::State::Discarded;
                input.reason = Some("conversation replaced; not submitted".into());
            }
        }
        drop(queue);
        Stored::forget(forgotten);
        crate::messaging::publish_notices(notices, settlement);
        for settlement in settlements {
            settlement.finish(Err("session changed".into()));
        }
        self.wake_observers();
    }

    /// Enqueue a local command. Duplicate compaction requests share one ID.
    pub fn push_action(&self, action: Action) -> u64 {
        self.enqueue_action(None, action, false)
            .expect("no generation constraint")
    }

    /// Submit a selection prepared against a particular session, or reject a
    /// stale panel without changing the new session's queue.
    pub fn push_action_for(&self, generation: u64, action: Action) -> Option<u64> {
        self.enqueue_action(Some(generation), action, false)
    }

    /// Atomically queue a session switch bound to `generation`, at the end of
    /// a clean turn or at the boundary of an already idle driver.
    ///
    /// Enforces generation currency, single pending switch per generation,
    /// and the 1-hop handoff chain limit under the queue lock.
    pub fn queue_switch_for(
        &self,
        generation: u64,
        call_id: Option<String>,
        target: crate::switching::SwitchTarget,
        handoff: Option<String>,
        stops: crate::switching::SwitchStops,
    ) -> Result<crate::switching::SwitchRequest, String> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.generation != generation {
            return Err("session changed".into());
        }
        // Preflight may have started before handoff. Check again under the
        // same lock that withdraws switches after publishing the handoff.
        if crate::execution::current_call().is_some_and(|cx| !cx.foreground) {
            return Err(
                "background: sessions.switch must be called from a foreground script".into(),
            );
        }
        if queue.sealed_for_switch || queue.pending_switch.is_some() {
            return Err("pending: a session switch is already queued".into());
        }
        if handoff.is_some() && queue.turn_from_handoff {
            return Err(
                "handoff_limit: a turn started by a session handoff cannot queue another handoff"
                    .into(),
            );
        }
        queue.next_switch += 1;
        let req = crate::switching::SwitchRequest {
            switch_id: format!("sw-{}", queue.next_switch),
            generation,
            call_id,
            target,
            handoff,
            stops,
        };
        queue.pending_switch = Some(req.clone());
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        Ok(req)
    }

    /// Withdraw a pending switch queued earlier in `generation`.
    pub fn cancel_switch_for(&self, generation: u64) -> Result<bool, String> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.generation != generation {
            return Err("session changed".into());
        }
        if queue.sealed_for_switch {
            return Err("pending: switch is already in progress".into());
        }
        let cancelled = queue.pending_switch.take().is_some();
        if cancelled {
            queue.revision += 1;
        }
        drop(queue);
        if cancelled {
            self.notify_changed();
        }
        Ok(cancelled)
    }

    /// Withdraw a pending switch if it was queued by a failing or handed-off coordinator call.
    pub(crate) fn cancel_switch_by_call(&self, generation: u64, call_id: &str) -> bool {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.generation != generation || queue.sealed_for_switch {
            return false;
        }
        let matches = queue
            .pending_switch
            .as_ref()
            .is_some_and(|req| req.call_id.as_deref() == Some(call_id));
        if !matches {
            return false;
        }
        queue.pending_switch = None;
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        true
    }

    /// Cancel any unsealed pending switch (e.g. on Esc, turn error, or new human input).
    pub fn cancel_pending_switch(&self) -> Option<crate::switching::SwitchRequest> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.sealed_for_switch {
            return None;
        }
        let removed = queue.pending_switch.take();
        if removed.is_some() {
            queue.revision += 1;
        }
        drop(queue);
        if removed.is_some() {
            self.notify_changed();
        }
        removed
    }

    /// Atomically claim the pending switch at clean turn end and seal the inbox
    /// so the driver neither starts a new turn nor runs idle maintenance until
    /// the session owner finishes the switch or unseals after a prepare failure.
    pub fn take_and_seal_switch(&self) -> Option<crate::switching::SwitchRequest> {
        let mut queue = self.inner.queue.lock().unwrap();
        let req = queue.pending_switch.take()?;
        queue.sealed_for_switch = true;
        queue.revision += 1;
        drop(queue);
        self.notify_changed();
        Some(req)
    }

    /// Reopen an inbox sealed for a switch whose non-destructive preparation failed.
    pub fn unseal_switch(&self) {
        let mut queue = self.inner.queue.lock().unwrap();
        if !queue.sealed_for_switch {
            return;
        }
        queue.sealed_for_switch = false;
        queue.revision += 1;
        drop(queue);
        self.wake_observers();
    }

    /// Whether the inbox is currently sealed waiting for its owner to complete a switch.
    pub fn is_sealed_for_switch(&self) -> bool {
        self.inner.queue.lock().unwrap().sealed_for_switch
    }

    /// Summary of any queued switch, exposed by `self.inspect`.
    pub fn pending_switch_summary(&self) -> Option<crate::switching::PendingSwitchSummary> {
        let queue = self.inner.queue.lock().unwrap();
        queue
            .pending_switch
            .as_ref()
            .map(|req| crate::switching::PendingSwitchSummary {
                switch_id: req.switch_id.clone(),
                target_id: req.target.id.clone(),
            })
    }

    /// Record whether the current turn was started by a session handoff.
    pub(crate) fn set_turn_handoff(&self, handoff: bool) {
        self.inner.queue.lock().unwrap().turn_from_handoff = handoff;
    }

    /// Whether the current turn originated from a session handoff.
    pub fn is_handoff_turn(&self) -> bool {
        self.inner.queue.lock().unwrap().turn_from_handoff
    }

    /// Request compaction at the next complete-history boundary, including
    /// inside a tool loop. The ID acknowledges queuing, not completion. A queued
    /// idle compaction is promoted; a running one already satisfies the request.
    pub fn request_compaction_for(&self, generation: u64) -> Option<u64> {
        self.enqueue_action(Some(generation), Action::Compact, true)
    }

    fn enqueue_action(
        &self,
        generation: Option<u64>,
        action: Action,
        at_boundary: bool,
    ) -> Option<u64> {
        let mut queue = self.inner.queue.lock().unwrap();
        if generation.is_some_and(|generation| generation != queue.generation) {
            return None;
        }
        if action == Action::Compact {
            let existing = queue
                .running
                .iter()
                .chain(queue.entries.iter().filter_map(|entry| {
                    if let Entry::Action(action) = &entry.entry {
                        Some(action)
                    } else {
                        None
                    }
                }))
                .find(|pending| pending.action == Action::Compact)
                .map(|pending| (pending.id, pending.running));
            if let Some((id, running)) = existing {
                if !at_boundary || running || queue.boundary_compaction == Some(id) {
                    return Some(id);
                }
                queue.boundary_compaction = Some(id);
                queue.revision += 1;
                drop(queue);
                self.notify_changed();
                self.inner.wake.notify_one();
                return Some(id);
            }
        }
        queue.next_action += 1;
        let pending = PendingAction {
            id: queue.next_action,
            generation: queue.generation,
            action,
            running: false,
        };
        let id = pending.id;
        queue.revision += 1;
        if at_boundary {
            queue.boundary_compaction = Some(id);
        }
        queue.enqueue(Entry::Action(pending));
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
        Some(id)
    }

    /// Authoritative settings and command lifecycle, independent of event delivery.
    pub fn snapshot(&self) -> Snapshot {
        let queue = self.inner.queue.lock().unwrap();
        Snapshot {
            desired: queue.desired(),
            generation: queue.generation,
            session_path: queue.session_path.clone(),
            settings: queue.settings.clone(),
            actions: queue
                .running
                .iter()
                .cloned()
                .chain(queue.entries.iter().filter_map(|entry| {
                    if let Entry::Action(action) = &entry.entry {
                        Some(action.clone())
                    } else {
                        None
                    }
                }))
                .collect(),
        }
    }

    /// Publish observed provider metadata, without selecting or applying settings.
    pub fn observe_effort_options(
        &self,
        provider: &ProviderId,
        model: &str,
        options: EffortOptions,
    ) {
        self.inner
            .queue
            .lock()
            .unwrap()
            .catalogs
            .insert((provider.clone(), model.into()), options);
    }

    pub(crate) fn set_settings(&self, settings: Settings) {
        self.inner.queue.lock().unwrap().settings = Some(settings);
    }

    pub(crate) fn set_session_path(&self, path: Option<std::path::PathBuf>) {
        if self.inner.queue.lock().unwrap().session_path == path {
            return;
        }
        #[cfg(test)]
        let _settlement = self.lock_message_settlement();
        #[cfg(not(test))]
        let _settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        let changed = queue.session_path != path;
        queue.session_path = path;
        drop(queue);
        if changed {
            self.notify_changed();
        }
    }

    pub(crate) fn action_is_next(&self) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap()
            .next_action_index()
            .is_some()
    }

    /// Only the idle agent may claim a command. Feedback may precede it, but a
    /// command never overtakes preceding human or human-prepared plugin input.
    pub(crate) fn start_action(&self) -> Option<PendingAction> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.running.is_some() {
            return None;
        }
        let index = queue.next_action_index()?;
        let action = queue.claim_action(index);
        drop(queue);
        self.notify_changed();
        Some(action)
    }

    /// Claim only explicitly requested context compaction, without letting the
    /// idle-command FIFO delay context management. The agent must be at a
    /// complete-history boundary, with every returned tool call answered.
    pub(crate) fn start_context_compaction(&self) -> Option<PendingAction> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.running.is_some() {
            return None;
        }
        let id = queue.boundary_compaction?;
        let index = queue.entries.iter().position(|entry| {
            matches!(&entry.entry, Entry::Action(action)
                if action.id == id && action.action == Action::Compact)
        })?;
        let action = queue.claim_action(index);
        drop(queue);
        self.notify_changed();
        Some(action)
    }

    pub(crate) fn finish_action(&self, id: u64) {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.running.as_ref().is_some_and(|action| action.id == id) {
            queue.running = None;
            queue.running_base = None;
        }
        let has_entries = !queue.entries.is_empty();
        drop(queue);
        self.notify_changed();
        if has_entries {
            self.inner.wake.notify_one();
        }
    }

    /// Wait for human input that can actually enter the next model step.
    /// Subscribe before checking so an enqueue can never slip between the
    /// eligibility check and the wait. Do not consume a producer's wakeup.
    pub(crate) async fn wait_for_human(&self) {
        let mut changes = self.subscribe_changes();
        loop {
            {
                let queue = self.inner.queue.lock().unwrap();
                if queue.next_slice().into_iter().any(|i| {
                    let entry = &queue.entries[i];
                    !entry.is_stale(queue.generation)
                        && matches!(
                            &entry.entry,
                            Entry::User(_)
                                | Entry::Plugin {
                                    input: PluginInput {
                                        origin: None,
                                        text: Some(_),
                                        ..
                                    },
                                    ..
                                }
                        )
                }) {
                    return;
                }
            }
            // This inbox holds the sender for the lifetime of the wait.
            changes.changed().await.expect("inbox still open");
        }
    }

    /// Human messages waiting to be delivered, for frontend projection.
    pub fn pending_users(&self) -> Vec<String> {
        let queue = self.inner.queue.lock().unwrap();
        queue
            .entries
            .iter()
            .filter(|entry| !entry.is_stale(queue.generation))
            .filter_map(|entry| match &entry.entry {
                Entry::User(text) => Some(text.clone()),
                Entry::Plugin { input, .. } => input.text.clone(),
                Entry::TaskFinished(_) | Entry::Action(_) => None,
            })
            .collect()
    }

    /// Input in delivery order, including a currently running command.
    pub fn pending(&self) -> Vec<PendingInput> {
        let queue = self.inner.queue.lock().unwrap();
        queue
            .running
            .iter()
            .cloned()
            .map(PendingInput::Action)
            .chain(
                queue
                    .delivery
                    .inputs
                    .iter()
                    .filter(|input| {
                        input.state == crate::delivery::State::Queued
                            && input.operation_id.is_none()
                            && !queue
                                .entries
                                .iter()
                                .any(|entry| entry.input_id == Some(input.id))
                    })
                    .map(|input| PendingInput::Message(input.preview.clone())),
            )
            .chain(
                queue
                    .entries
                    .iter()
                    .filter(|entry| !entry.is_stale(queue.generation))
                    .filter_map(|entry| match &entry.entry {
                        Entry::User(text) => Some(PendingInput::Message(text.clone())),
                        Entry::Plugin { input, .. } => {
                            input.text.clone().map(PendingInput::Message)
                        }
                        Entry::Action(action) => Some(PendingInput::Action(action.clone())),
                        Entry::TaskFinished(_) => None,
                    }),
            )
            .collect()
    }

    /// A stop decision may only be accepted against this exact quiet inbox.
    pub(crate) fn quiet_revision(&self) -> Option<(u64, u64)> {
        let queue = self.inner.queue.lock().unwrap();
        (queue.entries.is_empty()
            && queue.controls.is_empty()
            && queue.settlements.is_empty()
            && queue.control_work.is_empty()
            && queue.running.is_none())
        .then_some((queue.generation, queue.revision))
    }

    /// Serialize synchronous verdict acceptance with all input producers.
    /// The callback must not access the inbox or await external work.
    pub(crate) fn accept_if_quiet<T>(
        &self,
        revision: (u64, u64),
        accept: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<Option<T>> {
        let queue = self.inner.queue.lock().unwrap();
        if (queue.generation, queue.revision) != revision
            || !queue.entries.is_empty()
            || !queue.controls.is_empty()
            || !queue.settlements.is_empty()
            || !queue.control_work.is_empty()
            || queue.running.is_some()
        {
            return Ok(None);
        }
        accept().map(Some)
    }

    /// Producer-side input stamp for no-progress retry guards. Submissions,
    /// clearing and session replacement advance it; draining input, observer
    /// wakeups and delivery diagnostics do not. It is not a delivery receipt.
    pub fn input_revision(&self) -> (u64, u64) {
        let queue = self.inner.queue.lock().unwrap();
        (queue.generation, queue.revision)
    }

    /// Whether any source has input waiting.
    pub fn is_empty(&self) -> bool {
        let queue = self.inner.queue.lock().unwrap();
        queue.entries.is_empty()
            && queue.controls.is_empty()
            && queue.settlements.is_empty()
            && queue.control_work.is_empty()
    }

    /// Register an observer synchronously, before checking authoritative input
    /// eligibility. A change between the check and `changed().await` is retained
    /// for every subscriber; no observer consumes another observer's wakeup.
    /// Do not hold a watch borrow while checking eligibility.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    fn notify_changed(&self) {
        self.inner.queue.lock().unwrap().publish_delivery();
        self.inner
            .changes
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    /// Task eligibility can change without enqueueing a new marker, for example
    /// when its last foreground observer releases a completed result. The task
    /// table lock must already be released before publishing this wakeup.
    pub(crate) fn wake_observers(&self) {
        self.notify_changed();
        self.inner.wake.notify_one();
    }

    /// Wait until a producer has queued something.
    ///
    /// This is an edge notification, not a claim. Callers must inspect or drive
    /// the queue afterward; a permit may be stale because the active agent
    /// drained the corresponding entry first.
    pub async fn notified(&self) {
        self.inner.wake.notified().await;
    }

    /// Discard human input and pending commands when changing conversations.
    /// Task markers stay with the agent-owned task set.
    pub fn clear_users(&self) {
        let settlement = self.inner.message_settlement.lock().unwrap();
        let mut queue = self.inner.queue.lock().unwrap();
        queue.revision += 1;
        queue.boundary_compaction = None;
        for input in &mut queue.delivery.inputs {
            if input.state == crate::delivery::State::Queued && input.operation_id.is_none() {
                input.state = crate::delivery::State::Discarded;
                input.reason = Some("queued input cleared".into());
            }
        }
        queue.controls.clear();
        queue.control_work.clear();
        let ids: Vec<_> = queue
            .entries
            .iter()
            .filter_map(|entry| entry.input_id)
            .collect();
        let notices = queue.messages.discard(&ids, "queued input cleared");
        let mut forgotten = Vec::new();
        queue.entries.retain(|entry| {
            let keep = matches!(entry.entry, Entry::TaskFinished(_));
            if !keep {
                forgotten.extend(entry.stored.clone());
            }
            keep
        });
        drop(queue);
        Stored::forget(forgotten);
        crate::messaging::publish_notices(notices, settlement);
        self.wake_observers();
    }

    pub(crate) fn push_task_finished(&self, id: u64) {
        self.push(Entry::TaskFinished(id));
    }

    fn push(&self, entry: Entry) -> Option<u64> {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.revision += 1;
        let id = queue.enqueue(entry);
        drop(queue);
        self.notify_changed();
        self.inner.wake.notify_one();
        id
    }

    /// Acquire a bounded slice, merging eligible entries in current queue order.
    ///
    /// Commands block subsequent user intent, not current-work feedback. Stale
    /// native input is also acquired for disposition, never model delivery. The
    /// first entry always moves even if it alone exceeds the byte budget.
    pub(crate) fn drain_tracked(&self) -> Drained {
        let mut queue = self.inner.queue.lock().unwrap();
        let mut out = Vec::new();
        for index in queue.next_slice() {
            out.push(queue.entries.remove(index - out.len()).unwrap());
        }
        // Re-arm only after making progress. An ineligible command/human tail
        // must not manufacture an endless stream of observer wakeups.
        let has_tail = !queue.entries.is_empty();
        drop(queue);
        if !out.is_empty() {
            self.notify_changed();
            if has_tail {
                self.inner.wake.notify_one();
            }
        }
        Drained {
            pending: out.into(),
            acceptance: crate::delivery::Acceptance {
                inbox: self.clone(),
                ids: Vec::new(),
            },
        }
    }

    #[cfg(test)]
    pub(crate) fn drain(&self) -> Vec<Entry> {
        self.drain_tracked()
            .map(|envelope| envelope.entry)
            .collect()
    }
}

/// An input slice acquired by the driver. Only attempted entries belong to
/// the delivery guard; an early return puts the unattempted tail back.
pub(crate) struct Drained {
    pending: VecDeque<Envelope>,
    acceptance: crate::delivery::Acceptance,
}

impl Iterator for Drained {
    type Item = Envelope;

    fn next(&mut self) -> Option<Envelope> {
        let envelope = self.pending.pop_front()?;
        self.acceptance.ids.extend(envelope.input_id);
        Some(envelope)
    }
}

impl Drained {
    /// Restore the current envelope if its own append was not attempted.
    pub(crate) fn retry(&mut self, envelope: Envelope) {
        if envelope.input_id.is_some() {
            debug_assert_eq!(self.acceptance.ids.last().copied(), envelope.input_id);
            self.acceptance.ids.pop();
        }
        self.pending.push_front(envelope);
    }
}

impl Drop for Drained {
    fn drop(&mut self) {
        if self.pending.is_empty() {
            return;
        }
        let inbox = &self.acceptance.inbox;
        let mut queue = inbox.inner.queue.lock().unwrap();
        // A slice can skip blocked actions/human inputs. Restore their exact
        // order relative to the tail and any arrivals during acceptance.
        // This is not a producer submission. Advancing its revision would
        // defeat the driver's no-progress park after a failed commit.
        queue.entries.append(&mut self.pending);
        queue
            .entries
            .make_contiguous()
            .sort_unstable_by_key(|envelope| envelope.order);
        drop(queue);
        inbox.notify_changed();
        inbox.inner.wake.notify_one();
    }
}

/// Enqueue order for durable entries: wall-clock nanoseconds, strictly
/// increasing within this process.
fn durable_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last + 1);
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(seen) => last = seen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_journal_reload_keeps_a_live_stage_until_its_holder_releases_it() {
        use crate::session::{DurableInbox, StoredInput};
        #[derive(Default)]
        struct Store(Mutex<Vec<StoredInput>>);
        impl DurableInbox for Store {
            fn put(&self, input: &StoredInput) -> anyhow::Result<()> {
                let mut entries = self.0.lock().unwrap();
                assert!(entries.is_empty(), "fallback must not write the stage twice");
                entries.push(input.clone());
                Ok(())
            }
            fn remove(&self, _: &[String]) -> anyhow::Result<()> { Ok(()) }
            fn list(&self) -> anyhow::Result<Vec<StoredInput>> { Ok(self.0.lock().unwrap().clone()) }
        }
        let key = "agent-reply:worker-1:41";
        let inbox = Inbox::new();
        let store = Arc::new(Store::default());
        inbox.set_durable_inbox(Some(store.clone()));
        let generation = inbox.generation();
        inbox.stage_durable_reply(generation, key, "exact".into()).unwrap();
        inbox.reload_session(&Default::default());
        assert_eq!(inbox.restore_durable(store, &Default::default()).unwrap(), 0);
        assert!(inbox.is_empty());
        let mut input = PluginInput::new("exact", Vec::new());
        input.origin = Some(MessageOrigin::Agent);
        assert!(inbox.push_durable_reply(generation, key, input).is_some());
        assert_eq!(inbox.pending_users(), ["exact"]);
    }

    #[test]
    fn restored_stage_stays_owned_while_drained_before_acceptance() {
        use crate::session::{DurableInbox, StoredInput, StoredInputKind};
        struct Store(StoredInput);
        impl DurableInbox for Store {
            fn put(&self, _: &StoredInput) -> anyhow::Result<()> { unreachable!("replay does not put") }
            fn remove(&self, _: &[String]) -> anyhow::Result<()> { Ok(()) }
            fn list(&self) -> anyhow::Result<Vec<StoredInput>> { Ok(vec![self.0.clone()]) }
        }
        let key = "agent-reply:worker-1:41";
        let inbox = Inbox::new();
        let store = Arc::new(Store(StoredInput {
            id: key.into(), seq: 1,
            input: StoredInputKind::Message {
                text: "[reply from worker to #41]\nexact".into(),
                origin: Some(MessageOrigin::Agent), answer_optional: true, request: None,
            },
        }));
        assert_eq!(inbox.restore_durable(store, &Default::default()).unwrap(), 1);
        let mut drained = inbox.drain_tracked();
        assert!(drained.next().is_some());
        assert!(inbox.is_empty());
        assert!(inbox.has_taken_reply(key));
        assert_eq!(inbox.reply_watermark("agent-reply:worker-1:"), 41);
    }

    mod context_compaction;

    fn settings(effort: Option<&str>) -> Settings {
        Settings {
            provider: ProviderId::default_instance("test"),
            model: "model".into(),
            effort: effort.map(str::to_owned),
        }
    }

    fn configured() -> Inbox {
        let inbox = Inbox::new();
        inbox.set_settings(settings(None));
        inbox.observe_effort_options(
            &ProviderId::default_instance("test"),
            "model",
            EffortOptions {
                levels: vec!["low".into(), "medium".into(), "high".into()],
                default: Some("low".into()),
            },
        );
        inbox
    }

    #[test]
    fn stop_acceptance_requires_the_same_quiet_submission_revision() {
        let inbox = Inbox::new();
        let revision = inbox.quiet_revision().unwrap();
        inbox.push_user("correction");
        assert!(inbox.quiet_revision().is_none());
        inbox.clear_users();
        assert!(
            inbox
                .accept_if_quiet(revision, || -> anyhow::Result<()> {
                    panic!("a discarded submission still invalidates the check")
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(
            inbox
                .accept_if_quiet(inbox.quiet_revision().unwrap(), || Ok(42))
                .unwrap(),
            Some(42)
        );
    }

    #[test]
    fn input_producers_cannot_overtake_verdict_acceptance() {
        let inbox = Inbox::new();
        let producer = inbox.clone();
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
        let pushed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pushed_by_worker = pushed.clone();
        let worker = std::thread::spawn(move || {
            start_rx.recv().unwrap();
            attempt_tx.send(()).unwrap();
            producer.push_user("after acceptance");
            pushed_by_worker.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        inbox
            .accept_if_quiet(inbox.quiet_revision().unwrap(), || {
                start_tx.send(()).unwrap();
                attempt_rx.recv().unwrap();
                assert!(!pushed.load(std::sync::atomic::Ordering::SeqCst));
                Ok(())
            })
            .unwrap()
            .unwrap();
        worker.join().unwrap();
        assert_eq!(inbox.pending_users(), ["after acceptance"]);
    }

    #[test]
    fn desired_cycles_follow_fifo_without_double_counting_a_running_commit() {
        let inbox = configured();
        inbox.push_action(Action::CycleEffort);
        inbox.push_user("between cycles");
        inbox.push_action(Action::CycleEffort);
        let snapshot = inbox.snapshot();
        assert_eq!(snapshot.settings, Some(settings(None)));
        assert_eq!(
            snapshot.desired.unwrap().effort_label.as_deref(),
            Some("high")
        );
        let first = inbox.start_action().unwrap();
        inbox.set_settings(settings(Some("medium")));
        assert_eq!(
            inbox.snapshot().desired.unwrap().effort_label.as_deref(),
            Some("high")
        );
        inbox.finish_action(first.id);
        inbox.drain();
        let second = inbox.start_action().unwrap();
        inbox.set_settings(settings(Some("high")));
        let desired = inbox.snapshot().desired.unwrap();
        assert_eq!(desired.effort_label.as_deref(), Some("high"));
        assert!(desired.effort_pending);
        inbox.finish_action(second.id);
        assert!(!inbox.snapshot().desired.unwrap().effort_pending);
    }

    #[test]
    fn failing_or_cancelling_an_action_rebases_surviving_intent() {
        let inbox = configured();
        inbox.push_action(Action::Effort(Some("high".into())));
        inbox.push_action(Action::CycleEffort);
        assert_eq!(
            inbox.snapshot().desired.unwrap().effort_label.as_deref(),
            Some("low")
        );
        let failed = inbox.start_action().unwrap();
        // Failure/cancellation publishes no new effective settings.
        inbox.finish_action(failed.id);
        assert_eq!(
            inbox.snapshot().desired.unwrap().effort_label.as_deref(),
            Some("medium")
        );
        let cancelled = inbox.start_action().unwrap();
        inbox.finish_action(cancelled.id);
        let snapshot = inbox.snapshot();
        let desired = snapshot.desired.unwrap();
        assert_eq!(Some(desired.settings), snapshot.settings);
        assert_eq!(desired.effort_label.as_deref(), Some("low"));
        assert!(!desired.effort_pending);
    }

    #[test]
    fn model_selection_defaults_and_cycles_use_the_destination_catalog() {
        let inbox = configured();
        inbox.push_action(Action::Select {
            provider: ProviderId::default_instance("other"),
            model: "next".into(),
            effort: None,
        });
        inbox.push_action(Action::CycleEffort);
        assert!(inbox.snapshot().desired.unwrap().effort_label.is_none());
        inbox.observe_effort_options(
            &ProviderId::default_instance("other"),
            "next",
            EffortOptions {
                levels: vec!["small".into(), "large".into()],
                default: Some("small".into()),
            },
        );
        let desired = inbox.snapshot().desired.unwrap();
        assert_eq!(desired.effort_label.as_deref(), Some("large"));
        assert_eq!(
            desired.settings.provider,
            ProviderId::default_instance("other")
        );
        assert!(desired.model_pending && desired.effort_pending);
        assert_eq!(inbox.snapshot().settings, Some(settings(None)));
    }

    #[test]
    fn effort_catalogs_are_isolated_between_instances_of_the_same_type() {
        let inbox = Inbox::new();
        let first = ProviderId::new("family", "first");
        let second = ProviderId::new("family", "second");
        inbox.set_settings(Settings {
            provider: first.clone(),
            model: "shared-model".into(),
            effort: None,
        });
        inbox.observe_effort_options(
            &first,
            "shared-model",
            EffortOptions {
                levels: vec!["low".into(), "high".into()],
                default: Some("low".into()),
            },
        );
        inbox.observe_effort_options(
            &second,
            "shared-model",
            EffortOptions {
                levels: vec!["small".into(), "large".into()],
                default: Some("large".into()),
            },
        );
        assert_eq!(
            inbox.snapshot().desired.unwrap().effort_label.as_deref(),
            Some("low"),
            "the second instance overwrote the first instance's default"
        );
        inbox.push_action(Action::Select {
            provider: second.clone(),
            model: "shared-model".into(),
            effort: None,
        });
        inbox.push_action(Action::CycleEffort);
        let desired = inbox.snapshot().desired.unwrap();
        assert_eq!(desired.settings.provider, second);
        assert_eq!(desired.settings.effort.as_deref(), Some("small"));
        inbox.push_action(Action::Select {
            provider: first.clone(),
            model: "shared-model".into(),
            effort: None,
        });
        inbox.push_action(Action::CycleEffort);
        let desired = inbox.snapshot().desired.unwrap();
        assert_eq!(desired.settings.provider, first);
        assert_eq!(desired.settings.effort.as_deref(), Some("high"));
    }

    #[test]
    fn session_install_discards_old_intent_even_before_its_action_finishes() {
        let inbox = configured();
        inbox.push_action(Action::Resume("next.jsonl".into()));
        inbox.push_action(Action::Effort(Some("high".into())));
        assert!(!inbox.snapshot().desired.unwrap().effort_pending);
        let resume = inbox.start_action().unwrap();
        inbox.new_session();
        let next = Settings {
            provider: ProviderId::default_instance("other"),
            model: "next".into(),
            effort: Some("small".into()),
        };
        inbox.set_settings(next.clone());
        assert_eq!(inbox.snapshot().desired.unwrap().settings, next);
        inbox.finish_action(resume.id);
        assert!(!inbox.snapshot().desired.unwrap().effort_pending);
    }

    #[test]
    fn a_panel_from_an_old_session_cannot_submit_into_the_new_one() {
        let inbox = Inbox::new();
        let generation = inbox.snapshot().generation;
        inbox.new_session();
        assert!(
            inbox
                .push_action_for(generation, Action::Resume("old.jsonl".into()))
                .is_none()
        );
        assert!(inbox.is_empty());
        assert!(
            inbox
                .push_action_for(
                    inbox.snapshot().generation,
                    Action::Select {
                        provider: ProviderId::default_instance("test"),
                        model: "next".into(),
                        effort: None,
                    }
                )
                .is_some()
        );
    }

    #[test]
    fn drain_is_fifo_and_keeps_message_boundaries() {
        let inbox = Inbox::new();
        inbox.push_user("one");
        inbox.push_task_finished(7);
        inbox.push_user("two");

        assert_eq!(
            inbox.drain(),
            [
                Entry::User("one".into()),
                Entry::TaskFinished(7),
                Entry::User("two".into()),
            ]
        );
        assert!(inbox.is_empty());
    }

    #[test]
    fn a_boundary_is_entry_bounded_without_dropping_the_tail() {
        let inbox = Inbox::new();
        for i in 0..MAX_DRAIN_ENTRIES + 3 {
            inbox.push_user(i.to_string());
        }

        assert_eq!(inbox.drain().len(), MAX_DRAIN_ENTRIES);
        assert_eq!(inbox.pending_users(), ["32", "33", "34"]);
    }

    #[test]
    fn an_oversized_head_cannot_wedge_the_queue() {
        let inbox = Inbox::new();
        inbox.push_user("x".repeat(MAX_DRAIN_BYTES + 1));
        inbox.push_user("after");

        assert_eq!(inbox.drain().len(), 1);
        assert_eq!(inbox.pending_users(), ["after"]);
    }

    fn feedback(text: impl Into<String>, origin: MessageOrigin) -> PluginInput {
        PluginInput {
            origin: Some(origin),
            ..PluginInput::new(text, Vec::new())
        }
    }

    fn plugin_entry(input: PluginInput) -> Entry {
        Entry::Plugin {
            input,
            generation: 0,
        }
    }

    #[test]
    fn feedback_passes_commands_but_human_intent_keeps_its_order() {
        let inbox = Inbox::new();
        let before = feedback("before command", MessageOrigin::Agent);
        let after = feedback("after command", MessageOrigin::Agent);
        let runtime = feedback("runtime", MessageOrigin::Runtime);
        let prepared = PluginInput::new("prepared human input", Vec::new());
        let compaction = feedback("not current-work feedback", MessageOrigin::Compaction);
        inbox.push_user("human before");
        inbox.push_plugin(before.clone());
        let first = inbox.push_action(Action::CycleEffort);
        inbox.push_user("[note from child] still human");
        inbox.push_plugin(prepared.clone());
        inbox.push_plugin(compaction.clone());
        inbox.push_plugin(after.clone());
        inbox.push_task_finished(7);
        let second = inbox.push_action(Action::CycleEffort);
        inbox.push_plugin(runtime.clone());
        inbox.push_user("human last");

        assert!(inbox.start_action().is_none());
        assert_eq!(
            inbox.drain(),
            [
                Entry::User("human before".into()),
                plugin_entry(before),
                plugin_entry(after),
                Entry::TaskFinished(7),
                plugin_entry(runtime),
            ]
        );
        assert_eq!(inbox.start_action().unwrap().id, first);
        assert!(
            inbox.drain().is_empty(),
            "a running action is still a barrier"
        );
        inbox.finish_action(first);
        assert!(inbox.start_action().is_none());
        assert_eq!(
            inbox.drain(),
            [
                Entry::User("[note from child] still human".into()),
                plugin_entry(prepared),
                plugin_entry(compaction),
            ]
        );
        assert_eq!(inbox.start_action().unwrap().id, second);
        inbox.finish_action(second);
        assert_eq!(inbox.drain(), [Entry::User("human last".into())]);
    }

    #[test]
    fn idle_commands_are_not_postponed_by_preceding_feedback() {
        let inbox = Inbox::new();
        inbox.push_task_finished(1);
        let note = feedback("waiting for an answer", MessageOrigin::Agent);
        inbox.push_plugin(note.clone());
        let action = inbox.push_action(Action::CycleEffort);
        inbox.push_user("after selection");

        assert!(inbox.action_is_next());
        assert_eq!(inbox.start_action().unwrap().id, action);
        inbox.finish_action(action);
        assert_eq!(
            inbox.drain(),
            [
                Entry::TaskFinished(1),
                plugin_entry(note),
                Entry::User("after selection".into()),
            ]
        );
    }

    #[test]
    fn prepared_human_input_also_precedes_an_idle_command() {
        let inbox = Inbox::new();
        let prepared = PluginInput::new("prepared first", Vec::new());
        inbox.push_plugin(prepared.clone());
        inbox.push_action(Action::CycleEffort);
        assert!(!inbox.action_is_next());
        assert!(inbox.start_action().is_none());
        assert_eq!(inbox.drain(), [plugin_entry(prepared)]);
        assert!(inbox.action_is_next());
        assert!(inbox.start_action().is_some());
    }

    #[test]
    fn bounded_feedback_drains_keep_both_class_orders() {
        let inbox = Inbox::new();
        let first = inbox.push_action(Action::CycleEffort);
        inbox.push_user("human one");
        for index in 0..MAX_DRAIN_ENTRIES + 3 {
            inbox.push_plugin(feedback(index.to_string(), MessageOrigin::Agent));
            if index == 10 {
                inbox.push_action(Action::CycleEffort);
                inbox.push_user("human two");
            }
        }
        let first_slice = inbox.drain();
        assert_eq!(first_slice.len(), MAX_DRAIN_ENTRIES);
        for (index, entry) in first_slice.into_iter().enumerate() {
            assert_eq!(
                entry,
                plugin_entry(feedback(index.to_string(), MessageOrigin::Agent))
            );
        }
        assert_eq!(
            inbox.drain(),
            (MAX_DRAIN_ENTRIES..MAX_DRAIN_ENTRIES + 3)
                .map(|index| plugin_entry(feedback(index.to_string(), MessageOrigin::Agent)))
                .collect::<Vec<_>>()
        );
        assert_eq!(inbox.pending_users(), ["human one", "human two"]);
        assert_eq!(inbox.start_action().unwrap().id, first);
        inbox.finish_action(first);
        assert_eq!(inbox.drain(), [Entry::User("human one".into())]);
        let second = inbox.start_action().unwrap();
        inbox.finish_action(second.id);
        assert_eq!(inbox.drain(), [Entry::User("human two".into())]);
    }

    #[test]
    fn feedback_text_counts_toward_the_merged_byte_budget() {
        let inbox = Inbox::new();
        inbox.push_user("x".repeat(MAX_DRAIN_BYTES - 1));
        inbox.push_action(Action::CycleEffort);
        let feedback = feedback("two bytes do not fit", MessageOrigin::Agent);
        inbox.push_plugin(feedback.clone());
        inbox.push_task_finished(4);
        assert_eq!(inbox.drain().len(), 1);
        assert_eq!(
            inbox.drain(),
            [plugin_entry(feedback), Entry::TaskFinished(4)]
        );

        let oversized = PluginInput::runtime("x".repeat(MAX_DRAIN_BYTES + 1), Vec::new());
        inbox.push_plugin(oversized.clone());
        inbox.push_plugin(PluginInput::runtime("after", Vec::new()));
        assert_eq!(inbox.drain(), [plugin_entry(oversized)]);
        assert_eq!(
            inbox.drain(),
            [plugin_entry(PluginInput::runtime("after", Vec::new()))]
        );
    }

    #[test]
    fn stale_native_input_drains_for_disposition_without_blocking_commands() {
        let inbox = Inbox::new();
        let old = feedback("old child note", MessageOrigin::Agent);
        let human = PluginInput::new("old prepared input", Vec::new());
        inbox.push_plugin(old.clone());
        inbox.push_plugin(human.clone());
        inbox.push_task_finished(4);
        inbox.new_session();
        let action = inbox.push_action(Action::CycleEffort);
        assert!(inbox.pending_users().is_empty());
        assert_eq!(inbox.pending().len(), 1, "only the new action is pending");
        assert_eq!(inbox.start_action().unwrap().id, action);
        inbox.finish_action(action);
        assert_eq!(
            inbox.drain(),
            [
                plugin_entry(old),
                plugin_entry(human),
                Entry::TaskFinished(4)
            ]
        );
        assert!(inbox.is_empty());
    }

    #[test]
    fn human_and_feedback_input_drain_in_enqueue_order() {
        let inbox = Inbox::new();
        let prepared = PluginInput::new("prepared human input", Vec::new());
        inbox.push_user("[note from child] still human");
        inbox.push_plugin(prepared.clone());
        assert_eq!(
            inbox.drain(),
            [
                Entry::User("[note from child] still human".into()),
                plugin_entry(prepared),
            ]
        );

        for origin in [MessageOrigin::Agent, MessageOrigin::Runtime] {
            inbox.push_user("queued human");
            let note = feedback("real feedback", origin);
            inbox.push_plugin(note.clone());
            assert_eq!(
                inbox.drain(),
                [Entry::User("queued human".into()), plugin_entry(note)]
            );
        }
    }

    #[test]
    fn only_accepted_outstanding_controls_request_next_step() {
        let inbox = Inbox::new();
        inbox.push_action(Action::CycleEffort);
        inbox.push_control(PluginControl::new(Vec::new(), true, "queued control"));
        assert!(!inbox.has_control_work());
        inbox.drain_controls();
        assert!(!inbox.has_control_work());
        inbox.control_applied("goal".into(), true);
        assert!(inbox.has_control_work());
        inbox.control_applied("goal".into(), false);
        assert!(!inbox.has_control_work());
        inbox.control_applied("goal".into(), true);
        inbox.take_control_work();
        assert!(!inbox.has_control_work());
    }

    #[tokio::test]
    async fn observer_registration_has_no_check_subscribe_or_shared_permit_race() {
        let inbox = Inbox::new();
        inbox.push_plugin(feedback("already queued", MessageOrigin::Agent));
        let mut first = inbox.subscribe_changes();
        assert!(!inbox.is_empty());
        assert!(
            !first.has_changed().unwrap(),
            "queued state needs no new edge"
        );
        inbox.drain();
        first.borrow_and_update();
        let mut second = inbox.subscribe_changes();
        assert!(inbox.is_empty());
        // Arrive after the authoritative check, before either await registers.
        let producer = inbox.clone();
        std::thread::spawn(move || {
            producer.push_plugin(feedback("racing input", MessageOrigin::Agent));
        })
        .join()
        .unwrap();
        assert!(first.has_changed().unwrap());
        assert!(second.has_changed().unwrap());
        first.changed().await.unwrap();
        second.changed().await.unwrap();
        assert!(!inbox.is_empty());
        inbox.drain();
        first.changed().await.unwrap();
        assert!(inbox.is_empty(), "a stale wake is not input");
    }

    #[test]
    fn observers_see_controls_clears_session_changes_and_task_eligibility_changes() {
        let inbox = Inbox::new();
        let mut changes = inbox.subscribe_changes();
        inbox.control_applied("goal".into(), true);
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        inbox.control_applied("goal".into(), false);
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        inbox.clear_users();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        inbox.new_session();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        inbox.wake_observers();
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn a_blocked_empty_drain_does_not_publish_another_change() {
        let inbox = Inbox::new();
        inbox.push_action(Action::CycleEffort);
        inbox.push_user("behind the command");
        let changes = inbox.subscribe_changes();
        assert!(inbox.drain().is_empty());
        assert!(!changes.has_changed().unwrap());
    }

    #[test]
    fn clearing_a_session_queue_preserves_runtime_markers() {
        let inbox = Inbox::new();
        inbox.push_user("old conversation");
        inbox.push_task_finished(4);

        inbox.clear_users();

        assert_eq!(inbox.drain(), [Entry::TaskFinished(4)]);
    }
}
