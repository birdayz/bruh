//! What goes on beside the conversation shown, in rows both renderers put
//! between it and the prompt: agents at work, and what waits in the queue.

use bruh_core::provider::ProviderId;
use bruh_proto::pb;
use ratatui::text::Line;

use crate::AgentPalette;
use crate::agents::{self, Entry};
use crate::command::Places;
use crate::link::{self, ActionKind, PendingKind};
use crate::view;

/// Agents shown working at once, before a count.
const AGENTS_MAX: usize = 3;
/// Queued messages shown at once, before a count.
const QUEUE_MAX: usize = 3;

/// One row for each running agent, in at most `room` rows.
pub fn agents(
    entries: &[Entry],
    frame: usize,
    places: &Places,
    width: usize,
    room: usize,
) -> Vec<Line<'static>> {
    let mut rows = agents::strip(entries, frame, places, width);
    let (total, room) = (rows.len(), room.min(AGENTS_MAX));
    if total > room {
        let Some(shown) = room.checked_sub(1) else {
            return Vec::new();
        };
        rows.truncate(shown);
        rows.push(view::note(&format!(
            "  … {} more agents running · Ctrl-T",
            total - shown
        )));
    }
    rows
}

/// What waits for the running turn, in at most `room` rows.
pub fn queue(
    pending: Vec<pb::PendingInputItem>,
    palette: &AgentPalette,
    width: usize,
    room: usize,
) -> Vec<Line<'static>> {
    let queued: Vec<String> = pending
        .into_iter()
        .filter_map(|item| match item.kind? {
            PendingKind::Message(text) => Some(text),
            PendingKind::Action(pending) => action(&pending),
        })
        .collect();
    let want = queued.len().min(QUEUE_MAX);
    // A row saying how many did not fit costs one of the rows they would
    // have taken, so it never asks for more than it saves.
    let block = if queued.len() > want { want + 1 } else { want };
    let block = block.min(room);
    if block == 0 {
        return Vec::new();
    }
    let shown = if block < queued.len() {
        block - 1
    } else {
        block
    };
    let mut rows: Vec<Line<'static>> = queued
        .iter()
        .take(shown)
        .map(|message| match agents::header(message) {
            // Another agent's message waiting for the next step: who sent it,
            // in their colour, and what it says.
            Some(header) => view::queued_from(
                header.from,
                header.request,
                header.reply,
                header.body,
                width,
                palette,
            ),
            None => view::queued(message, width),
        })
        .collect();
    if shown < queued.len() {
        rows.push(view::queued_more(queued.len() - shown));
    }
    rows
}

fn action(pending: &pb::PendingActionInfo) -> Option<String> {
    use crate::display_path;
    use std::path::Path;
    let label = match pending.action.as_option()?.kind.as_ref()? {
        ActionKind::Compact(_) if pending.running => {
            return Some("compacting… (Esc to cancel)".into());
        }
        ActionKind::Compact(_) => "compact".into(),
        ActionKind::Effort(level) if !level.is_empty() => format!("effort {level}"),
        ActionKind::Effort(_) => "show effort".into(),
        ActionKind::CycleEffort(_) => "cycle effort".into(),
        ActionKind::Name(name) if !name.is_empty() => format!("name {name}"),
        ActionKind::Name(_) => "clear name".into(),
        ActionKind::GenerateName(_) if pending.running => {
            return Some("naming session… (Esc to cancel)".into());
        }
        ActionKind::GenerateName(_) => "name session".into(),
        ActionKind::InspectName(_) => "show name".into(),
        ActionKind::Select(select) => {
            let id = select.provider.as_option()?;
            format!(
                "model {}/{} · effort {}",
                link::provider_id(id).label(),
                select.model,
                select.effort.as_deref().unwrap_or("default")
            )
        }
        ActionKind::Resume(path) => format!("resume {}", display_path(Path::new(path))),
        ActionKind::ChangeDirectory(path) => format!("cd {}", display_path(Path::new(path))),
    };
    Some(format!(
        "{label} ({})",
        if pending.running { "running" } else { "queued" }
    ))
}

/// The status bar names the settings asked for, not yet in use as pending.
pub fn desired(
    snapshot: &pb::InboxSnapshot,
    provider: &mut ProviderId,
    model: &mut String,
    effort: &mut String,
    window: &mut Option<u64>,
) {
    let Some(desired) = snapshot.desired.as_option() else {
        return;
    };
    let Some(settings) = desired.settings.as_option() else {
        return;
    };
    let Some(id) = settings.provider.as_option() else {
        return;
    };
    let wanted = link::provider_id(id);
    if *provider != wanted || *model != settings.model {
        // The old model's capacity does not describe the desired model.
        *window = None;
    }
    *provider = wanted;
    *model = settings.model.clone();
    *effort = desired
        .effort_label
        .clone()
        .unwrap_or_else(|| "effort selection".into());
    if desired.model_pending {
        model.push_str(" (pending)");
    }
    if desired.effort_pending {
        effort.push_str(" (pending)");
    }
}
