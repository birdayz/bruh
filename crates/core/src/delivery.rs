//! Ephemeral input delivery diagnostics. Never conversation history or model
//! input. The inbox owns this ledger; observers only read its projections.

use crate::inbox::Inbox;
use crate::item::MessageOrigin;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const RECENT: usize = 128;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Accepted,
    Submitted,
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Input {
    /// Monotonic enqueue sequence within this owner, never reused.
    pub id: u64,
    pub generation: u64,
    pub origin: Option<MessageOrigin>,
    /// Bounded preview, not another copy of the conversation.
    pub preview: String,
    pub operation_id: Option<u64>,
    pub state: State,
    /// Journal record position, set only after durable acceptance.
    pub record: Option<u64>,
    pub request: Option<u64>,
    pub reason: Option<String>,
    pub blocked_by_action: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
    Preparing,
    Provider,
    Tool,
    Observer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub id: u64,
    pub kind: WaitKind,
    pub name: String,
    pub call_id: Option<String>,
    pub operation_id: Option<u64>,
    pub request: Option<u64>,
}

impl Wait {
    pub fn label(&self) -> String {
        match self.kind {
            WaitKind::Preparing => "request preparation (non-yieldable)".into(),
            WaitKind::Provider => format!(
                "provider {} · request #{} (non-yieldable)",
                self.name,
                self.request.unwrap_or(0)
            ),
            WaitKind::Tool => format!(
                "{} · call {} (non-yieldable admission/execution)",
                self.name,
                self.call_id.as_deref().unwrap_or("?")
            ),
            WaitKind::Observer => format!(
                "{} · task {} (awaiting result)",
                self.name,
                self.operation_id.unwrap_or(0)
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub owner: String,
    pub generation: u64,
    pub revision: u64,
    pub inputs: Vec<Input>,
    pub waits: Vec<Wait>,
}

impl Snapshot {
    /// Plain text shared by event renderers and frontends. No read receipt is
    /// inferred from a provider submission or a completed task.
    pub fn status(&self, input: &Input) -> String {
        match input.state {
            State::Queued => {
                if let Some(id) = input.blocked_by_action {
                    return format!("queued behind command #{id}");
                }
                let waits: Vec<_> = self.waits.iter().map(Wait::label).collect();
                if waits.is_empty() {
                    "queued for next safe boundary".into()
                } else {
                    format!("queued · waiting for {}", waits.join("; "))
                }
            }
            State::Accepted => "accepted into conversation · awaiting provider submission".into(),
            State::Submitted => format!(
                "submitted to provider · request #{} (not a read receipt)",
                input.request.unwrap_or(0)
            ),
            State::Discarded => format!(
                "discarded · {}",
                input.reason.as_deref().unwrap_or("not delivered")
            ),
        }
    }
}

pub(crate) struct Ledger {
    pub owner: String,
    pub revision: u64,
    pub next_input: u64,
    pub next_wait: u64,
    pub next_request: u64,
    pub next_reporter: u64,
    pub inputs: VecDeque<Input>,
    pub waits: Vec<Wait>,
    pub reporter: Option<(u64, crate::EventTx)>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            owner: uuid::Uuid::new_v4().to_string(),
            revision: 0,
            next_input: 0,
            next_wait: 0,
            next_request: 0,
            next_reporter: 0,
            inputs: VecDeque::new(),
            waits: Vec::new(),
            reporter: None,
        }
    }
}

impl Ledger {
    pub fn enqueue(
        &mut self,
        generation: u64,
        origin: Option<MessageOrigin>,
        text: &str,
        operation_id: Option<u64>,
    ) -> u64 {
        self.next_input += 1;
        let preview: String = text.chars().take(240).collect();
        let preview = if preview.len() < text.len() {
            format!("{preview}…")
        } else {
            preview
        };
        self.inputs.push_back(Input {
            id: self.next_input,
            generation,
            origin,
            preview,
            operation_id,
            state: State::Queued,
            record: None,
            request: None,
            reason: None,
            blocked_by_action: None,
        });
        self.next_input
    }

    pub fn prune(&mut self) {
        let mut terminal = self
            .inputs
            .iter()
            .filter(|input| matches!(input.state, State::Submitted | State::Discarded))
            .count();
        self.inputs.retain(|input| {
            if terminal > RECENT && matches!(input.state, State::Submitted | State::Discarded) {
                terminal -= 1;
                false
            } else {
                true
            }
        });
    }
}

/// A per-turn event subscription. Dropping it releases the event sender: child
/// runners must be able to drain and close their per-turn event channel.
pub(crate) struct Reporting {
    pub inbox: Inbox,
    pub id: u64,
}
impl Drop for Reporting {
    fn drop(&mut self) {
        self.inbox.stop_reporting_delivery(self.id);
    }
}

pub(crate) struct Acceptance {
    pub inbox: Inbox,
    pub ids: Vec<u64>,
}
impl Drop for Acceptance {
    fn drop(&mut self) {
        self.inbox
            .discard_unaccepted(&self.ids, "acceptance failed or was interrupted");
    }
}

/// Current work, not an input. The guard always removes its blocker, including
/// when a provider/tool future is cancelled or returns an error.
pub(crate) struct Waiting {
    pub inbox: Inbox,
    pub id: u64,
}
impl Waiting {
    pub fn observe(&self, operation: u64) {
        self.inbox.observe_delivery_wait(self.id, operation);
    }
    pub fn preparing(&self) {
        self.inbox.prepare_delivery_wait(self.id);
    }
    pub fn submit(&self, model: &str) {
        self.inbox.submit_delivery(self.id, model);
    }
}
impl Drop for Waiting {
    fn drop(&mut self) {
        self.inbox.end_delivery_wait(self.id);
    }
}
