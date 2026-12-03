//! Typed local commands. They share the input FIFO but never become chat items.

use crate::compaction::Outcome as CompactionOutcome;
use crate::provider::{EffortOptions, ProviderId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// `None` inspects; `Some` selects a level.
    Effort(Option<String>),
    CycleEffort,
    InspectName,
    /// Set the manual name; `None` clears it.
    Name(Option<String>),
    /// Ask the current model to name the session from its conversation, then
    /// save that name. Sends the main request's prefix unchanged, so it reuses
    /// the provider's prompt cache.
    GenerateName,
    /// Normally idle-only; an explicit inbox context request promotes the same
    /// action to the next complete-history boundary.
    Compact,
    Select {
        provider: ProviderId,
        model: String,
        effort: Option<String>,
    },
    Resume(std::path::PathBuf),
    /// Move the session's working directory. A relative path is resolved
    /// against the directory the session is in when the move applies.
    ChangeDirectory(std::path::PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAction {
    pub id: u64,
    pub generation: u64,
    pub action: Action,
    pub running: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub provider: ProviderId,
    pub model: String,
    /// The explicit selection; `None` uses the provider's default.
    pub effort: Option<String>,
}

/// Core's projection of settings intent, not settings used by a request.
#[derive(Debug, Clone)]
pub struct Desired {
    pub settings: Settings,
    /// Resolved explicit/default level; absent when a cycle's catalog is unknown.
    pub effort_label: Option<String>,
    pub model_pending: bool,
    pub effort_pending: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub desired: Option<Desired>,
    pub generation: u64,
    pub session_path: Option<std::path::PathBuf>,
    pub settings: Option<Settings>,
    /// Running first, followed by queued actions in FIFO order.
    pub actions: Vec<PendingAction>,
}

#[derive(Debug, Clone)]
pub struct Selection {
    pub settings: Settings,
    pub options: EffortOptions,
    pub window: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Resumed {
    pub path: std::path::PathBuf,
    pub name: Option<String>,
    pub selection: Selection,
    pub cost: crate::Cost,
    /// Whether this session's current context has a main-request measurement;
    /// inherited historical usage is not a fresh context level.
    pub context_measured: bool,
    pub items: Vec<crate::Item>,
    /// Counts original human inputs, not generated or compacted messages.
    pub human_turns: usize,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Effort {
        settings: Settings,
        options: EffortOptions,
        changed: bool,
    },
    Name(Option<String>),
    Compact(CompactionOutcome),
    Selection(Selection),
    Resumed(Box<Resumed>),
    Directory(Directory),
}

/// Where a `ChangeDirectory` moved the session, and what it now loads there.
#[derive(Debug, Clone)]
pub struct Directory {
    pub cwd: std::path::PathBuf,
    pub previous: std::path::PathBuf,
    /// Context files discovered from the new directory, as now in the system
    /// prompt. Unchanged when discovery is disabled.
    pub context_files: Vec<std::path::PathBuf>,
}
