//! Typed Protobuf ↔ core conversions for `bruh.web.v1` (RFC 0028).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use bruh_core::action::{
    Action, Desired, Directory, Outcome, PendingAction, Selection, Settings, Snapshot,
};
use bruh_core::compaction::Outcome as CompactionOutcome;
use bruh_core::inbox::PendingInput;
use bruh_core::item::{Cost, Image, Item, MessageOrigin};
use bruh_core::plugin::{CommandRow, CommandTable, Commands, PluginStatus, PluginStatusState};
use bruh_core::provider::{EffortOptions, ProviderId};
use bruh_core::state::Phase;
use bruh_core::stop::StopOutcome;
use bruh_core::task::{Listing, State as TaskState, Tally};
use bruh_core::tool::{Done, OutputKind};
use bruh_core::{Event, Role};

pub use crate::conversation::entry as item_to_entry;
use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::{
    action_finished_update::Result as ActionResult, action_spec::Kind as ActionKind,
    entry::Kind as EntryKind, pending_input_item::Kind as PendingInputKind,
};

#[cfg(test)]
#[path = "proto_conv_tests.rs"]
mod tests;

pub fn output_kind_from_proto(kind: pb::OutputKind) -> OutputKind {
    match kind {
        pb::OutputKind::OUTPUT_KIND_JSON => OutputKind::Json,
        pb::OutputKind::OUTPUT_KIND_RAW_TEXT => OutputKind::RawText,
        _ => OutputKind::Text,
    }
}

pub fn phase_from_proto(phase: pb::Phase) -> Phase {
    match phase {
        pb::Phase::PHASE_AWAITING_PROVIDER => Phase::AwaitingProvider,
        pb::Phase::PHASE_RUNNING_TOOLS => Phase::RunningTools,
        pb::Phase::PHASE_CHECKING_STOP => Phase::CheckingStop,
        _ => Phase::Idle,
    }
}

pub fn cost_from_proto(cost: Option<&pb::Cost>) -> Cost {
    let Some(cost) = cost else {
        return Cost::default();
    };
    Cost {
        context: cost.context,
        output: cost.output,
        steps: cost.steps,
        fresh_input: cost.fresh_input,
        cached_input: cost.cached_input,
        cache_write: cost.cache_write,
    }
}

/// Restore a live completion or background result with the same annotation fallbacks.
fn tool_result_from_proto(result: &pb::ToolResult) -> Done {
    let mut done = Done::ok(result.output.clone());
    done.output_kind = result
        .output_kind
        .as_known()
        .map_or(OutputKind::Text, output_kind_from_proto);
    done.metadata = result
        .metadata_json
        .as_deref()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    done.presentation = crate::effects::presentation_from_proto(
        result.presentation_json.as_deref(),
        &result.effects,
    );
    done.images = result
        .images
        .iter()
        .map(|img| Image {
            media_type: img.media_type.clone(),
            data: img.data.clone(),
        })
        .collect();
    done.elapsed = result.elapsed_ms.map(Duration::from_millis);
    done.is_error = result.is_error;
    done.synthetic = result.synthetic.map(|kind| match kind.as_known() {
        Some(pb::SyntheticResultKind::NeverRan) => bruh_core::item::Synthetic::NeverRan,
        // Presence marks a repair even if a newer reason is unknown.
        // Never mistake it for an ordinary tool completion.
        _ => bruh_core::item::Synthetic::MayHaveRun,
    });
    done
}

/// Flatten browser cards into display text, not a model prompt or upload manifest.
fn message_display_text(message: &pb::Message) -> String {
    let mut parts = Vec::new();
    if !message.text.is_empty() {
        parts.push(message.text.clone());
    }
    if !message.attachments.is_empty() {
        parts.push(
            message
                .attachments
                .iter()
                .map(|attachment| {
                    format!(
                        "Attachment: {} ({}, {} {})",
                        attachment.name,
                        attachment.media_type,
                        attachment.size,
                        if attachment.size == 1 {
                            "byte"
                        } else {
                            "bytes"
                        }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if let Some(activity) = message.browser_activity.as_option() {
        let mut lines = vec![format!(
            "Browser activity ({}): {} {}",
            activity.agent,
            activity.total,
            if activity.total == 1 { "step" } else { "steps" }
        )];
        lines.extend(activity.steps.iter().map(|step| format!("- {step}")));
        let omitted = (activity.total as usize).saturating_sub(activity.steps.len());
        if omitted > 0 {
            lines.push(format!(
                "- … {omitted} more {}",
                if omitted == 1 { "step" } else { "steps" }
            ));
        }
        parts.push(lines.join("\n"));
    }
    parts.join("\n\n")
}

pub fn entry_to_item(entry: &pb::Entry) -> Option<Item> {
    match entry.kind.as_ref()? {
        EntryKind::Message(msg) => {
            let role = match msg.role.as_known() {
                Some(pb::message::Role::ROLE_ASSISTANT) => Role::Assistant,
                _ => Role::User,
            };
            let origin = match msg.origin.as_known() {
                Some(pb::message::Origin::ORIGIN_RUNTIME) => Some(MessageOrigin::Runtime),
                Some(pb::message::Origin::ORIGIN_COMPACTION) => Some(MessageOrigin::Compaction),
                Some(pb::message::Origin::ORIGIN_AGENT) => Some(MessageOrigin::Agent),
                _ => None,
            };
            Some(Item::Message {
                role,
                text: message_display_text(msg),
                origin,
                opaque: None,
            })
        }
        EntryKind::Reasoning(r) => Some(Item::Reasoning {
            text: r.text.clone(),
            opaque: None,
        }),
        EntryKind::ToolCall(call) => Some(Item::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            args: call.args.clone(),
            opaque: None,
        }),
        EntryKind::ToolResult(result) => {
            let done = tool_result_from_proto(result);
            Some(Item::ToolResult {
                id: result.id.clone(),
                output: done.text,
                output_kind: done.output_kind,
                metadata: done.metadata,
                elapsed: done.elapsed,
                is_error: done.is_error,
                presentation: done.presentation,
                synthetic: done.synthetic,
                images: done.images,
            })
        }
    }
}

pub fn settings_to_proto(settings: &Settings) -> pb::SettingsInfo {
    pb::SettingsInfo {
        provider: crate::provider_identity::to_proto(&settings.provider).into(),
        model: settings.model.clone(),
        effort: settings.effort.clone(),
        ..Default::default()
    }
}

pub fn settings_from_proto(proto: &pb::SettingsInfo) -> Option<Settings> {
    let provider = proto
        .provider
        .as_option()
        .map(crate::provider_identity::from_proto)?;
    Some(Settings {
        provider,
        model: proto.model.clone(),
        effort: proto.effort.clone(),
    })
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

pub fn pending_action_from_proto(proto: &pb::PendingActionInfo) -> Option<PendingAction> {
    Some(PendingAction {
        id: proto.id,
        generation: proto.generation,
        action: action_from_proto(proto.action.as_option()?)?,
        running: proto.running,
    })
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

pub fn inbox_from_proto(proto: &pb::InboxSnapshot) -> (Snapshot, Vec<PendingInput>, bool) {
    let desired = proto.desired.as_option().and_then(|d| {
        Some(Desired {
            settings: settings_from_proto(d.settings.as_option()?)?,
            effort_label: d.effort_label.clone(),
            model_pending: d.model_pending,
            effort_pending: d.effort_pending,
        })
    });
    let snapshot = Snapshot {
        desired,
        generation: proto.generation,
        session_path: (!proto.session_path.is_empty()).then(|| PathBuf::from(&proto.session_path)),
        settings: proto.settings.as_option().and_then(settings_from_proto),
        actions: proto
            .actions
            .iter()
            .filter_map(pending_action_from_proto)
            .collect(),
    };
    let pending = proto
        .pending
        .iter()
        .filter_map(|item| match item.kind.as_ref()? {
            PendingInputKind::Message(msg) => Some(PendingInput::Message(msg.clone())),
            PendingInputKind::Action(act) => {
                Some(PendingInput::Action(pending_action_from_proto(act)?))
            }
        })
        .collect();
    (snapshot, pending, proto.empty)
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

pub fn action_finished_from_proto(proto: &pb::ActionFinishedUpdate) -> Option<Event> {
    let action = pending_action_from_proto(proto.action.as_option()?)?;
    let elapsed = Duration::from_millis(proto.elapsed_ms);
    let result = match proto.result.as_ref()? {
        ActionResult::Error(error) => Err(error.clone()),
        ActionResult::Effort(effort) => Ok(Outcome::Effort {
            settings: settings_from_proto(effort.settings.as_option()?)?,
            options: EffortOptions {
                levels: effort.levels.clone(),
                default: effort.default_effort.clone(),
            },
            changed: effort.changed,
        }),
        ActionResult::Selection(sel) => Ok(Outcome::Selection(Selection {
            settings: settings_from_proto(sel.settings.as_option()?)?,
            options: EffortOptions {
                levels: sel.levels.clone(),
                default: sel.default_effort.clone(),
            },
            window: sel.context_window,
        })),
        ActionResult::Name(name) => Ok(Outcome::Name((!name.is_empty()).then(|| name.clone()))),
        ActionResult::Compact(compact) => Ok(Outcome::Compact(if compact.compacted {
            CompactionOutcome::Compacted {
                before: compact.before as usize,
                after: compact.after as usize,
                introduced: compact
                    .introduced
                    .iter()
                    .filter_map(entry_to_item)
                    .collect(),
            }
        } else {
            CompactionOutcome::NothingToCompact
        })),
        ActionResult::Directory(dir) => Ok(Outcome::Directory(Directory {
            cwd: PathBuf::from(&dir.cwd),
            previous: PathBuf::from(&dir.previous),
            context_files: dir.context_files.iter().map(PathBuf::from).collect(),
        })),
    };
    Some(Event::ActionFinished {
        action,
        result,
        elapsed,
    })
}

pub fn stop_outcome_to_proto(outcome: StopOutcome) -> pb::StopOutcomeKind {
    match outcome {
        StopOutcome::Completed => pb::StopOutcomeKind::Completed,
        StopOutcome::Continued => pb::StopOutcomeKind::Continued,
        StopOutcome::Paused => pb::StopOutcomeKind::Paused,
        StopOutcome::Failed => pb::StopOutcomeKind::Failed,
    }
}

pub fn stop_outcome_from_proto(kind: pb::StopOutcomeKind) -> StopOutcome {
    match kind {
        pb::StopOutcomeKind::Completed => StopOutcome::Completed,
        pb::StopOutcomeKind::Continued => StopOutcome::Continued,
        pb::StopOutcomeKind::Paused => StopOutcome::Paused,
        _ => StopOutcome::Failed,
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

pub fn commands_from_proto(proto: &pb::CommandCatalog) -> (Vec<String>, Vec<PluginStatus>) {
    let statuses = proto
        .statuses
        .iter()
        .map(|s| PluginStatus {
            label: s.label.clone(),
            description: s.description.clone(),
            state: match s.state.as_known() {
                Some(pb::PluginStateKind::Completed) => PluginStatusState::Completed,
                Some(pb::PluginStateKind::Blocked) => PluginStatusState::Blocked,
                Some(pb::PluginStateKind::Paused) => PluginStatusState::Paused,
                Some(pb::PluginStateKind::Failed) => PluginStatusState::Failed,
                _ => PluginStatusState::Working,
            },
        })
        .collect();
    (proto.names.clone(), statuses)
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

pub fn command_table_from_proto(proto: &pb::CommandTableInfo) -> CommandTable {
    CommandTable {
        title: proto.title.clone(),
        subtitle: proto.subtitle.clone(),
        columns: proto.columns.clone(),
        rows: proto
            .rows
            .iter()
            .map(|row| CommandRow {
                id: row.id.clone(),
                cells: row.cells.clone(),
                details: row
                    .details
                    .iter()
                    .map(|d| (d.key.clone(), d.value.clone()))
                    .collect(),
            })
            .collect(),
        notice: proto.notice.clone(),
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

/// A list as [`Listing`]s, with how many older tasks it left out. Clipped
/// arguments are kept as sent: what was cut ends in `…`.
pub fn task_list_from_proto(proto: &pb::TaskList) -> (Vec<Listing>, usize) {
    let tasks = proto
        .tasks
        .iter()
        .map(|task| Listing {
            id: task.id,
            tool: task.tool.clone(),
            args: task.args.clone(),
            state: match task.state.as_known() {
                Some(pb::TaskStateKind::Queued) => TaskState::Queued,
                Some(pb::TaskStateKind::Running) => TaskState::Running,
                Some(pb::TaskStateKind::Finished) => TaskState::Finished,
                Some(pb::TaskStateKind::Cancelled) => TaskState::Cancelled,
                _ => TaskState::Failed,
            },
            elapsed: Duration::from_millis(task.elapsed_ms),
            ready: task.ready,
        })
        .collect();
    (tasks, usize::try_from(proto.omitted).unwrap_or(usize::MAX))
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
            output: done.text.clone(),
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

pub fn task_update_from_proto(proto: &pb::TaskUpdate) -> (Event, Tally, Option<(u64, Duration)>) {
    let state = match proto.state.as_known() {
        Some(pb::TaskStateKind::Queued) => TaskState::Queued,
        Some(pb::TaskStateKind::Running) => TaskState::Running,
        Some(pb::TaskStateKind::Finished) => TaskState::Finished,
        Some(pb::TaskStateKind::Cancelled) => TaskState::Cancelled,
        _ => TaskState::Failed,
    };
    let elapsed = proto
        .elapsed_ms
        .or_else(|| {
            proto
                .result
                .as_option()
                .and_then(|result| result.elapsed_ms)
        })
        .map(Duration::from_millis);
    let result = proto
        .result
        .as_option()
        .map(|result| {
            let mut done = tool_result_from_proto(result);
            done.elapsed = done.elapsed.or(elapsed);
            Box::new(done)
        })
        .or_else(|| {
            // Older senders carry only result presence and presentation.
            proto.has_result.then(|| {
                let mut done = Done::default();
                done.is_error = proto.is_error;
                done.elapsed = elapsed;
                done.presentation = proto
                    .presentation_json
                    .as_deref()
                    .and_then(|json| serde_json::from_str(json).ok());
                Box::new(done)
            })
        });
    let event = Event::Task {
        id: proto.id,
        tool: proto.tool.clone(),
        state,
        result,
    };
    let tally = tally_from_proto(proto.tally.as_option());
    let recorded_elapsed = elapsed.map(|d| (proto.id, d));
    (event, tally, recorded_elapsed)
}

pub fn delivery_from_proto(proto: &pb::Delivery) -> bruh_core::delivery::Snapshot {
    use bruh_core::delivery::{Input, State, Wait, WaitKind};
    bruh_core::delivery::Snapshot {
        owner: proto.owner.clone(),
        generation: proto.generation,
        revision: proto.revision,
        inputs: proto
            .inputs
            .iter()
            .map(|input| Input {
                id: input.id,
                generation: input.generation,
                origin: match input.origin.as_known() {
                    Some(pb::message::Origin::ORIGIN_RUNTIME) => Some(MessageOrigin::Runtime),
                    Some(pb::message::Origin::ORIGIN_COMPACTION) => Some(MessageOrigin::Compaction),
                    Some(pb::message::Origin::ORIGIN_AGENT) => Some(MessageOrigin::Agent),
                    _ => None,
                },
                preview: input.preview.clone(),
                operation_id: input.operation_id,
                state: match input.state.as_known() {
                    Some(pb::delivery_input::State::STATE_ACCEPTED) => State::Accepted,
                    Some(pb::delivery_input::State::STATE_SUBMITTED) => State::Submitted,
                    Some(pb::delivery_input::State::STATE_DISCARDED) => State::Discarded,
                    _ => State::Queued,
                },
                record: input.record,
                request: input.request,
                reason: input.reason.clone(),
                blocked_by_action: input.blocked_by_action,
            })
            .collect(),
        waits: proto
            .waits
            .iter()
            .map(|wait| Wait {
                id: wait.id,
                kind: match wait.kind.as_known() {
                    Some(pb::delivery_wait::Kind::KIND_PROVIDER) => WaitKind::Provider,
                    Some(pb::delivery_wait::Kind::KIND_TOOL) => WaitKind::Tool,
                    Some(pb::delivery_wait::Kind::KIND_OBSERVER) => WaitKind::Observer,
                    _ => WaitKind::Preparing,
                },
                name: wait.name.clone(),
                call_id: wait.call_id.clone(),
                operation_id: wait.operation_id,
                request: wait.request,
            })
            .collect(),
    }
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

pub fn live_step_from_proto(step: &pb::AgentLiveStep) -> Option<bruh_agents::LiveStep> {
    use pb::agent_live_step::Kind;
    match step.kind.as_known()? {
        Kind::KIND_UNSPECIFIED => None,
        Kind::KIND_AWAITING_PROVIDER => Some(bruh_agents::LiveStep::AwaitingProvider),
        Kind::KIND_RETRY => {
            let retry = step.retry.as_option()?;
            Some(bruh_agents::LiveStep::Retry {
                attempt: retry.attempt,
                max_retries: retry.max_retries,
                delay: Duration::from_millis(retry.delay_ms),
                error: retry.error.clone(),
            })
        }
        Kind::KIND_REASONING => Some(bruh_agents::LiveStep::Reasoning {
            bytes: step.stream_bytes as usize,
        }),
        Kind::KIND_RESPONDING => Some(bruh_agents::LiveStep::Responding {
            bytes: step.stream_bytes as usize,
        }),
        Kind::KIND_RUNNING_TOOLS => Some(bruh_agents::LiveStep::RunningTools {
            total: step.running_tools as usize,
        }),
        Kind::KIND_PROGRESS => {
            let progress = step.progress.as_option()?;
            Some(bruh_agents::LiveStep::Progress {
                purpose: progress.purpose.clone(),
                completed: progress.completed as usize,
                total: progress.total as usize,
            })
        }
        Kind::KIND_CHECKING_STOP => Some(bruh_agents::LiveStep::CheckingStop),
    }
}

pub fn agent_entry_from_proto(status: &pb::AgentStatus) -> bruh_agents::Entry {
    let now = Instant::now();
    let state = match status.state.as_known() {
        Some(pb::AgentState::AGENT_STATE_RUNNING) => bruh_agents::State::Running,
        Some(pb::AgentState::AGENT_STATE_PAUSED) => {
            bruh_agents::State::Paused(status.paused_reason.clone())
        }
        _ => bruh_agents::State::Idle,
    };
    let provider = status.provider.as_option().map_or_else(
        || ProviderId::default_instance("anthropic"),
        crate::provider_identity::from_proto,
    );
    let activity = status
        .activity
        .as_option()
        .filter(|call| !call.tool.is_empty())
        .map(|call| (call.tool.clone(), call.args.clone()));
    let step = status
        .live_step
        .as_option()
        .and_then(live_step_from_proto)
        .or_else(|| {
            (state == bruh_agents::State::Running).then(|| match status.phase.as_known() {
                Some(pb::Phase::PHASE_RUNNING_TOOLS) => bruh_agents::LiveStep::RunningTools {
                    total: usize::from(activity.is_some()),
                },
                Some(pb::Phase::PHASE_CHECKING_STOP) => bruh_agents::LiveStep::CheckingStop,
                _ => bruh_agents::LiveStep::AwaitingProvider,
            })
        })
        .map(|live| {
            let since = status
                .step_elapsed_ms
                .map(|ms| now.checked_sub(Duration::from_millis(ms)).unwrap_or(now))
                .unwrap_or(now);
            (live, since)
        });
    let turn = status.turn_elapsed_ms.map(|ms| {
        let elapsed = Duration::from_millis(ms);
        (
            now.checked_sub(elapsed).unwrap_or(now),
            status.turn_calls.unwrap_or(0) as usize,
        )
    });
    bruh_agents::Entry {
        name: status.name.clone(),
        parent: status.parent.clone(),
        depth: status.depth as usize,
        state,
        provider,
        model: status.model.clone(),
        effort: (!status.effort.is_empty()).then(|| status.effort.clone()),
        cwd: PathBuf::from(&status.cwd),
        computer: status.computer.clone().filter(|s| !s.is_empty()),
        tools: (!status.tools.is_empty()).then(|| status.tools.clone()),
        activity,
        step,
        turn,
        bg_tasks: status.bg_tasks.unwrap_or(0) as usize,
        last_error: (!status.last_error.is_empty()).then(|| status.last_error.clone()),
        last_reply: status.last_reply.clone().filter(|s| !s.is_empty()),
        turns: status.turns.unwrap_or(0),
        cost: cost_from_proto(status.cost.as_option()),
        waiting: status.answering.clone(),
        held: status
            .held_task
            .clone()
            .filter(|task| !task.is_empty())
            .map(|task| bruh_agents::Held {
                task,
                requests: status.held_requests.clone(),
            }),
        colour: status.colour.unwrap_or(0) as usize,
        journal: status
            .journal
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from),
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

pub fn deleted_agent_from_proto(proto: &pb::DeletedAgent) -> bruh_agents::Spec {
    bruh_agents::Spec {
        name: proto.name.clone(),
        parent: proto.parent.clone(),
        provider: proto.provider.as_option().map_or_else(
            || ProviderId::default_instance("anthropic"),
            crate::provider_identity::from_proto,
        ),
        model: proto.model.clone(),
        effort: (!proto.effort.is_empty()).then(|| proto.effort.clone()),
        cwd: PathBuf::from(&proto.cwd),
        computer: (!proto.computer.is_empty()).then(|| proto.computer.clone()),
        tools: (!proto.tools.is_empty()).then(|| proto.tools.clone()),
        plugin_tools: None,
        journal: (!proto.journal.is_empty()).then(|| PathBuf::from(&proto.journal)),
        deleted: true,
        created: proto.created,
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

pub fn secret_state_from_proto(proto: &pb::SecretState) -> bruh_secrets::SecretState {
    use pb::__buffa::oneof::{
        secret_request_info::Kind as ReqKind, secret_target_info::Kind as TargetKind,
    };
    bruh_secrets::SecretState {
        vaults: proto
            .vaults
            .iter()
            .map(|v| {
                let status = match v.state.as_known() {
                    Some(pb::VaultState::VAULT_STATE_UNLOCKED) => {
                        bruh_secrets::VaultStatus::Unlocked
                    }
                    Some(pb::VaultState::VAULT_STATE_LOCKED) => bruh_secrets::VaultStatus::Locked {
                        reason: v.reason.clone(),
                        can_unlock_interactive: v.can_unlock_interactive,
                    },
                    _ => bruh_secrets::VaultStatus::Unavailable {
                        reason: v.reason.clone(),
                    },
                };
                bruh_secrets::VaultStatusInfo {
                    id: v.id.clone(),
                    kind: v.kind.clone(),
                    status,
                    second_factor: None,
                }
            })
            .collect(),
        pending_requests: proto
            .pending_requests
            .iter()
            .filter_map(|req| {
                let request = match req.kind.as_ref()? {
                    ReqKind::Approval(a) => {
                        let target = match a.target.as_option().and_then(|t| t.kind.as_ref()) {
                            Some(TargetKind::Browser(b)) => bruh_secrets::SecretTarget::Browser {
                                origin: b.origin.clone(),
                                tls_verified: b.tls_verified,
                            },
                            Some(TargetKind::Tool(t)) => bruh_secrets::SecretTarget::Tool {
                                name: t.name.clone(),
                                summary: t.summary.clone(),
                            },
                            Some(TargetKind::Elicitation(e)) => {
                                bruh_secrets::SecretTarget::Elicitation {
                                    server: e.server.clone(),
                                    message: e.message.clone(),
                                }
                            }
                            None => bruh_secrets::SecretTarget::Tool {
                                name: String::new(),
                                summary: String::new(),
                            },
                        };
                        let items = a
                            .items
                            .iter()
                            .map(|item| bruh_secrets::SecretApprovalItemInfo {
                                vault: item.vault.clone(),
                                item_id: item.item_id.clone(),
                                item_name: item.item_name.clone(),
                                item_kind: match item.item_kind.as_known() {
                                    Some(pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN) => {
                                        bruh_secrets::ItemKind::Login
                                    }
                                    Some(pb::SecretItemKind::SECRET_ITEM_KIND_CARD) => {
                                        bruh_secrets::ItemKind::Card
                                    }
                                    Some(pb::SecretItemKind::SECRET_ITEM_KIND_IDENTITY) => {
                                        bruh_secrets::ItemKind::Identity
                                    }
                                    Some(pb::SecretItemKind::SECRET_ITEM_KIND_NOTE) => {
                                        bruh_secrets::ItemKind::Note
                                    }
                                    _ => bruh_secrets::ItemKind::Other,
                                },
                                folder: item.folder.clone(),
                                username: item.username.clone(),
                                hosts: item.hosts.clone(),
                                fields: item.fields.clone(),
                                origin_match: match item.origin_match.as_known() {
                                    Some(pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_MATCHES) => {
                                        bruh_secrets::OriginMatch::Matches
                                    }
                                    Some(pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_MISMATCH) => {
                                        bruh_secrets::OriginMatch::Mismatch
                                    }
                                    Some(
                                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_NO_SAVED_URIS,
                                    ) => bruh_secrets::OriginMatch::NoSavedUris,
                                    Some(
                                        pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_INSECURE_HTTP,
                                    ) => bruh_secrets::OriginMatch::InsecureHttp,
                                    _ => bruh_secrets::OriginMatch::ExternalTool,
                                },
                                warnings: item.warnings.clone(),
                            })
                            .collect();
                        bruh_secrets::SecretRequestKind::Approval(
                            bruh_secrets::SecretApprovalInfo {
                                agent: a.agent.clone(),
                                target,
                                items,
                            },
                        )
                    }
                    ReqKind::Unlock(u) => {
                        bruh_secrets::SecretRequestKind::Unlock(bruh_secrets::VaultUnlockInfo {
                            agent: u.agent.clone(),
                            vault: u.vault.clone(),
                            reason: u.reason.clone(),
                        })
                    }
                };
                Some(bruh_secrets::SecretRequestInfo {
                    id: req.id.clone(),
                    created_at_ms: req.created_at_ms,
                    request,
                })
            })
            .collect(),
        active_leases: proto
            .active_leases
            .iter()
            .map(|l| bruh_secrets::SecretLeaseInfo {
                id: l.id.clone(),
                agent: l.agent.clone(),
                vault: l.vault.clone(),
                item_id: l.item_id.clone(),
                item_name: l.item_name.clone(),
                target_label: l.target_label.clone(),
                fields: l.fields.clone(),
                expires_in_secs: l.expires_in_secs,
            })
            .collect(),
        default_ttl_secs: proto.default_ttl_secs,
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

/// A browser as an attached terminal is told about it. Only the human
/// holds control when the list says so; an unknown control is the agent's.
pub fn browser_status_from_proto(status: &pb::BrowserStatus) -> bruh_browser::live::Status {
    bruh_browser::live::Status {
        agent: status.agent.clone(),
        running: status.running,
        headless: status.headless,
        viewport: (status.viewport_width, status.viewport_height),
        tabs: status
            .tabs
            .iter()
            .map(|tab| bruh_browser::live::Tab {
                id: tab.id.clone(),
                url: tab.url.clone(),
                title: tab.title.clone(),
            })
            .collect(),
        active_tab: (!status.active_tab.is_empty()).then(|| status.active_tab.clone()),
        human: status.control.as_known() == Some(pb::BrowserControl::BROWSER_CONTROL_HUMAN),
        private_mode: status.private_mode,
        recorded_steps: status.recorded_steps as usize,
        webrtc: status.webrtc,
    }
}

/// A viewer's input as it goes over the wire: the inverse of the server's
/// checked reading (`rpc::browser_input`).
pub fn browser_input_to_proto(input: &bruh_browser::live::Input) -> pb::BrowserInputEvent {
    use bruh_browser::live::{Input, Pointer};
    use pb::__buffa::oneof::browser_input_event::Kind;
    let kind = match input {
        Input::Pointer { kind, x, y, button } => Kind::Pointer(Box::new(pb::BrowserPointer {
            r#type: match kind {
                Pointer::Move => pb::browser_pointer::Type::TYPE_MOVE,
                Pointer::Down => pb::browser_pointer::Type::TYPE_DOWN,
                Pointer::Up => pb::browser_pointer::Type::TYPE_UP,
            }
            .into(),
            x: *x,
            y: *y,
            button: u32::from(*button),
            ..Default::default()
        })),
        Input::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => Kind::Wheel(Box::new(pb::BrowserWheel {
            x: *x,
            y: *y,
            delta_x: *delta_x,
            delta_y: *delta_y,
            ..Default::default()
        })),
        Input::Key { down, key } => Kind::Key(Box::new(pb::BrowserKey {
            r#type: if *down {
                pb::browser_key::Type::TYPE_DOWN
            } else {
                pb::browser_key::Type::TYPE_UP
            }
            .into(),
            key: key.clone(),
            ..Default::default()
        })),
        Input::Text(text) => Kind::Text(text.clone()),
        Input::Navigate(url) => Kind::Navigate(url.clone()),
        Input::Back => Kind::History(pb::BrowserHistory::BROWSER_HISTORY_BACK.into()),
        Input::Forward => Kind::History(pb::BrowserHistory::BROWSER_HISTORY_FORWARD.into()),
        Input::Reload => Kind::History(pb::BrowserHistory::BROWSER_HISTORY_RELOAD.into()),
        Input::SelectTab(tab) => Kind::SelectTab(tab.clone()),
        // A blank new tab is one with no URL; the server reads it so.
        Input::NewTab(url) => Kind::NewTab(Box::new(pb::BrowserNewTab {
            url: url.clone().unwrap_or_default(),
            ..Default::default()
        })),
        Input::CloseTab(tab) => Kind::CloseTab(tab.clone()),
    };
    pb::BrowserInputEvent {
        kind: Some(kind),
        ..Default::default()
    }
}
