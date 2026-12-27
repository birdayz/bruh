//! Transport-neutral capabilities for explicit messages between session roots.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::Inbox;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Note,
    Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub owner: String,
    pub generation: u64,
    pub session: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub identity: Identity,
    pub agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub request_id: String,
    pub source: Source,
    pub kind: Kind,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub request_id: String,
    pub recipient: Identity,
    pub kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeStatus {
    Completed,
    Stopped,
    Failed,
    Discarded,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub receipt: Receipt,
    pub status: OutcomeStatus,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub receipt: Receipt,
    pub input_id: u64,
    pub record: u64,
}

/// Callbacks receive facts in settlement order. A durable transport queues
/// them here and persists them in `flush`, before publishing completion.
/// Callbacks may inspect, validate or admit input, but must not recursively
/// authorize, settle, revoke, replace or clear the same inbox's messaging lifecycle.
pub trait Observer: Send + Sync {
    fn accepted(&self, acceptance: Acceptance);
    fn finished(&self, outcome: Outcome);

    /// Drain an ordered transport handoff after releasing the settlement lock.
    fn flush(&self) {}
}

#[async_trait]
pub trait SessionMessenger: Send + Sync {
    /// Freeze the authorized source for a new invocation. `None` withdraws the
    /// messaging grant; it never permits cloning an older grant as a fallback.
    /// Implementations must keep captured authority fenced for that invocation.
    fn snapshot(&self) -> Option<Arc<dyn SessionMessenger>> {
        None
    }

    async fn send(&self, target: &str, message: &str, request: bool) -> Result<Receipt, String>;
    /// Wait for a note's delivery or a request's terminal outcome.
    async fn wait(&self, request_id: &str) -> Result<Outcome, String>;
}

/// Authority for one recipient incarnation, not ownership of its runner.
#[derive(Clone)]
pub struct Recipient {
    pub(crate) inbox: Inbox,
    pub(crate) identity: Identity,
}

impl Recipient {
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn validate(&self) -> Result<(), String> {
        self.inbox.validate_message_identity(&self.identity)
    }

    /// Fence this incarnation and hand off its pending outcomes. Before taking
    /// the transport offline, its owner must drain prior handoffs separately.
    /// The agent itself keeps running.
    pub fn revoke(&self) {
        self.inbox.revoke_messages(&self.identity);
    }

    pub fn admit(
        &self,
        envelope: Envelope,
        observer: Arc<dyn Observer>,
    ) -> Result<Receipt, String> {
        self.inbox.admit_message(&self.identity, envelope, observer)
    }
}

/// Authority to identify a live issuing agent. Its fields are never guest input.
#[derive(Clone)]
pub struct Sender {
    pub(crate) inbox: Inbox,
    pub(crate) source: Source,
}

impl Sender {
    /// Inspect the captured identity; authorize synchronous effects with
    /// `with_source` so replacement or revocation cannot race their admission.
    pub fn source(&self) -> Result<Source, String> {
        self.inbox
            .validate_message_identity(&self.source.identity)?;
        Ok(self.source.clone())
    }

    /// Validate the frozen source and authorize one synchronous effect while
    /// replacement and revocation are excluded. The closure may inspect the
    /// inbox, but must not recursively authorize or mutate its messaging lifecycle.
    pub fn with_source<T>(&self, work: impl FnOnce(&Source) -> T) -> Result<T, String> {
        self.inbox.with_message_source(&self.source, work)
    }
}

struct Pending {
    receipt: Receipt,
    observer: Arc<dyn Observer>,
    accepted: bool,
}

pub(crate) enum Notice {
    Accepted(Arc<dyn Observer>, Acceptance),
    Finished(Arc<dyn Observer>, Outcome),
}

impl Notice {
    pub(crate) fn publish(self) -> Arc<dyn Observer> {
        match self {
            Self::Accepted(observer, acceptance) => {
                observer.accepted(acceptance);
                observer
            }
            Self::Finished(observer, outcome) => {
                observer.finished(outcome);
                observer
            }
        }
    }
}

pub(crate) fn publish_notices(notices: Vec<Notice>, settlement: std::sync::MutexGuard<'_, ()>) {
    let observers: Vec<_> = notices.into_iter().map(Notice::publish).collect();
    drop(settlement);
    for observer in observers {
        observer.flush();
    }
}

pub(crate) struct Ledger {
    pub live: bool,
    pending: BTreeMap<u64, Pending>,
    last: Option<String>,
    final_text: Option<String>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            live: true,
            pending: BTreeMap::new(),
            last: None,
            final_text: None,
        }
    }
}

impl Ledger {
    pub(crate) fn contains(&self, request_id: &str) -> bool {
        self.pending
            .values()
            .any(|pending| pending.receipt.request_id == request_id)
    }

    pub(crate) fn insert(&mut self, input_id: u64, receipt: Receipt, observer: Arc<dyn Observer>) {
        self.pending.insert(
            input_id,
            Pending {
                receipt,
                observer,
                accepted: false,
            },
        );
    }

    pub(crate) fn accept(&mut self, ids: &[u64], record: u64) -> Vec<Notice> {
        let mut notices = Vec::new();
        for id in ids {
            let Some(pending) = self.pending.get_mut(id) else {
                continue;
            };
            if pending.accepted {
                continue;
            }
            pending.accepted = true;
            notices.push(Notice::Accepted(
                pending.observer.clone(),
                Acceptance {
                    receipt: pending.receipt.clone(),
                    input_id: *id,
                    record,
                },
            ));
            if pending.receipt.kind == Kind::Note {
                self.pending.remove(id);
            } else {
                self.final_text = None;
            }
        }
        notices
    }

    pub(crate) fn record(&mut self, records: &[crate::SessionRecord]) {
        for record in records {
            if let crate::SessionRecord::Item(crate::Item::Message {
                role: crate::Role::Assistant,
                text,
                ..
            }) = record
            {
                self.last = Some(text.clone());
            }
        }
    }

    pub(crate) fn response(&mut self, final_text: Option<String>) {
        self.final_text = final_text;
    }

    pub(crate) fn discard(&mut self, ids: &[u64], reason: &str) -> Vec<Notice> {
        let mut notices = Vec::new();
        for id in ids {
            if self
                .pending
                .get(id)
                .is_some_and(|pending| !pending.accepted)
            {
                let pending = self.pending.remove(id).expect("checked");
                notices.push(Notice::Finished(
                    pending.observer,
                    Outcome {
                        receipt: pending.receipt,
                        status: OutcomeStatus::Discarded,
                        text: reason.into(),
                    },
                ));
            }
        }
        notices
    }

    pub(crate) fn settle(
        &mut self,
        status: OutcomeStatus,
        reason: &str,
        queued: bool,
        notes: bool,
    ) -> (Vec<u64>, Vec<Notice>) {
        let ids: Vec<_> = self
            .pending
            .iter()
            .filter(|(_, pending)| {
                pending.accepted || (queued && (notes || pending.receipt.kind == Kind::Request))
            })
            .map(|(id, _)| *id)
            .collect();
        let last = self.last.as_deref().filter(|text| !text.trim().is_empty());
        let mut notices = Vec::new();
        for id in &ids {
            let pending = self.pending.remove(id).expect("selected");
            let text = if status == OutcomeStatus::Completed {
                self.final_text
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or("(no reply)")
                    .to_owned()
            } else if pending.accepted {
                match last {
                    Some(last) => format!("{reason}\n\nIts last message before that:\n{last}"),
                    None => reason.into(),
                }
            } else {
                reason.into()
            };
            notices.push(Notice::Finished(
                pending.observer,
                Outcome {
                    receipt: pending.receipt,
                    status,
                    text,
                },
            ));
        }
        if !self.pending.values().any(|pending| pending.accepted) {
            self.last = None;
            self.final_text = None;
        }
        (ids, notices)
    }
}

#[cfg(test)]
mod tests;
