//! A tool result's effects on the wire: what the call did beyond its text
//! (commits, pushes, test runs), each a message of `proto/bruh/web/v1/effects.proto`
//! packed in a `google.protobuf.Any`.
//!
//! Core keeps them inside its `ToolPresentation` (and journals them there);
//! here they leave it for `ToolResult.effects` and the presentation JSON that
//! goes beside them no longer repeats them. Reading a result back puts them
//! where core keeps them. A kind this side does not know is skipped, so a
//! newer sender's effects cost an older reader nothing.

use bruh_core::tool::{
    Commit, CommitFile, CommitFileStatus, Push, TestCounts, TestFailure, TestReport, TestRunner,
    TestSuite, TestUnit, ToolPresentation,
};
use buffa::{Message, MessageName};
use buffa_types::google::protobuf::Any;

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
    let (commits, pushes, tests) = match &mut rest {
        ToolPresentation::Diff(_) => (Vec::new(), Vec::new(), Vec::new()),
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
    (serde_json::to_string(&rest).ok(), effects)
}

/// A presentation read from the wire, with its effects back where core keeps
/// them. Effects without a presentation to hold them are dropped; a sender
/// that still put them in the JSON keeps them there.
pub fn presentation_from_proto(json: Option<&str>, effects: &[Any]) -> Option<ToolPresentation> {
    let mut presentation: ToolPresentation = serde_json::from_str(json?).ok()?;
    let (mut commits, mut pushes, mut reports) = (Vec::new(), Vec::new(), Vec::new());
    for any in effects {
        if let Some(commit) = unpack::<pb::Commit>(any) {
            commits.push(commit_from_proto(&commit));
        } else if let Some(push) = unpack::<pb::Push>(any) {
            pushes.push(push_from_proto(&push));
        } else if let Some(report) = unpack::<pb::TestReport>(any) {
            reports.extend(test_report_from_proto(&report));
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
        }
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
