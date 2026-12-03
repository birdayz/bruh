use super::*;

#[test]
fn desired_running_and_matching_observed_generation_are_not_ready() {
    let sandbox_ = pb::Sandbox {
        generation: 3,
        revision: 3,
        spec: pb::SandboxSpec {
            execution: pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING.into(),
            ..Default::default()
        }
        .into(),
        state: pb::SandboxState::SANDBOX_STATE_CREATING.into(),
        status: pb::SandboxStatus {
            observed_generation: 3,
            status_version: 8,
            phase: pb::SandboxState::SANDBOX_STATE_CREATING.into(),
            observed_at: "2026-01-01T00:00:00Z".into(),
            conditions: vec![pb::SandboxCondition {
                r#type: "Ready".into(),
                status: pb::ConditionStatus::CONDITION_STATUS_FALSE.into(),
                observed_generation: 3,
                reason: "Starting".into(),
                ..Default::default()
            }],
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let text = sandbox(&sandbox_);
    assert!(
        text.lines()
            .any(|l| l.starts_with("desired ") && l.ends_with("running")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("state ") && l.ends_with("creating")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("ready ") && l.ends_with("false")),
        "{text}"
    );
    assert!(text.contains("Starting"));
    assert_eq!(lifecycle_exit(&sandbox_, None), 2);
}

#[test]
fn pending_failed_superseded_and_converged_have_distinct_dispositions() {
    for (outcome, state, exit) in [
        (
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
            "accepted",
            2,
        ),
        (
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
            "converged",
            0,
        ),
        (pb::OperationOutcome::OPERATION_OUTCOME_FAILED, "failed", 1),
        (
            pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
            "superseded",
            1,
        ),
    ] {
        let recorded = pb::Operation {
            id: "operation-id".into(),
            outcome: outcome.into(),
            generation: 3,
            ..Default::default()
        };
        assert_eq!(operation_exit(Some(&recorded)), exit);
        let text = operation(&recorded);
        assert!(
            text.lines()
                .any(|l| l.starts_with("outcome ") && l.ends_with(state)),
            "{text}"
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with("generation ") && l.ends_with('3')),
            "{text}"
        );
    }
}

#[test]
fn legacy_running_is_observed_but_readiness_is_explicitly_unknown() {
    let legacy = pb::Sandbox {
        state: pb::SandboxState::SANDBOX_STATE_RUNNING.into(),
        ..Default::default()
    };
    let text = sandbox(&legacy);
    assert!(
        text.lines()
            .any(|l| l.starts_with("state ") && l.ends_with("running")),
        "{text}"
    );
    assert!(
        text.lines()
            .any(|l| l.starts_with("ready ") && l.ends_with("unknown")),
        "{text}"
    );
    assert!(sandboxes(&[legacy]).contains("READY"));
}
