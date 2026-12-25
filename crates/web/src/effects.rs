//! A tool result's effects on the wire: what the call did beyond its text
//! (commits, pushes, test runs, schedule changes, skill loads, messages sent,
//! and what a script's calls amounted to),
//! each a message of
//! `proto/bruh/web/v1/effects.proto`
//! packed in a `google.protobuf.Any`.
//!
//! Core keeps them inside its `ToolPresentation` (and journals them there);
//! here they leave it for `ToolResult.effects` and the presentation JSON that
//! goes beside them no longer repeats them. Frontends read them as the
//! protocol carries them; nothing here converts them back.

use bruh_core::tool::{
    ActivityKind, Commit, CommitFile, CommitFileStatus, ExploreItem, MessageKind, MessageOutcome,
    MessageSent, MessageTarget, Push, ScheduleAction, ScheduleChange, ScheduleField, ScheduleState,
    ScheduleTarget, ScheduleTiming, ScriptActivity, SkillLoad, TestCounts, TestReport, TestRunner,
    TestUnit, ToolPresentation,
};
use buffa::{Message, MessageName};
use buffa_types::google::protobuf::Any;
use buffa_types::google::protobuf::Timestamp;

use crate::proto::bruh::web::v1 as pb;

#[cfg(test)]
#[path = "effects_tests.rs"]
mod tests;
use pb::commit_file::Status;
use pb::test_report::{Runner, Unit};

/// Install the registry proto3 JSON needs to write and read an `Any`: every
/// message of this package and the well-known types. Idempotent, and run only
/// by [`presentation_to_proto`], so no effect exists in a process that could
/// not write it as JSON (and no test can install it any other way).
fn install_type_registry() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let mut registry = buffa::type_registry::TypeRegistry::new();
        pb::register_types(&mut registry);
        buffa_types::register_wkt_types(&mut registry);
        buffa::type_registry::set_type_registry(registry);
    });
}

/// `presentation` for the wire: its JSON without the effects, and the effects.
pub fn presentation_to_proto(
    presentation: Option<&ToolPresentation>,
) -> (Option<String>, Vec<Any>) {
    install_type_registry();
    let Some(presentation) = presentation else {
        return (None, Vec::new());
    };
    let mut rest = presentation.clone();
    let (schedules, skills, messages, activity) = match &mut rest {
        ToolPresentation::CodeExecution(execution) => (
            std::mem::take(&mut execution.schedules),
            std::mem::take(&mut execution.skills),
            std::mem::take(&mut execution.messages),
            execution.activity.take(),
        ),
        ToolPresentation::Skills(skills) => (
            Vec::new(),
            std::mem::take(&mut skills.loads),
            Vec::new(),
            None,
        ),
        _ => (Vec::new(), Vec::new(), Vec::new(), None),
    };
    let (commits, pushes, tests) = match &mut rest {
        ToolPresentation::Diff(_) | ToolPresentation::Skills(_) => {
            (Vec::new(), Vec::new(), Vec::new())
        }
        ToolPresentation::Command(command) => (
            std::mem::take(&mut command.commits),
            std::mem::take(&mut command.pushes),
            command.tests.take().map(|t| vec![*t]).unwrap_or_default(),
        ),
        ToolPresentation::CodeExecution(execution) => (
            std::mem::take(&mut execution.commits),
            std::mem::take(&mut execution.pushes),
            std::mem::take(&mut execution.tests),
        ),
    };
    let mut effects = Vec::with_capacity(commits.len() + pushes.len() + tests.len());
    effects.extend(commits.iter().map(|c| pack(&commit_to_proto(c))));
    effects.extend(pushes.iter().map(|p| pack(&push_to_proto(p))));
    effects.extend(tests.iter().map(|t| pack(&test_report_to_proto(t))));
    effects.extend(schedules.iter().map(|s| pack(&schedule_to_proto(s))));
    effects.extend(skills.iter().map(|s| pack(&skill_to_proto(s))));
    effects.extend(messages.iter().map(|m| pack(&message_to_proto(m))));
    effects.extend(activity.iter().map(|a| pack(&activity_to_proto(a))));
    (serde_json::to_string(&rest).ok(), effects)
}

fn pack<M: Message + MessageName>(message: &M) -> Any {
    Any::pack(message, M::TYPE_URL)
}

/// Milliseconds on the wire, saturating (at 49 days).
fn millis(ms: u64) -> u32 {
    u32::try_from(ms).unwrap_or(u32::MAX)
}

/// A count on the wire: 32 bits, so a browser reads it as a number.
fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

pub fn commit_to_proto(commit: &Commit) -> pb::Commit {
    pb::Commit {
        hash: commit.hash.clone(),
        branch: commit.branch.clone(),
        subject: commit.subject.clone(),
        body: commit.body.clone(),
        author: commit.author.clone(),
        email: commit.email.clone(),
        date: commit.date.clone(),
        files: commit.files.iter().map(commit_file_to_proto).collect(),
        files_omitted: count(commit.files_omitted),
        added: count(commit.added),
        removed: count(commit.removed),
        ..Default::default()
    }
}

fn commit_file_to_proto(file: &CommitFile) -> pb::CommitFile {
    pb::CommitFile {
        path: file.path.clone(),
        status: match file.status {
            CommitFileStatus::Added => Status::Added,
            CommitFileStatus::Modified => Status::Modified,
            CommitFileStatus::Deleted => Status::Deleted,
            CommitFileStatus::Renamed => Status::Renamed,
            CommitFileStatus::Copied => Status::Copied,
        }
        .into(),
        from: file.from.clone(),
        added: file.added.map(count),
        removed: file.removed.map(count),
        ..Default::default()
    }
}

pub fn push_to_proto(push: &Push) -> pb::Push {
    pb::Push {
        remote: push.remote.clone(),
        branch: push.branch.clone(),
        from: push.from.clone(),
        to: push.to.clone(),
        commits: push.commits.clone(),
        commits_omitted: count(push.commits_omitted),
        ..Default::default()
    }
}

fn counts_to_proto(counts: &TestCounts) -> pb::TestCounts {
    pb::TestCounts {
        passed: count(counts.passed),
        failed: count(counts.failed),
        skipped: count(counts.skipped),
        ..Default::default()
    }
}

pub fn test_report_to_proto(report: &TestReport) -> pb::TestReport {
    pb::TestReport {
        runner: match report.runner {
            TestRunner::Cargo => Runner::Cargo,
            TestRunner::Nextest => Runner::Nextest,
            TestRunner::Go => Runner::Go,
            TestRunner::Pytest => Runner::Pytest,
            TestRunner::Jest => Runner::Jest,
            TestRunner::Vitest => Runner::Vitest,
            TestRunner::Bazel => Runner::Bazel,
        }
        .into(),
        unit: match report.unit {
            TestUnit::Tests => Unit::Tests,
            TestUnit::Packages => Unit::Packages,
            TestUnit::Targets => Unit::Targets,
        }
        .into(),
        passed: count(report.passed),
        failed: count(report.failed),
        skipped: count(report.skipped),
        duration_ms: report.duration_ms.map(millis),
        suites: report
            .suites
            .iter()
            .map(|suite| pb::TestSuite {
                name: suite.name.clone(),
                failed: suite.failed,
                counts: suite.counts.as_ref().map(counts_to_proto).into(),
                duration_ms: suite.duration_ms.map(millis),
                ..Default::default()
            })
            .collect(),
        suites_omitted: count(report.suites_omitted),
        failures: report
            .failures
            .iter()
            .map(|failure| pb::TestFailure {
                name: failure.name.clone(),
                suite: failure.suite.clone(),
                message: failure.message.clone(),
                ..Default::default()
            })
            .collect(),
        failures_omitted: count(report.failures_omitted),
        filtered: count(report.filtered),
        ..Default::default()
    }
}

/// A time a protobuf Timestamp can hold (years 1 to 9999); none otherwise,
/// so a time out of that range costs its own card a field, not the response.
fn timestamp(ms: i64) -> Option<Timestamp> {
    const EARLIEST: i64 = -62_135_596_800_000;
    const LATEST: i64 = 253_402_300_799_999;
    (EARLIEST..=LATEST).contains(&ms).then(|| Timestamp {
        seconds: ms.div_euclid(1000),
        nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
        ..Default::default()
    })
}

fn cron_to_proto(cron: &str, timezone: &str) -> Box<pb::schedule::Cron> {
    Box::new(pb::schedule::Cron {
        expression: cron.to_owned(),
        timezone: timezone.to_owned(),
        ..Default::default()
    })
}

fn target_to_proto(target: &ScheduleTarget) -> pb::schedule::Target {
    use pb::schedule::target::Kind;
    let (kind, session_id) = match target {
        ScheduleTarget::New => (Kind::New, String::new()),
        ScheduleTarget::This => (Kind::This, String::new()),
        ScheduleTarget::Session(id) => (Kind::Session, id.clone()),
    };
    pb::schedule::Target {
        kind: kind.into(),
        session_id,
        ..Default::default()
    }
}

pub fn schedule_to_proto(change: &ScheduleChange) -> pb::Schedule {
    use pb::__buffa::oneof::schedule::{Timing, previous::Timing as Was};
    use pb::schedule::{Action, Field, State};
    pb::Schedule {
        action: match change.action {
            ScheduleAction::Created => Action::Created,
            ScheduleAction::Updated => Action::Updated,
            ScheduleAction::Paused => Action::Paused,
            ScheduleAction::Resumed => Action::Resumed,
            ScheduleAction::Deleted => Action::Deleted,
        }
        .into(),
        id: change.id.clone(),
        name: change.name.clone(),
        timing: Some(match &change.timing {
            ScheduleTiming::At(at) => Timing::At(at.clone()),
            ScheduleTiming::Cron { cron, timezone } => Timing::Cron(cron_to_proto(cron, timezone)),
        }),
        target: target_to_proto(&change.target).into(),
        message: change.message.clone(),
        state: match change.state {
            ScheduleState::Active => State::Active,
            ScheduleState::Paused => State::Paused,
            ScheduleState::Finished => State::Finished,
        }
        .into(),
        next_at: change.next_at.and_then(timestamp).into(),
        upcoming: change
            .upcoming
            .iter()
            .copied()
            .filter_map(timestamp)
            .collect(),
        changed: change
            .changed
            .iter()
            .map(|field| {
                match field {
                    ScheduleField::Name => Field::Name,
                    ScheduleField::Message => Field::Message,
                    ScheduleField::Timing => Field::Timing,
                    ScheduleField::Target => Field::Target,
                }
                .into()
            })
            .collect(),
        previous: change
            .previous
            .as_deref()
            .map(|was| pb::schedule::Previous {
                name: was.name.clone(),
                timing: Some(match &was.timing {
                    ScheduleTiming::At(at) => Was::At(at.clone()),
                    ScheduleTiming::Cron { cron, timezone } => {
                        Was::Cron(cron_to_proto(cron, timezone))
                    }
                }),
                target: target_to_proto(&was.target).into(),
                message: was.message.clone(),
                ..Default::default()
            })
            .into(),
        ..Default::default()
    }
}

pub fn skill_to_proto(load: &SkillLoad) -> pb::SkillLoad {
    pb::SkillLoad {
        id: load.id.clone(),
        name: load.name.clone(),
        description: load.description.clone(),
        directory: load.directory.clone(),
        revision: load.revision.clone(),
        size: count(load.bytes),
        instructions: load.instructions.clone(),
        ..Default::default()
    }
}

pub fn message_to_proto(message: &MessageSent) -> pb::MessageSent {
    use pb::__buffa::oneof::message_sent::{Outcome, To};
    use pb::message_sent::Kind;
    let (outcome, answer_size) = match &message.outcome {
        None => (None, 0),
        Some(MessageOutcome::Answer { text, bytes }) => {
            (Some(Outcome::Answer(text.clone())), count(*bytes))
        }
        Some(MessageOutcome::Failure(reason)) => (Some(Outcome::Failure(reason.clone())), 0),
    };
    pb::MessageSent {
        to: Some(match &message.to {
            MessageTarget::Agent(name) => To::Agent(name.clone()),
            MessageTarget::Session { id, title } => pb::message_sent::Session {
                id: id.clone(),
                title: title.clone(),
                ..Default::default()
            }
            .into(),
        }),
        kind: match message.kind {
            MessageKind::Request => Kind::KIND_REQUEST,
            MessageKind::Note => Kind::KIND_NOTE,
        }
        .into(),
        request: message.request.clone(),
        body: message.body.clone(),
        size: count(message.bytes),
        awaited: message.awaited,
        outcome,
        answer_size,
        ..Default::default()
    }
}

fn kind_to_proto(kind: ActivityKind) -> pb::activity_group::Kind {
    use pb::activity_group::Kind;
    match kind {
        ActivityKind::Explore => Kind::KIND_EXPLORE,
        ActivityKind::Edit => Kind::KIND_EDIT,
        ActivityKind::Command => Kind::KIND_COMMAND,
        ActivityKind::Test => Kind::KIND_TEST,
        ActivityKind::Commit => Kind::KIND_COMMIT,
        ActivityKind::Push => Kind::KIND_PUSH,
        ActivityKind::Merge => Kind::KIND_MERGE,
        ActivityKind::Message => Kind::KIND_MESSAGE,
        ActivityKind::Spawn => Kind::KIND_SPAWN,
        ActivityKind::Skill => Kind::KIND_SKILL,
        ActivityKind::Schedule => Kind::KIND_SCHEDULE,
        ActivityKind::Browser => Kind::KIND_BROWSER,
        ActivityKind::Tool => Kind::KIND_TOOL,
    }
}

/// None for a kind this side does not know.
pub(crate) fn kind_from_proto(kind: pb::activity_group::Kind) -> Option<ActivityKind> {
    use pb::activity_group::Kind;
    Some(match kind {
        Kind::KIND_EXPLORE => ActivityKind::Explore,
        Kind::KIND_EDIT => ActivityKind::Edit,
        Kind::KIND_COMMAND => ActivityKind::Command,
        Kind::KIND_TEST => ActivityKind::Test,
        Kind::KIND_COMMIT => ActivityKind::Commit,
        Kind::KIND_PUSH => ActivityKind::Push,
        Kind::KIND_MERGE => ActivityKind::Merge,
        Kind::KIND_MESSAGE => ActivityKind::Message,
        Kind::KIND_SPAWN => ActivityKind::Spawn,
        Kind::KIND_SKILL => ActivityKind::Skill,
        Kind::KIND_SCHEDULE => ActivityKind::Schedule,
        Kind::KIND_BROWSER => ActivityKind::Browser,
        Kind::KIND_TOOL => ActivityKind::Tool,
        Kind::KIND_UNSPECIFIED => return None,
    })
}

fn explore_to_proto(item: &ExploreItem) -> pb::ExploreAction {
    use bruh_shell::Action;
    use pb::explore_action::{Count, List, Read, Search};
    pb::ExploreAction {
        action: match &item.action {
            Action::Read { path, lines } => Read {
                path: path.clone(),
                lines: lines.clone(),
                ..Default::default()
            }
            .into(),
            Action::List { path, pattern } => List {
                path: path.clone(),
                pattern: pattern.clone(),
                ..Default::default()
            }
            .into(),
            Action::Search {
                pattern,
                paths,
                glob,
            } => Search {
                pattern: pattern.clone(),
                paths: paths.clone(),
                glob: glob.clone(),
                ..Default::default()
            }
            .into(),
            Action::Count { path } => Count {
                path: path.clone(),
                ..Default::default()
            }
            .into(),
        },
        call: item.call.map(count),
        ..Default::default()
    }
}

pub fn activity_to_proto(activity: &ScriptActivity) -> pb::ScriptActivity {
    pb::ScriptActivity {
        groups: activity
            .groups
            .iter()
            .map(|group| pb::ActivityGroup {
                kind: kind_to_proto(group.kind).into(),
                calls: count(group.calls),
                failed: count(group.failed),
                itemized: group.itemized.iter().copied().map(count).collect(),
                name: group.name.clone().unwrap_or_default(),
                explore: group.explore.iter().map(explore_to_proto).collect(),
                explore_omitted: count(group.explore_omitted),
                commands: group
                    .commands
                    .iter()
                    .map(|command| pb::ActivityCommand {
                        command: command.command.clone(),
                        exit: command.exit,
                        call: command.call.map(count),
                        ..Default::default()
                    })
                    .collect(),
                commands_omitted: count(group.commands_omitted),
                pages: group.pages.clone(),
                pages_omitted: count(group.pages_omitted),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}
