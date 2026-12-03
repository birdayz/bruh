//! Durable native execution evidence in merge and live progress, without models/network.

use super::*;
use crate::model::Assignment;
use crate::status::live_body;
use crate::testutil::*;
use crate::{merge, render};

fn failed(a: &Assignment, message: &str) -> AgentResult {
    AgentResult {
        name: a.name.clone(),
        agent: a.agent.clone(),
        model: ModelChoice {
            provider: "fixture/default".parse().unwrap(),
            model: "offline".into(),
            effort: None,
        },
        result: a.result.clone(),
        valid: false,
        message: message.into(),
        resent: false,
        attempts: vec![
            AgentAttempt {
                phase: AgentPhase::Create,
                success: true,
                message: String::new(),
            },
            AgentAttempt {
                phase: AgentPhase::Turn,
                success: false,
                message: message.into(),
            },
        ],
    }
}

#[test]
fn live_progress_uses_failure_outcomes_before_merge_and_never_marks_leftover_files_done() {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (dir, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    for a in &run.reviewers {
        std::fs::write(dir.join(&a.result), lens_result(a, &head, &[])).unwrap();
    }
    let a = &run.reviewers[0];
    let outcome = failed(a, "fixture failed: provider error req-17: connection reset");
    save_outcome(&dir, &outcome).unwrap();
    assert_eq!(load_outcome(&dir, &a.name).unwrap(), Some(outcome.clone()));
    let before = live_body(&dir, &run, None, &[], "");
    assert!(
        before.contains("1 of 2 reviewers done; 1 failed"),
        "{before}"
    );
    assert!(
        before.contains("turn: fixture failed: provider error req-17: connection reset"),
        "{before}"
    );
    assert!(!before.contains("result being corrected"));
    let merged = merge(&[&dir], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "NAK");
    assert!(!merged.report.lenses[0].complete);
    assert_eq!(merged.report.lenses[0].missing, a.scope);
    assert_eq!(merged.report.lenses[0].outcome.as_ref(), Some(&outcome));
    let after = live_body(&dir, &run, None, &[], "");
    assert_eq!(
        after.matches("core: turn: fixture failed").count(),
        1,
        "duplicated diagnostic: {after}"
    );
    assert!(render(&merged.report).contains(&outcome.message));
}

#[test]
fn old_file_only_runs_still_validate_but_corrupt_execution_evidence_never_passes() {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (dir, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    for a in &run.reviewers {
        std::fs::write(dir.join(&a.result), lens_result(a, &head, &[])).unwrap();
    }
    assert_eq!(
        merge(&[&dir], &tooling(), &no_reviewers(), None)
            .unwrap()
            .report
            .verdict,
        "ACK"
    );
    let a = &run.reviewers[0];
    save_outcome(&dir, &failed(a, "never lost")).unwrap();
    std::fs::write(
        dir.join("outcomes").join(format!("{}.json", a.name)),
        "not json",
    )
    .unwrap();
    assert!(load_outcome(&dir, &a.name).is_err());
    let merged = merge(&[&dir], &tooling(), &no_reviewers(), None).unwrap();
    assert_eq!(merged.report.verdict, "NAK");
    assert!(
        merged.report.lenses[0]
            .error
            .contains("invalid execution outcome")
    );
    let progress = live_body(&dir, &run, None, &[], "");
    assert!(progress.contains("1 failed"));
}

#[test]
fn verifier_failure_is_visible_in_live_progress_even_without_an_explicit_error_override() {
    let (repo, head) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (dir, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    for a in &run.reviewers {
        std::fs::write(dir.join(&a.result), lens_result(a, &head, &[])).unwrap();
    }
    merge(&[&dir], &tooling(), &no_reviewers(), None).unwrap();
    let mut outcome = failed(
        &run.reviewers[0],
        "verifier failed: request verify-42 was rejected",
    );
    outcome.name = "verifier".into();
    let report = crate::record_verifier_outcome(&dir, &outcome, None, None).unwrap();
    assert_eq!(report.verdict, "NAK");
    assert!(!report.verified);
    let progress = live_body(&dir, &run, None, &[], "");
    assert!(progress.contains("### bruh code review: NAK"), "{progress}");
    assert!(
        progress.contains("Verify: **failed** (details below)"),
        "{progress}"
    );
    assert!(
        progress.contains("turn: verifier failed: request verify-42 was rejected"),
        "{progress}"
    );
    assert!(!progress.contains("checking 0 findings"));
}

#[test]
fn outcome_identity_cannot_be_substituted_and_names_cannot_escape_the_run() {
    let (repo, _) = new_repo();
    let tmp = tempfile::tempdir().unwrap();
    let (dir, run) = init(opts(repo.path(), commit("HEAD"), &tmp.path().join("run")));
    let a = &run.reviewers[0];
    let mut outcome = failed(a, "provider error");
    for name in ["", ".", "..", "../escape", "a/b", "/tmp/escape"] {
        outcome.name = name.into();
        assert!(save_outcome(&dir, &outcome).is_err(), "{name}");
    }
    outcome.name = a.name.clone();
    outcome.agent = "not-the-planned-agent".into();
    outcome.valid = true;
    save_outcome(&dir, &outcome).unwrap();
    let report = merge(&[&dir], &tooling(), &no_reviewers(), None)
        .unwrap()
        .report;
    assert_eq!(report.verdict, "NAK");
    assert!(report.lenses[0].error.contains("not-the-planned-agent"));
}
