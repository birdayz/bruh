//! Conservative public lifecycle projections shared by clients. Desired execution,
//! evaluated generation and observed runtime phase are not workload readiness.

use crate::pb;

/// The current generation's Ready condition, or Unknown when evidence is absent,
/// stale, contradictory or tied to another incarnation. Legacy state alone is
/// deliberately insufficient; callers may inspect it but must not call it Ready.
pub fn readiness(sandbox: &pb::Sandbox) -> pb::ConditionStatus {
    use pb::{ConditionStatus as C, SandboxExecution as E, SandboxState as S};
    let Some(status) = sandbox.status.as_option() else {
        return C::CONDITION_STATUS_UNKNOWN;
    };
    if sandbox.generation == 0 || status.observed_generation != sandbox.generation {
        return C::CONDITION_STATUS_UNKNOWN;
    }
    let mut conditions = status.conditions.iter().filter(|c| c.r#type == "Ready");
    let Some(condition) = conditions.next() else {
        return C::CONDITION_STATUS_UNKNOWN;
    };
    if conditions.next().is_some() || condition.observed_generation != sandbox.generation {
        return C::CONDITION_STATUS_UNKNOWN;
    }
    match condition.status.as_known() {
        Some(C::CONDITION_STATUS_FALSE) => C::CONDITION_STATUS_FALSE,
        Some(C::CONDITION_STATUS_TRUE)
            if sandbox.spec.execution == E::SANDBOX_EXECUTION_RUNNING
                && status.phase == S::SANDBOX_STATE_RUNNING
                && sandbox.state == S::SANDBOX_STATE_RUNNING
                && !status.observed_at.is_empty()
                && !status.incarnation_id.is_empty()
                && status.incarnation_id == sandbox.incarnation_id
                && condition.incarnation_id == status.incarnation_id =>
        {
            C::CONDITION_STATUS_TRUE
        }
        _ => C::CONDITION_STATUS_UNKNOWN,
    }
}

/// Explicit convergence disposition, with the legacy operation-state fallback.
/// A completed historical operation is not current workload readiness.
pub fn outcome(operation: &pb::Operation) -> pb::OperationOutcome {
    use pb::{OperationOutcome as O, OperationState as S};
    match operation.outcome.as_known() {
        Some(outcome) if outcome != O::OPERATION_OUTCOME_UNSPECIFIED => outcome,
        Some(_) => match operation.state.as_known() {
            Some(S::OPERATION_STATE_PENDING) => O::OPERATION_OUTCOME_ACCEPTED,
            Some(S::OPERATION_STATE_COMPLETED) => O::OPERATION_OUTCOME_CONVERGED,
            Some(S::OPERATION_STATE_FAILED | S::OPERATION_STATE_RECOVERY_REQUIRED) => {
                O::OPERATION_OUTCOME_FAILED
            }
            _ => O::OPERATION_OUTCOME_UNSPECIFIED,
        },
        // Unknown future outcomes must not turn into success through a legacy
        // completed projection the client does not fully understand.
        None => O::OPERATION_OUTCOME_UNSPECIFIED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> pb::Sandbox {
        pb::Sandbox {
            generation: 4,
            revision: 4,
            incarnation_id: "incarnation-b".into(),
            spec: pb::SandboxSpec {
                execution: pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING.into(),
                ..Default::default()
            }
            .into(),
            state: pb::SandboxState::SANDBOX_STATE_RUNNING.into(),
            status: pb::SandboxStatus {
                observed_generation: 4,
                phase: pb::SandboxState::SANDBOX_STATE_RUNNING.into(),
                observed_at: "2026-01-01T00:00:00Z".into(),
                incarnation_id: "incarnation-b".into(),
                conditions: vec![pb::SandboxCondition {
                    r#type: "Ready".into(),
                    status: pb::ConditionStatus::CONDITION_STATUS_TRUE.into(),
                    observed_generation: 4,
                    incarnation_id: "incarnation-b".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn readiness_requires_current_generation_incarnation_and_condition() {
        use pb::ConditionStatus as C;
        let mut sandbox = running();
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_TRUE);
        // A no-op command's CAS epoch is not a new desired generation.
        sandbox.revision += 1;
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_TRUE);
        sandbox.generation += 1;
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_UNKNOWN);
        sandbox.generation -= 1;
        sandbox.status.as_option_mut().unwrap().conditions[0].incarnation_id =
            "incarnation-a".into();
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_UNKNOWN);
        sandbox.status.as_option_mut().unwrap().conditions[0].incarnation_id =
            "incarnation-b".into();
        sandbox.status.as_option_mut().unwrap().conditions[0].status =
            C::CONDITION_STATUS_FALSE.into();
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_FALSE);
        sandbox.status.as_option_mut().unwrap().conditions.clear();
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_UNKNOWN);
        sandbox.status = Default::default();
        assert_eq!(readiness(&sandbox), C::CONDITION_STATUS_UNKNOWN);
    }

    #[test]
    fn evaluated_generation_and_desired_running_do_not_imply_readiness() {
        let mut sandbox = running();
        sandbox.status.as_option_mut().unwrap().phase =
            pb::SandboxState::SANDBOX_STATE_CREATING.into();
        assert_eq!(
            readiness(&sandbox),
            pb::ConditionStatus::CONDITION_STATUS_UNKNOWN
        );
        sandbox = running();
        sandbox.spec.as_option_mut().unwrap().execution =
            pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED.into();
        assert_ne!(
            readiness(&sandbox),
            pb::ConditionStatus::CONDITION_STATUS_TRUE
        );
    }

    #[test]
    fn explicit_outcome_overrides_legacy_completed_projection() {
        let mut operation = pb::Operation {
            state: pb::OperationState::OPERATION_STATE_COMPLETED.into(),
            ..Default::default()
        };
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
        );
        operation.outcome = pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED.into();
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED
        );
        operation.outcome = pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED.into();
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED
        );
        operation.outcome = buffa::EnumValue::from(99);
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_UNSPECIFIED
        );
    }
}
