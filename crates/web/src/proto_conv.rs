//! Typed Protobuf conversions for `bruh.web.v1` (RFC 0028): core to the
//! protocol for what the host sends. Back only where the host itself reads a
//! message: an action it is asked to run (`action_from_proto`), and the task
//! tally its conversation view keeps as a message (`tally_from_proto`).
//! Frontends never convert back (RFC 0037).

use std::path::PathBuf;
use std::time::Duration;

use bruh_core::Event;
use bruh_core::action::{Action, Outcome, PendingAction, Settings};
use bruh_core::compaction::Outcome as CompactionOutcome;
use bruh_core::inbox::PendingInput;
use bruh_core::item::Item;
use bruh_core::plugin::{CommandTable, Commands, PluginStatusState};
use bruh_core::stop::StopOutcome;
use bruh_core::task::{Listing, State as TaskState, Tally};

/// A transcript item as the protocol carries it: public for frontends' tests,
/// which build their fixtures as the host sends them.
pub use crate::conversation::entry as item_to_entry;
use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::{
    action_finished_update::Result as ActionResult, action_spec::Kind as ActionKind,
    entry::Kind as EntryKind, pending_input_item::Kind as PendingInputKind,
};

#[cfg(test)]
#[path = "proto_conv_tests.rs"]
mod tests;

pub fn settings_to_proto(settings: &Settings) -> pb::SettingsInfo {
    pb::SettingsInfo {
        provider: crate::provider_identity::to_proto(&settings.provider).into(),
        model: settings.model.clone(),
        effort: settings.effort.clone(),
        ..Default::default()
    }
}

pub fn action_to_proto(action: &Action) -> pb::ActionSpec {
    let kind = match action {
        Action::Effort(level) => ActionKind::Effort(level.clone().unwrap_or_default()),
        Action::CycleEffort => ActionKind::CycleEffort(true),
        Action::InspectName => ActionKind::InspectName(true),
        Action::Name(name) => ActionKind::Name(name.clone().unwrap_or_default()),
        Action::GenerateName => ActionKind::GenerateName(true),
        Action::Compact => ActionKind::Compact(true),
        Action::Select {
            provider,
            model,
            effort,
        } => ActionKind::Select(Box::new(pb::ActionSelect {
            provider: crate::provider_identity::to_proto(provider).into(),
            model: model.clone(),
            effort: effort.clone(),
            ..Default::default()
        })),
        Action::Resume(path) => ActionKind::Resume(path.display().to_string()),
        Action::ChangeDirectory(path) => ActionKind::ChangeDirectory(path.display().to_string()),
    };
    pb::ActionSpec {
        kind: Some(kind),
        ..Default::default()
    }
}

pub fn action_from_proto(spec: &pb::ActionSpec) -> Option<Action> {
    Some(match spec.kind.as_ref()? {
        ActionKind::Effort(level) => Action::Effort((!level.is_empty()).then(|| level.clone())),
        ActionKind::CycleEffort(_) => Action::CycleEffort,
        ActionKind::InspectName(_) => Action::InspectName,
        ActionKind::Name(name) => Action::Name((!name.is_empty()).then(|| name.clone())),
        ActionKind::GenerateName(_) => Action::GenerateName,
        ActionKind::Compact(_) => Action::Compact,
        ActionKind::Select(select) => Action::Select {
            provider: select
                .provider
                .as_option()
                .map(crate::provider_identity::from_proto)?,
            model: select.model.clone(),
            effort: select.effort.clone(),
        },
        ActionKind::Resume(path) => Action::Resume(PathBuf::from(path)),
        ActionKind::ChangeDirectory(path) => Action::ChangeDirectory(PathBuf::from(path)),
    })
}

pub fn pending_action_to_proto(action: &PendingAction) -> pb::PendingActionInfo {
    pb::PendingActionInfo {
        id: action.id,
        generation: action.generation,
        action: action_to_proto(&action.action).into(),
        running: action.running,
        ..Default::default()
    }
}

pub fn inbox_to_proto(inbox: &bruh_core::Inbox) -> pb::InboxSnapshot {
    let snapshot = inbox.snapshot();
    let desired = snapshot.desired.map(|d| pb::DesiredSettings {
        settings: settings_to_proto(&d.settings).into(),
        effort_label: d.effort_label,
        model_pending: d.model_pending,
        effort_pending: d.effort_pending,
        ..Default::default()
    });
    let pending = inbox
        .pending()
        .into_iter()
        .map(|item| pb::PendingInputItem {
            kind: Some(match item {
                PendingInput::Message(msg) => PendingInputKind::Message(msg),
                PendingInput::Action(act) => {
                    PendingInputKind::Action(Box::new(pending_action_to_proto(&act)))
                }
            }),
            ..Default::default()
        })
        .collect();
    pb::InboxSnapshot {
        desired: desired.into(),
        generation: snapshot.generation,
        session_path: snapshot
            .session_path
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        settings: snapshot.settings.as_ref().map(settings_to_proto).into(),
        actions: snapshot
            .actions
            .iter()
            .map(pending_action_to_proto)
            .collect(),
        pending,
        empty: inbox.is_empty(),
        ..Default::default()
    }
}

pub fn action_finished_to_proto(
    action: &PendingAction,
    result: &Result<Outcome, String>,
    elapsed: Duration,
) -> pb::ActionFinishedUpdate {
    let result = match result {
        Err(error) => Some(ActionResult::Error(error.clone())),
        Ok(Outcome::Effort {
            settings,
            options,
            changed,
        }) => Some(ActionResult::Effort(Box::new(pb::EffortOutcome {
            settings: settings_to_proto(settings).into(),
            levels: options.levels.clone(),
            default_effort: options.default.clone(),
            changed: *changed,
            ..Default::default()
        }))),
        Ok(Outcome::Selection(sel)) => {
            Some(ActionResult::Selection(Box::new(pb::SelectionOutcome {
                settings: settings_to_proto(&sel.settings).into(),
                levels: sel.options.levels.clone(),
                default_effort: sel.options.default.clone(),
                context_window: sel.window,
                ..Default::default()
            })))
        }
        Ok(Outcome::Name(name)) => Some(ActionResult::Name(name.clone().unwrap_or_default())),
        Ok(Outcome::Compact(outcome)) => {
            let (compacted, before, after, introduced) = match outcome {
                CompactionOutcome::NothingToCompact => (false, 0, 0, Vec::new()),
                CompactionOutcome::Compacted {
                    before,
                    after,
                    introduced,
                } => (
                    true,
                    *before as u64,
                    *after as u64,
                    introduced.iter().map(item_to_entry).collect(),
                ),
            };
            Some(ActionResult::Compact(Box::new(pb::CompactOutcome {
                compacted,
                before,
                after,
                introduced,
                ..Default::default()
            })))
        }
        Ok(Outcome::Directory(dir)) => {
            Some(ActionResult::Directory(Box::new(pb::DirectoryOutcome {
                cwd: dir.cwd.display().to_string(),
                previous: dir.previous.display().to_string(),
                context_files: dir
                    .context_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect(),
                ..Default::default()
            })))
        }
        Ok(Outcome::Resumed(_)) => None,
    };
    pb::ActionFinishedUpdate {
        action: pending_action_to_proto(action).into(),
        elapsed_ms: elapsed.as_millis() as u64,
        result,
        ..Default::default()
    }
}

pub fn stop_outcome_to_proto(outcome: StopOutcome) -> pb::StopOutcomeKind {
    match outcome {
        StopOutcome::Completed => pb::StopOutcomeKind::Completed,
        StopOutcome::Continued => pb::StopOutcomeKind::Continued,
        StopOutcome::Paused => pb::StopOutcomeKind::Paused,
        StopOutcome::Failed => pb::StopOutcomeKind::Failed,
    }
}

pub fn commands_to_proto(commands: &Commands) -> pb::CommandCatalog {
    pb::CommandCatalog {
        names: commands.names().map(str::to_owned).collect(),
        statuses: commands
            .statuses()
            .into_iter()
            .map(|status| pb::PluginStatusInfo {
                label: status.label,
                description: status.description,
                state: match status.state {
                    PluginStatusState::Working => pb::PluginStateKind::Working,
                    PluginStatusState::Completed => pb::PluginStateKind::Completed,
                    PluginStatusState::Blocked => pb::PluginStateKind::Blocked,
                    PluginStatusState::Paused => pb::PluginStateKind::Paused,
                    PluginStatusState::Failed => pb::PluginStateKind::Failed,
                }
                .into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

pub fn command_table_to_proto(table: &CommandTable) -> pb::CommandTableInfo {
    pb::CommandTableInfo {
        title: table.title.clone(),
        subtitle: table.subtitle.clone(),
        columns: table.columns.clone(),
        rows: table
            .rows
            .iter()
            .map(|row| pb::CommandRowInfo {
                id: row.id.clone(),
                cells: row.cells.clone(),
                details: row
                    .details
                    .iter()
                    .map(|(k, v)| pb::CommandDetail {
                        key: k.clone(),
                        value: v.clone(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect(),
        notice: table.notice.clone(),
        ..Default::default()
    }
}

pub fn tally_to_proto(tally: Tally) -> pb::TaskTally {
    pb::TaskTally {
        running: tally.running as u64,
        ready: tally.ready as u64,
        ..Default::default()
    }
}

pub fn tally_from_proto(proto: Option<&pb::TaskTally>) -> Tally {
    let Some(proto) = proto else {
        return Tally::default();
    };
    Tally {
        running: proto.running as usize,
        ready: proto.ready as usize,
    }
}

/// The most tasks a list carries: the newest. A session keeps every task it
/// started, and the whole list goes out again on each change.
pub const TASK_LIST_LIMIT: usize = 100;

/// About the most of one task's arguments a list carries, in bytes. A
/// script's source can be long; a list is for finding the task, not for
/// replaying it.
pub const TASK_ARGS_LIMIT: usize = 8 * 1024;

/// `text` up to `limit` bytes, never splitting a character, then `…`.
fn clip_bytes(text: &str, limit: usize) -> String {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Every string in `value` longer than the limit clipped; whether any was.
fn clip_strings(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) if text.len() > TASK_ARGS_LIMIT => {
            *text = clip_bytes(text, TASK_ARGS_LIMIT);
            true
        }
        serde_json::Value::Array(items) => items
            .iter_mut()
            .fold(false, |clipped, item| clip_strings(item) | clipped),
        serde_json::Value::Object(fields) => fields
            .values_mut()
            .fold(false, |clipped, field| clip_strings(field) | clipped),
        _ => false,
    }
}

/// A task's arguments within about [`TASK_ARGS_LIMIT`], and whether they had
/// to be cut. JSON arguments stay JSON, their long strings cut short; anything
/// else, or JSON that is long for other reasons, is cut short whole.
fn clip_args(args: &str) -> (String, bool) {
    if args.len() <= TASK_ARGS_LIMIT {
        return (args.to_string(), false);
    }
    if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(args) {
        clip_strings(&mut value);
        let clipped = value.to_string();
        if clipped.len() <= 2 * TASK_ARGS_LIMIT {
            return (clipped, true);
        }
    }
    (clip_bytes(args, TASK_ARGS_LIMIT), true)
}

/// The newest [`TASK_LIST_LIMIT`] of `listing` (oldest first, as the table
/// keeps it), each one's arguments clipped by [`clip_args`].
pub fn task_list_to_proto(listing: &[Listing]) -> pb::TaskList {
    let omitted = listing.len().saturating_sub(TASK_LIST_LIMIT);
    pb::TaskList {
        tasks: listing[omitted..]
            .iter()
            .map(|task| {
                let (args, args_clipped) = clip_args(&task.args);
                pb::TaskInfo {
                    id: task.id,
                    tool: task.tool.clone(),
                    state: match task.state {
                        TaskState::Queued => pb::TaskStateKind::Queued,
                        TaskState::Running => pb::TaskStateKind::Running,
                        TaskState::Finished => pb::TaskStateKind::Finished,
                        TaskState::Failed => pb::TaskStateKind::Failed,
                        TaskState::Cancelled => pb::TaskStateKind::Cancelled,
                    }
                    .into(),
                    args,
                    args_clipped,
                    elapsed_ms: u64::try_from(task.elapsed.as_millis()).unwrap_or(u64::MAX),
                    ready: task.ready,
                    ..Default::default()
                }
            })
            .collect(),
        omitted: omitted as u64,
        ..Default::default()
    }
}

pub fn task_update_to_proto(
    event: &Event,
    activity: &bruh_core::task::Activity,
) -> Option<pb::TaskUpdate> {
    let Event::Task {
        id,
        tool,
        state,
        result,
    } = event
    else {
        return None;
    };
    let state = match state {
        TaskState::Queued => pb::TaskStateKind::Queued,
        TaskState::Running => pb::TaskStateKind::Running,
        TaskState::Finished => pb::TaskStateKind::Finished,
        TaskState::Failed => pb::TaskStateKind::Failed,
        TaskState::Cancelled => pb::TaskStateKind::Cancelled,
    };
    let elapsed_ms = result
        .as_ref()
        .and_then(|done| done.elapsed)
        .or_else(|| activity.elapsed(*id))
        .map(|d| d.as_millis() as u64);
    let (has_result, is_error) = result
        .as_ref()
        .map_or((false, false), |done| (true, done.is_error));
    let result = result.as_ref().map(|done| {
        let item = Item::ToolResult {
            id: id.to_string(),
            output: done.text.clone().into(),
            output_kind: done.output_kind,
            metadata: done.metadata.clone(),
            elapsed: elapsed_ms.map(Duration::from_millis),
            is_error: done.is_error,
            presentation: done.presentation.clone(),
            synthetic: done.synthetic,
            images: done.images.clone(),
        };
        let Some(EntryKind::ToolResult(result)) = item_to_entry(&item).kind else {
            unreachable!("tool result maps to a tool result entry")
        };
        *result
    });
    // As its `result` carries it: the effects are typed there, not repeated.
    let presentation_json = result.as_ref().and_then(|r| r.presentation_json.clone());
    Some(pb::TaskUpdate {
        id: *id,
        tool: tool.clone(),
        state: state.into(),
        elapsed_ms,
        has_result,
        is_error,
        presentation_json,
        result: result.into(),
        tally: tally_to_proto(activity.tally()).into(),
        ..Default::default()
    })
}

pub fn live_step_to_proto(step: &bruh_agents::LiveStep) -> pb::AgentLiveStep {
    use pb::agent_live_step::Kind;
    match step {
        bruh_agents::LiveStep::AwaitingProvider => pb::AgentLiveStep {
            kind: Kind::KIND_AWAITING_PROVIDER.into(),
            ..Default::default()
        },
        bruh_agents::LiveStep::Retry {
            attempt,
            max_retries,
            delay,
            error,
        } => pb::AgentLiveStep {
            kind: Kind::KIND_RETRY.into(),
            retry: pb::RetryNotice {
                attempt: *attempt,
                max_retries: *max_retries,
                delay_ms: delay.as_millis() as u64,
                error: error.clone(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        bruh_agents::LiveStep::Reasoning { bytes } => pb::AgentLiveStep {
            kind: Kind::KIND_REASONING.into(),
            stream_bytes: *bytes as u64,
            ..Default::default()
        },
        bruh_agents::LiveStep::Responding { bytes } => pb::AgentLiveStep {
            kind: Kind::KIND_RESPONDING.into(),
            stream_bytes: *bytes as u64,
            ..Default::default()
        },
        bruh_agents::LiveStep::RunningTools { total } => pb::AgentLiveStep {
            kind: Kind::KIND_RUNNING_TOOLS.into(),
            running_tools: u32::try_from(*total).unwrap_or(u32::MAX),
            ..Default::default()
        },
        bruh_agents::LiveStep::Progress {
            purpose,
            completed,
            total,
        } => pb::AgentLiveStep {
            kind: Kind::KIND_PROGRESS.into(),
            progress: pb::ProgressUpdate {
                purpose: purpose.clone(),
                completed: *completed as u64,
                total: *total as u64,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        },
        bruh_agents::LiveStep::CheckingStop => pb::AgentLiveStep {
            kind: Kind::KIND_CHECKING_STOP.into(),
            ..Default::default()
        },
    }
}

pub fn deleted_agent_to_proto(spec: &bruh_agents::Spec) -> pb::DeletedAgent {
    pb::DeletedAgent {
        name: spec.name.clone(),
        parent: spec.parent.clone(),
        provider: crate::provider_identity::to_proto(&spec.provider).into(),
        model: spec.model.clone(),
        effort: spec.effort.clone().unwrap_or_default(),
        cwd: spec.cwd.display().to_string(),
        computer: spec.computer.clone().unwrap_or_default(),
        tools: spec.tools.clone().unwrap_or_default(),
        journal: spec
            .journal
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        created: spec.created,
        ..Default::default()
    }
}

pub fn secret_state_to_proto(state: &bruh_secrets::SecretState) -> pb::SecretState {
    pb::SecretState {
        vaults: state
            .vaults
            .iter()
            .map(|v| {
                let (state_enum, reason, can_unlock_interactive) = match &v.status {
                    bruh_secrets::VaultStatus::Unlocked => {
                        (pb::VaultState::VAULT_STATE_UNLOCKED, String::new(), false)
                    }
                    bruh_secrets::VaultStatus::Locked {
                        reason,
                        can_unlock_interactive,
                    } => (
                        pb::VaultState::VAULT_STATE_LOCKED,
                        reason.clone(),
                        *can_unlock_interactive,
                    ),
                    bruh_secrets::VaultStatus::Unavailable { reason } => (
                        pb::VaultState::VAULT_STATE_UNAVAILABLE,
                        reason.clone(),
                        false,
                    ),
                };
                pb::VaultStatusInfo {
                    id: v.id.clone(),
                    kind: v.kind.clone(),
                    state: state_enum.into(),
                    reason,
                    can_unlock_interactive,
                    ..Default::default()
                }
            })
            .collect(),
        pending_requests: state
            .pending_requests
            .iter()
            .map(|req| {
                use pb::__buffa::oneof::secret_request_info::Kind as ReqKind;
                let kind = match &req.request {
                    bruh_secrets::SecretRequestKind::Approval(a) => {
                        ReqKind::Approval(Box::new(secret_approval_to_proto(a)))
                    }
                    bruh_secrets::SecretRequestKind::Unlock(u) => {
                        ReqKind::Unlock(Box::new(pb::VaultUnlockInfo {
                            agent: u.agent.clone(),
                            vault: u.vault.clone(),
                            reason: u.reason.clone(),
                            ..Default::default()
                        }))
                    }
                };
                pb::SecretRequestInfo {
                    id: req.id.clone(),
                    created_at_ms: req.created_at_ms,
                    kind: Some(kind),
                    ..Default::default()
                }
            })
            .collect(),
        active_leases: state
            .active_leases
            .iter()
            .map(|l| pb::SecretLeaseInfo {
                id: l.id.clone(),
                agent: l.agent.clone(),
                vault: l.vault.clone(),
                item_id: l.item_id.clone(),
                item_name: l.item_name.clone(),
                target_label: l.target_label.clone(),
                expires_in_secs: l.expires_in_secs,
                fields: l.fields.clone(),
                ..Default::default()
            })
            .collect(),
        default_ttl_secs: state.default_ttl_secs,
        ..Default::default()
    }
}

fn secret_approval_to_proto(a: &bruh_secrets::SecretApprovalInfo) -> pb::SecretApprovalInfo {
    use pb::__buffa::oneof::secret_target_info::Kind as TargetKind;
    let target_kind = match &a.target {
        bruh_secrets::SecretTarget::Browser {
            origin,
            tls_verified,
        } => TargetKind::Browser(Box::new(pb::SecretBrowserTarget {
            origin: origin.clone(),
            tls_verified: *tls_verified,
            ..Default::default()
        })),
        bruh_secrets::SecretTarget::Tool { name, summary } => {
            TargetKind::Tool(Box::new(pb::SecretToolTarget {
                name: name.clone(),
                summary: summary.clone(),
                ..Default::default()
            }))
        }
        bruh_secrets::SecretTarget::Elicitation { server, message } => {
            TargetKind::Elicitation(Box::new(pb::SecretElicitationTarget {
                server: server.clone(),
                message: message.clone(),
                ..Default::default()
            }))
        }
    };
    pb::SecretApprovalInfo {
        agent: a.agent.clone(),
        target: pb::SecretTargetInfo {
            kind: Some(target_kind),
            ..Default::default()
        }
        .into(),
        items: a
            .items
            .iter()
            .map(|item| pb::SecretApprovalItemInfo {
                vault: item.vault.clone(),
                item_id: item.item_id.clone(),
                item_name: item.item_name.clone(),
                item_kind: match item.item_kind {
                    bruh_secrets::ItemKind::Login => pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN,
                    bruh_secrets::ItemKind::Card => pb::SecretItemKind::SECRET_ITEM_KIND_CARD,
                    bruh_secrets::ItemKind::Identity => {
                        pb::SecretItemKind::SECRET_ITEM_KIND_IDENTITY
                    }
                    bruh_secrets::ItemKind::Note => pb::SecretItemKind::SECRET_ITEM_KIND_NOTE,
                    bruh_secrets::ItemKind::Other => pb::SecretItemKind::SECRET_ITEM_KIND_OTHER,
                }
                .into(),
                folder: item.folder.clone(),
                username: item.username.clone(),
                hosts: item.hosts.clone(),
                fields: item.fields.clone(),
                origin_match: match item.origin_match {
                    bruh_secrets::OriginMatch::Matches => {
                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_MATCHES
                    }
                    bruh_secrets::OriginMatch::Mismatch => {
                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_MISMATCH
                    }
                    bruh_secrets::OriginMatch::NoSavedUris => {
                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_NO_SAVED_URIS
                    }
                    bruh_secrets::OriginMatch::InsecureHttp => {
                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_INSECURE_HTTP
                    }
                    bruh_secrets::OriginMatch::ExternalTool => {
                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_EXTERNAL_TOOL
                    }
                }
                .into(),
                warnings: item.warnings.clone(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A browser as the live pane is told about it.
pub fn browser_status_to_proto(status: bruh_browser::live::Status) -> pb::BrowserStatus {
    pb::BrowserStatus {
        agent: status.agent,
        running: status.running,
        headless: status.headless,
        viewport_width: status.viewport.0,
        viewport_height: status.viewport.1,
        tabs: status
            .tabs
            .into_iter()
            .map(|tab| pb::BrowserTab {
                id: tab.id,
                url: tab.url,
                title: tab.title,
                ..Default::default()
            })
            .collect(),
        active_tab: status.active_tab.unwrap_or_default(),
        control: if status.human {
            pb::BrowserControl::BROWSER_CONTROL_HUMAN
        } else {
            pb::BrowserControl::BROWSER_CONTROL_AGENT
        }
        .into(),
        private_mode: status.private_mode,
        recorded_steps: u32::try_from(status.recorded_steps).unwrap_or(u32::MAX),
        webrtc: status.webrtc,
        ..Default::default()
    }
}
