//! A tool result's effects on the wire: what the call did beyond its text
//! (commits, pushes, test runs, schedule changes, skill loads, messages sent,
//! and what a script's calls amounted to),
//! each a message of
//! `proto/bruh/web/v1/effects.proto`
//! packed in a `google.protobuf.Any`.
//!
//! Core keeps them inside its `ToolPresentation` (and journals them there);
//! here they leave it for `ToolResult.effects` and the presentation JSON that
//! goes beside them no longer repeats them. Reading a result back puts them
//! where core keeps them. A kind this side does not know is skipped, so a
//! newer sender's effects cost an older reader nothing.

use bruh_core::tool::{
    ActivityCommand, ActivityGroup, ActivityKind, Commit, CommitFile, CommitFileStatus,
    ExploreItem, MessageKind, MessageOutcome, MessageSent, MessageTarget, Push, ScheduleAction,
    ScheduleChange, ScheduleField, SchedulePrevious, ScheduleState, ScheduleTarget, ScheduleTiming,
    ScriptActivity, SkillLoad, TestCounts, TestFailure, TestReport, TestRunner, TestSuite,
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

/// A presentation read from the wire, with its effects back where core keeps
/// them. Effects without a presentation to hold them are dropped; a sender
/// that still put them in the JSON keeps them there.
pub fn presentation_from_proto(json: Option<&str>, effects: &[Any]) -> Option<ToolPresentation> {
    let mut presentation: ToolPresentation = serde_json::from_str(json?).ok()?;
    let (mut commits, mut pushes, mut reports) = (Vec::new(), Vec::new(), Vec::new());
    let (mut schedules, mut skills, mut messages) = (Vec::new(), Vec::new(), Vec::new());
    let mut activity = None;
    for any in effects {
        if let Some(commit) = unpack::<pb::Commit>(any) {
            commits.push(commit_from_proto(&commit));
        } else if let Some(push) = unpack::<pb::Push>(any) {
            pushes.push(push_from_proto(&push));
        } else if let Some(report) = unpack::<pb::TestReport>(any) {
            reports.extend(test_report_from_proto(&report));
        } else if let Some(schedule) = unpack::<pb::Schedule>(any) {
            schedules.extend(schedule_from_proto(&schedule));
        } else if let Some(skill) = unpack::<pb::SkillLoad>(any) {
            skills.push(skill_from_proto(&skill));
        } else if let Some(message) = unpack::<pb::MessageSent>(any) {
            messages.extend(message_from_proto(&message));
        } else if let Some(sent) = unpack::<pb::ScriptActivity>(any) {
            activity = Some(activity_from_proto(&sent));
        }
    }
    match &mut presentation {
        ToolPresentation::Diff(_) => {}
        ToolPresentation::Command(command) => {
            command.commits.extend(commits);
            command.pushes.extend(pushes);
            if let Some(report) = reports.into_iter().next() {
                command.tests = Some(Box::new(report));
            }
        }
        ToolPresentation::CodeExecution(execution) => {
            execution.commits.extend(commits);
            execution.pushes.extend(pushes);
            execution.tests.extend(reports);
            execution.schedules.extend(schedules);
            execution.skills.extend(skills);
            execution.messages.extend(messages);
            if activity.is_some() {
                execution.activity = activity;
            }
        }
        ToolPresentation::Skills(presentation) => presentation.loads.extend(skills),
    }
    Some(presentation)
}

fn pack<M: Message + MessageName>(message: &M) -> Any {
    Any::pack(message, M::TYPE_URL)
}

/// The message, when `any` holds one of that type and it decodes.
fn unpack<M: Message + MessageName>(any: &Any) -> Option<M> {
    any.unpack_if::<M>(M::TYPE_URL).ok().flatten()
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

pub fn commit_from_proto(commit: &pb::Commit) -> Commit {
    Commit {
        hash: commit.hash.clone(),
        branch: commit.branch.clone(),
        subject: commit.subject.clone(),
        body: commit.body.clone(),
        author: commit.author.clone(),
        email: commit.email.clone(),
        date: commit.date.clone(),
        files: commit
            .files
            .iter()
            .map(|file| CommitFile {
                path: file.path.clone(),
                // An unknown status reads as a modification: the file changed.
                status: match file.status.as_known() {
                    Some(Status::STATUS_ADDED) => CommitFileStatus::Added,
                    Some(Status::STATUS_DELETED) => CommitFileStatus::Deleted,
                    Some(Status::STATUS_RENAMED) => CommitFileStatus::Renamed,
                    Some(Status::STATUS_COPIED) => CommitFileStatus::Copied,
                    _ => CommitFileStatus::Modified,
                },
                from: file.from.clone(),
                added: file.added.map(|n| n as usize),
                removed: file.removed.map(|n| n as usize),
            })
            .collect(),
        files_omitted: commit.files_omitted as usize,
        added: commit.added as usize,
        removed: commit.removed as usize,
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

pub fn push_from_proto(push: &pb::Push) -> Push {
    Push {
        remote: push.remote.clone(),
        branch: push.branch.clone(),
        from: push.from.clone(),
        to: push.to.clone(),
        commits: push.commits.clone(),
        commits_omitted: push.commits_omitted as usize,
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

/// None for a report from a runner this side does not know.
pub fn test_report_from_proto(report: &pb::TestReport) -> Option<TestReport> {
    let runner = match report.runner.as_known()? {
        Runner::RUNNER_CARGO => TestRunner::Cargo,
        Runner::RUNNER_NEXTEST => TestRunner::Nextest,
        Runner::RUNNER_GO => TestRunner::Go,
        Runner::RUNNER_PYTEST => TestRunner::Pytest,
        Runner::RUNNER_JEST => TestRunner::Jest,
        Runner::RUNNER_VITEST => TestRunner::Vitest,
        Runner::RUNNER_BAZEL => TestRunner::Bazel,
        Runner::RUNNER_UNSPECIFIED => return None,
    };
    Some(TestReport {
        runner,
        unit: match report.unit.as_known() {
            Some(Unit::UNIT_PACKAGES) => TestUnit::Packages,
            Some(Unit::UNIT_TARGETS) => TestUnit::Targets,
            _ => TestUnit::Tests,
        },
        passed: report.passed as usize,
        failed: report.failed as usize,
        skipped: report.skipped as usize,
        duration_ms: report.duration_ms.map(u64::from),
        suites: report
            .suites
            .iter()
            .map(|suite| TestSuite {
                name: suite.name.clone(),
                failed: suite.failed,
                counts: suite.counts.as_option().map(|c| TestCounts {
                    passed: c.passed as usize,
                    failed: c.failed as usize,
                    skipped: c.skipped as usize,
                }),
                duration_ms: suite.duration_ms.map(u64::from),
            })
            .collect(),
        suites_omitted: report.suites_omitted as usize,
        failures: report
            .failures
            .iter()
            .map(|failure| TestFailure {
                name: failure.name.clone(),
                suite: failure.suite.clone(),
                message: failure.message.clone(),
            })
            .collect(),
        failures_omitted: report.failures_omitted as usize,
        filtered: report.filtered as usize,
    })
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

fn millis_of(at: &Timestamp) -> i64 {
    at.seconds * 1000 + i64::from(at.nanos) / 1_000_000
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

fn target_from_proto(target: Option<&pb::schedule::Target>) -> ScheduleTarget {
    use pb::schedule::target::Kind;
    match target.and_then(|t| t.kind.as_known()) {
        Some(Kind::KIND_THIS) => ScheduleTarget::This,
        Some(Kind::KIND_SESSION) => {
            ScheduleTarget::Session(target.map(|t| t.session_id.clone()).unwrap_or_default())
        }
        _ => ScheduleTarget::New,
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

/// None for a change this side cannot name: an unknown action or no timing.
pub fn schedule_from_proto(schedule: &pb::Schedule) -> Option<ScheduleChange> {
    use pb::__buffa::oneof::schedule::{Timing, previous::Timing as Was};
    use pb::schedule::{Action, Field, State};
    let previous = schedule.previous.as_option().and_then(|was| {
        Some(Box::new(SchedulePrevious {
            name: was.name.clone(),
            timing: match was.timing.as_ref()? {
                Was::At(at) => ScheduleTiming::At(at.clone()),
                Was::Cron(cron) => ScheduleTiming::Cron {
                    cron: cron.expression.clone(),
                    timezone: cron.timezone.clone(),
                },
            },
            target: target_from_proto(was.target.as_option()),
            message: was.message.clone(),
        }))
    });
    Some(ScheduleChange {
        action: match schedule.action.as_known()? {
            Action::ACTION_CREATED => ScheduleAction::Created,
            Action::ACTION_UPDATED => ScheduleAction::Updated,
            Action::ACTION_PAUSED => ScheduleAction::Paused,
            Action::ACTION_RESUMED => ScheduleAction::Resumed,
            Action::ACTION_DELETED => ScheduleAction::Deleted,
            Action::ACTION_UNSPECIFIED => return None,
        },
        id: schedule.id.clone(),
        name: schedule.name.clone(),
        timing: match schedule.timing.as_ref()? {
            Timing::At(at) => ScheduleTiming::At(at.clone()),
            Timing::Cron(cron) => ScheduleTiming::Cron {
                cron: cron.expression.clone(),
                timezone: cron.timezone.clone(),
            },
        },
        target: target_from_proto(schedule.target.as_option()),
        message: schedule.message.clone(),
        state: match schedule.state.as_known() {
            Some(State::STATE_PAUSED) => ScheduleState::Paused,
            Some(State::STATE_FINISHED) => ScheduleState::Finished,
            _ => ScheduleState::Active,
        },
        next_at: schedule.next_at.as_option().map(millis_of),
        upcoming: schedule.upcoming.iter().map(millis_of).collect(),
        changed: schedule
            .changed
            .iter()
            .filter_map(|field| match field.as_known()? {
                Field::FIELD_NAME => Some(ScheduleField::Name),
                Field::FIELD_MESSAGE => Some(ScheduleField::Message),
                Field::FIELD_TIMING => Some(ScheduleField::Timing),
                Field::FIELD_TARGET => Some(ScheduleField::Target),
                Field::FIELD_UNSPECIFIED => None,
            })
            .collect(),
        previous,
    })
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

pub fn skill_from_proto(load: &pb::SkillLoad) -> SkillLoad {
    SkillLoad {
        id: load.id.clone(),
        name: load.name.clone(),
        description: load.description.clone(),
        directory: load.directory.clone(),
        revision: load.revision.clone(),
        bytes: load.size as usize,
        instructions: load.instructions.clone(),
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

/// A message as core keeps it; one without a receiver or a known kind is
/// not one.
pub fn message_from_proto(message: &pb::MessageSent) -> Option<MessageSent> {
    use pb::__buffa::oneof::message_sent::{Outcome, To};
    use pb::message_sent::Kind;
    Some(MessageSent {
        to: match message.to.as_ref()? {
            To::Agent(name) => MessageTarget::Agent(name.clone()),
            To::Session(session) => MessageTarget::Session {
                id: session.id.clone(),
                title: session.title.clone(),
            },
        },
        kind: match message.kind.as_known()? {
            Kind::KIND_REQUEST => MessageKind::Request,
            Kind::KIND_NOTE => MessageKind::Note,
            Kind::KIND_UNSPECIFIED => return None,
        },
        request: message.request.clone(),
        body: message.body.clone(),
        bytes: message.size as usize,
        awaited: message.awaited,
        outcome: message.outcome.as_ref().map(|outcome| match outcome {
            Outcome::Answer(text) => MessageOutcome::Answer {
                text: text.clone(),
                bytes: message.answer_size as usize,
            },
            Outcome::Failure(reason) => MessageOutcome::Failure(reason.clone()),
        }),
        handoff: None,
    })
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

/// None for an action this side does not know.
fn explore_from_proto(action: &pb::ExploreAction) -> Option<ExploreItem> {
    use bruh_shell::Action;
    use pb::__buffa::oneof::explore_action::Action as Kind;
    Some(ExploreItem {
        action: match action.action.as_ref()? {
            Kind::Read(read) => Action::Read {
                path: read.path.clone(),
                lines: read.lines.clone(),
            },
            Kind::List(list) => Action::List {
                path: list.path.clone(),
                pattern: list.pattern.clone(),
            },
            Kind::Search(search) => Action::Search {
                pattern: search.pattern.clone(),
                paths: search.paths.clone(),
                glob: search.glob.clone(),
            },
            Kind::Count(c) => Action::Count {
                path: c.path.clone(),
            },
        },
        call: action.call.map(|n| n as usize),
    })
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

/// Activity as core keeps it. A group of a kind this side does not know is
/// skipped; an explore action it does not know is counted with the omitted.
pub fn activity_from_proto(activity: &pb::ScriptActivity) -> ScriptActivity {
    ScriptActivity {
        groups: activity
            .groups
            .iter()
            .filter_map(|group| {
                let kind = kind_from_proto(group.kind.as_known()?)?;
                let explore: Vec<_> = group
                    .explore
                    .iter()
                    .filter_map(explore_from_proto)
                    .collect();
                let unknown = group.explore.len() - explore.len();
                Some(ActivityGroup {
                    calls: group.calls as usize,
                    failed: group.failed as usize,
                    itemized: group.itemized.iter().map(|&i| i as usize).collect(),
                    name: (!group.name.is_empty()).then(|| group.name.clone()),
                    explore,
                    explore_omitted: group.explore_omitted as usize + unknown,
                    commands: group
                        .commands
                        .iter()
                        .map(|command| ActivityCommand {
                            command: command.command.clone(),
                            exit: command.exit,
                            call: command.call.map(|n| n as usize),
                        })
                        .collect(),
                    commands_omitted: group.commands_omitted as usize,
                    pages: group.pages.clone(),
                    pages_omitted: group.pages_omitted as usize,
                    ..ActivityGroup::new(kind)
                })
            })
            .collect(),
    }
}
