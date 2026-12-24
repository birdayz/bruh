//! A root's queue as a connection keeps it, for tests that drive the
//! terminal without one: what was pushed is listed as the host would list it.

use std::sync::Mutex;

use anyhow::Result;
use bruh_core::delivery;
use bruh_core::provider::{EffortOptions, ProviderId};
use bruh_proto::pb;

use crate::link::{self, PendingKind};

#[derive(Default)]
pub(crate) struct Queue {
    pub inbox: Mutex<pb::InboxSnapshot>,
    /// Effort options the terminal reported, in order.
    pub observed: Mutex<Vec<(ProviderId, String, EffortOptions)>>,
    next_action: Mutex<u64>,
    /// What the host's delivery records say of the messages pushed.
    delivered: bruh_core::Inbox,
}

impl Queue {
    pub fn new() -> Self {
        Queue {
            inbox: Mutex::new(pb::InboxSnapshot {
                empty: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// A queue showing the session at `path` with these settings.
    pub fn with(path: Option<&std::path::Path>, settings: Option<pb::SettingsInfo>) -> Self {
        let queue = Self::new();
        {
            let mut inbox = queue.inbox.lock().unwrap();
            inbox.session_path = path.map(|p| p.display().to_string()).unwrap_or_default();
            inbox.settings = settings.into();
        }
        queue
    }

    /// What is waiting, as the terminal lists it: messages, and actions by kind.
    pub fn pending(&self) -> Vec<PendingKind> {
        self.inbox
            .lock()
            .unwrap()
            .pending
            .iter()
            .filter_map(|item| item.kind.clone())
            .collect()
    }

    /// The host takes what is waiting, as its loop does: the messages, in order.
    pub fn take(&self) -> Vec<String> {
        let mut inbox = self.inbox.lock().unwrap();
        let taken = std::mem::take(&mut inbox.pending);
        inbox.actions.clear();
        inbox.empty = true;
        taken
            .into_iter()
            .filter_map(|item| match item.kind {
                Some(PendingKind::Message(text)) => Some(text),
                _ => None,
            })
            .collect()
    }

    fn push(&self, kind: PendingKind) {
        let mut inbox = self.inbox.lock().unwrap();
        inbox.pending.push(pb::PendingInputItem {
            kind: Some(kind),
            ..Default::default()
        });
        inbox.empty = false;
    }
}

impl link::Queue for Queue {
    fn snapshot(&self) -> pb::InboxSnapshot {
        self.inbox.lock().unwrap().clone()
    }
    fn delivery(&self) -> delivery::Snapshot {
        self.delivered.delivery()
    }
    fn push_user(&self, text: String) -> Result<()> {
        self.delivered.push_user(text.clone());
        self.push(PendingKind::Message(text));
        Ok(())
    }
    /// Listed by its text, as the host lists plugin input.
    fn push_plugin(&self, input: bruh_core::plugin::PluginInput) {
        if let Some(text) = input.text {
            self.push(PendingKind::Message(text));
        }
    }
    fn push_control(&self, _control: bruh_core::plugin::PluginControl) {}
    fn push_action(&self, action: pb::ActionSpec) {
        let generation = self.inbox.lock().unwrap().generation;
        self.push_action_for(generation, action);
    }
    fn push_action_for(&self, generation: u64, action: pb::ActionSpec) -> Option<u64> {
        if generation != self.inbox.lock().unwrap().generation {
            return None;
        }
        let id = {
            let mut next = self.next_action.lock().unwrap();
            *next += 1;
            *next
        };
        let pending = pb::PendingActionInfo {
            id,
            generation,
            action: action.into(),
            running: false,
            ..Default::default()
        };
        self.inbox.lock().unwrap().actions.push(pending.clone());
        self.push(PendingKind::Action(Box::new(pending)));
        Some(id)
    }
    fn observe_effort_options(&self, provider: &ProviderId, model: &str, options: EffortOptions) {
        self.observed
            .lock()
            .unwrap()
            .push((provider.clone(), model.to_owned(), options));
    }
    fn is_empty(&self) -> bool {
        self.inbox.lock().unwrap().empty
    }
}
