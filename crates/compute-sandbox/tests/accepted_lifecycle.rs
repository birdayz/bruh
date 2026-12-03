//! Real-clock, in-memory HTTP regressions. ConnectRPC builds deadlines from
//! std::Instant, so pausing/advancing Tokio time is not valid for this fixture.
use std::{sync::Arc, time::Duration};

use bruh_compute::{MutationContext, Provider};
use bruh_compute_sandbox::{SandboxHost, testing::*};
use bruh_sandbox_api::pb;
use connectrpc::{ConnectError, ErrorCode};

async fn prepared(fake: &Arc<Fake>) -> SandboxHost {
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    SandboxHost::with_channel("test".into(), frozen, channel(fake.clone()))
        .unwrap()
        .with_test_wait_limits(Duration::from_secs(3), Duration::from_millis(1))
}

async fn scripted(
    action: &str,
    replies: Vec<OperationReply>,
) -> (Arc<Fake>, SandboxHost, &'static str) {
    let fake = fake();
    let host = prepared(&fake).await;
    let operation_id = if action == "delete" {
        host.create(ID).await.unwrap();
        OP
    } else {
        ID
    };
    {
        let mut state = fake.state.lock().unwrap();
        if action == "create" {
            state.create_outcome = Some(pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED);
        } else {
            state.delete_outcome = Some(pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED);
        }
        state
            .operation_replies
            .insert(operation_id.into(), replies.into());
    }
    (fake, host, operation_id)
}

async fn submit(host: &SandboxHost, action: &str) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        if action == "create" {
            host.create(ID).await.map(|_| ())
        } else {
            host.delete(ID).await
        }
    })
    .await
    .expect("bounded lifecycle submission")
}

fn assert_one_submission(fake: &Fake, action: &str) {
    let state = fake.state.lock().unwrap();
    assert_eq!(
        state
            .lifecycle_requests
            .iter()
            .filter(|(a, _)| a == action)
            .count(),
        1,
        "must poll the accepted operation, not resubmit intent"
    );
}

#[tokio::test]
async fn accepted_create_and_delete_poll_until_converged_without_resubmission() {
    for action in ["create", "delete"] {
        let (fake, host, operation_id) = scripted(
            action,
            vec![
                OperationReply::Outcome(pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED),
                OperationReply::Outcome(pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED),
            ],
        )
        .await;
        submit(&host, action).await.unwrap();
        assert_one_submission(&fake, action);
        assert_eq!(
            fake.state.lock().unwrap().operation_lookups,
            [operation_id, operation_id]
        );
        if action == "create" {
            assert_eq!(
                host.inspect_lifecycle(ID).await.unwrap().unwrap()["ready"],
                "true"
            );
        } else {
            assert!(host.inspect(ID).await.unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn accepted_create_and_delete_surface_failed_and_superseded_outcomes() {
    for action in ["create", "delete"] {
        for (outcome, expected) in [
            (pb::OperationOutcome::OPERATION_OUTCOME_FAILED, "failed"),
            (
                pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
                "superseded",
            ),
        ] {
            let (fake, host, operation_id) =
                scripted(action, vec![OperationReply::Outcome(outcome)]).await;
            let error = submit(&host, action).await.unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains(expected) && message.contains(operation_id),
                "{message}"
            );
            assert_one_submission(&fake, action);
            assert_eq!(fake.state.lock().unwrap().operation_lookups, [operation_id]);
        }
    }
}

#[tokio::test]
async fn accepted_create_and_delete_retain_identity_when_lookup_is_missing_or_fails() {
    for action in ["create", "delete"] {
        for reply in [
            OperationReply::Missing,
            OperationReply::Error(ErrorCode::Unavailable),
        ] {
            let (fake, host, operation_id) = scripted(action, vec![reply]).await;
            let error = submit(&host, action).await.unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("uncertain") && message.contains(operation_id),
                "{message}"
            );
            assert_one_submission(&fake, action);
            assert_eq!(fake.state.lock().unwrap().operation_lookups, [operation_id]);
        }
    }
}

#[tokio::test]
async fn accepted_create_and_delete_validate_every_lookup_identity() {
    for action in ["create", "delete"] {
        for changed in ["id", "action", "target"] {
            let operation_id = if action == "create" { ID } else { OP };
            let mut recorded = pb::Operation {
                id: operation_id.into(),
                action: action.into(),
                target: ID.into(),
                state: pb::OperationState::OPERATION_STATE_COMPLETED.into(),
                outcome: pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED.into(),
                ..Default::default()
            };
            match changed {
                "id" => recorded.id = "00000000-0000-4000-8000-000000000099".into(),
                "action" => recorded.action = "another-action".into(),
                _ => recorded.target = "another-sandbox".into(),
            }
            let (fake, host, _) = scripted(action, vec![OperationReply::Record(recorded)]).await;
            let error = submit(&host, action).await.unwrap_err();
            assert!(error.to_string().contains("different"), "{error:#}");
            assert_one_submission(&fake, action);
            assert_eq!(fake.state.lock().unwrap().operation_lookups, [operation_id]);
        }
    }
}

#[tokio::test]
async fn accepted_create_and_delete_timeout_without_assuming_rollback() {
    for action in ["create", "delete"] {
        let (fake, host, operation_id) = scripted(action, vec![]).await;
        let host = host.with_test_wait_limits(Duration::from_millis(250), Duration::from_millis(5));
        let error = submit(&host, action).await.unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("remains accepted") && message.contains(operation_id),
            "{message}"
        );
        assert_one_submission(&fake, action);
        let state = fake.state.lock().unwrap();
        assert!(!state.operation_lookups.is_empty());
        assert_eq!(
            state.operations[operation_id].outcome,
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED
        );
        assert!(
            state.sandboxes.contains_key(ID),
            "uncertain deletion is not rollback or completion"
        );
    }
}

#[tokio::test]
async fn historical_create_convergence_cannot_replace_a_current_ready_observation() {
    let (fake, host, operation_id) = scripted(
        "create",
        vec![OperationReply::Outcome(
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        )],
    )
    .await;
    fake.state.lock().unwrap().create_unready_after_convergence = true;
    let error = submit(&host, "create").await.unwrap_err();
    assert!(
        error.to_string().contains("create is not ready"),
        "{error:#}"
    );
    assert_one_submission(&fake, "create");
    let historical = fake.state.lock().unwrap().operations[operation_id].clone();
    let Some(pb::__buffa::oneof::operation::Result::Sandbox(sandbox)) = historical.result else {
        panic!("historical ready result missing")
    };
    assert_eq!(
        bruh_sandbox_api::lifecycle::readiness(&sandbox),
        pb::ConditionStatus::CONDITION_STATUS_TRUE
    );
    assert_eq!(
        host.inspect_lifecycle(ID).await.unwrap().unwrap()["ready"],
        "unknown"
    );
}

#[tokio::test]
async fn changed_cas_under_the_same_request_id_cannot_recover_historical_success() {
    for outcome in [
        pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
    ] {
        let fake = fake();
        let host = prepared(&fake).await;
        host.create(ID).await.unwrap();
        fake.state.lock().unwrap().pause_outcome = Some(outcome);
        let context = MutationContext {
            operation_id: OP.into(),
            expected_revision: Some(2),
        };
        let first = host.pause(ID, &context).await.unwrap();
        assert_eq!(
            host.pause(ID, &context).await.unwrap(),
            first,
            "exact replay retains its disposition"
        );
        let recorded = fake.state.lock().unwrap().operations[OP].clone();
        let error = host
            .pause(
                ID,
                &MutationContext {
                    expected_revision: Some(3),
                    ..context
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ConnectError>().unwrap().code,
            ErrorCode::Aborted
        );
        let state = fake.state.lock().unwrap();
        assert_eq!(
            state.operations[OP], recorded,
            "conflicting replay must not rewrite the original"
        );
        assert!(
            state.operation_lookups.is_empty(),
            "explicit rejection must not consult historical success"
        );
    }
}

#[tokio::test]
async fn an_explicit_unavailable_reply_is_not_an_uncertain_transport_failure() {
    let fake = fake();
    let host = prepared(&fake).await;
    host.create(ID).await.unwrap();
    fake.state.lock().unwrap().operations.insert(
        OP.into(),
        pb::Operation {
            id: OP.into(),
            action: "start".into(),
            target: ID.into(),
            state: pb::OperationState::OPERATION_STATE_COMPLETED.into(),
            outcome: pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED.into(),
            ..Default::default()
        },
    );
    let error = host
        .start(
            ID,
            &MutationContext {
                operation_id: OP.into(),
                expected_revision: Some(2),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.downcast_ref::<ConnectError>().unwrap().code,
        ErrorCode::Unavailable
    );
    assert!(fake.state.lock().unwrap().operation_lookups.is_empty());
}

#[tokio::test]
async fn a_genuinely_lost_success_is_uncertain_until_the_exact_intent_is_replayed() {
    let fake = fake();
    let host = prepared(&fake).await;
    host.create(ID).await.unwrap();
    fake.state.lock().unwrap().pause_lose_reply = true;
    let context = MutationContext {
        operation_id: OP.into(),
        expected_revision: Some(2),
    };
    let error = tokio::time::timeout(Duration::from_secs(5), host.pause(ID, &context))
        .await
        .expect("bounded lost-reply handling")
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("uncertain outcome") && message.contains(OP),
        "{message}"
    );
    assert!(message.contains("exact original intent"), "{message}");
    assert_one_submission(&fake, "pause");
    {
        let state = fake.state.lock().unwrap();
        assert!(
            state.operation_lookups.is_empty(),
            "history cannot prove this RPC's full intent"
        );
        assert_eq!(
            state.sandboxes[ID].revision, 3,
            "the lost success was accepted once"
        );
    }
    // An explicit lookup reports history, not the disposition of another CAS.
    let history = host.operation(OP).await.unwrap().unwrap();
    assert_eq!(history.state, "converged");
    // Only the caller's exact replay gives the host the full original intent.
    let replay = host.pause(ID, &context).await.unwrap();
    assert_eq!(replay, history);
    let state = fake.state.lock().unwrap();
    assert_eq!(state.operation_lookups, [OP]);
    assert_eq!(
        state.sandboxes[ID].revision, 3,
        "exact replay must not repeat the mutation"
    );
    assert_eq!(
        state
            .lifecycle_requests
            .iter()
            .filter(|(action, _)| action == "pause")
            .count(),
        2
    );
}

#[tokio::test]
async fn a_lost_conflicting_cas_refusal_never_recovers_pending_or_converged_history() {
    for outcome in [
        pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
    ] {
        for (original_revision, conflicting_revision) in
            [(Some(2), None), (Some(2), Some(3)), (None, Some(2))]
        {
            let fake = fake();
            let host = prepared(&fake).await;
            host.create(ID).await.unwrap();
            fake.state.lock().unwrap().pause_outcome = Some(outcome);
            let original = MutationContext {
                operation_id: OP.into(),
                expected_revision: original_revision,
            };
            let first = host.pause(ID, &original).await.unwrap();
            let before = fake.state.lock().unwrap().sandboxes[ID].clone();
            let recorded = fake.state.lock().unwrap().operations[OP].clone();
            fake.state.lock().unwrap().pause_lose_conflicting_reply = true;
            let conflicting = MutationContext {
                operation_id: OP.into(),
                expected_revision: conflicting_revision,
            };
            let error = tokio::time::timeout(Duration::from_secs(5), host.pause(ID, &conflicting))
                .await
                .expect("bounded lost-conflict handling")
                .unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("uncertain outcome") && message.contains(OP),
                "{message}"
            );
            {
                let state = fake.state.lock().unwrap();
                assert!(
                    !state.pause_lose_conflicting_reply,
                    "the host's Aborted reply must actually be lost"
                );
                assert!(
                    state.operation_lookups.is_empty(),
                    "matching history does not prove the conflicting CAS"
                );
                assert_eq!(state.operations[OP], recorded);
                assert_eq!(state.sandboxes[ID], before);
            }
            // Exact replay of the conflicting request exposes its original
            // refusal, rather than converting the earlier request's history.
            let refusal = host.pause(ID, &conflicting).await.unwrap_err();
            assert_eq!(
                refusal.downcast_ref::<ConnectError>().unwrap().code,
                ErrorCode::Aborted
            );
            assert!(format!("{refusal:#}").contains("different frozen intent"));
            assert_eq!(host.pause(ID, &original).await.unwrap(), first);
            let state = fake.state.lock().unwrap();
            assert_eq!(state.operations[OP], recorded);
            assert_eq!(state.sandboxes[ID], before);
            assert!(state.operation_lookups.is_empty());
        }
    }
}
