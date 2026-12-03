//! Level-triggered reconciliation against explicit runtime identities and
//! marker-bearing working sets. No service, process, host probe or wall-clock
//! retry is involved: commands commit intent, tests drive individual passes.
use super::*;
use crate::records::DesiredExecution;

const BOTH: &str = r#"{"firecracker":{}}"#;

fn backend(h: &Harness, kind: i32) -> Arc<FakeRuntime> {
    if kind == FIRECRACKER {
        h.vm.clone()
    } else {
        h.runtime.clone()
    }
}

fn assert_running(host: &Host, runtime: &FakeRuntime, id: &str) -> SandboxRecord {
    let record = host.find(id).unwrap();
    assert_eq!(record.desired_execution, DesiredExecution::Running);
    assert_eq!(record.state, "running");
    assert!(record.ready && record.admits(), "{record:?}");
    assert_eq!(record.observed_generation, record.generation);
    assert!(record.revision >= record.generation);
    assert!(
        runtime
            .live()
            .contains(&record.runtime.as_ref().unwrap().id)
    );
    assert_eq!(
        runtime.writer_overlap_count(),
        0,
        "a prior writer overlapped replacement"
    );
    assert_eq!(runtime.writer_peak(&record.working.as_ref().unwrap().id), 1);
    record
}

fn assert_pending(host: &Host, request: &str) {
    assert_eq!(
        host.catalog.operation(request).unwrap().unwrap().state,
        "pending"
    );
}

/// The old checkpoint deliberately lacks the last write. Recovery must reopen
/// the exact writable identity, not just produce a plausible running sandbox.
#[tokio::test]
async fn stale_running_start_replaces_absent_incarnation_without_checkpoint_rollback() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let original = host.find(A).unwrap().working.unwrap();
        h.storage.write_marker(&original, "value", "at-checkpoint");
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let before = assert_running(&host, &runtime, A);
        let working = before.working.clone().unwrap();
        let old = before.runtime.unwrap().id;
        h.storage
            .write_marker(&working, "value", "after-checkpoint");
        runtime.disappear(&old);
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        assert!(
            !host.find(A).unwrap().admits(),
            "Start trusted stale cached running status"
        );
        assert_pending(&host, &request);
        host.reconcile(A).await.unwrap();
        let after = assert_running(&host, &runtime, A);
        assert_ne!(after.runtime.unwrap().id, old);
        assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage
                .marker(after.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("after-checkpoint")
        );
        assert!(
            h.storage
                .calls()
                .contains(&format!("reopen_working {}", working.id))
        );
        assert_eq!(runtime.live().len(), 1);
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "completed"
        );
    }
}

#[tokio::test]
async fn healthy_start_observes_current_incarnation_without_relaunch_or_storage_work() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = assert_running(&host, &runtime, A);
        let calls = h.storage.calls();
        let probes = runtime.probe_count();
        for _ in 0..3 {
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
        }
        let after = assert_running(&host, &runtime, A);
        assert_eq!(after.runtime.unwrap().id, before.runtime.unwrap().id);
        assert_eq!(after.working.unwrap().uuid, before.working.unwrap().uuid);
        assert_eq!(runtime.launches(), 1);
        assert_eq!(
            after.generation, before.generation,
            "same-target Start changed desired generation"
        );
        assert_eq!(
            after.revision,
            before.revision + 3,
            "fresh Start verification did not advance CAS epoch"
        );
        assert!(
            runtime.probe_count() >= probes + 3,
            "idempotence bypassed observation"
        );
        assert_eq!(h.storage.calls(), calls, "healthy Start touched storage");
    }
}

#[tokio::test]
async fn dead_suspend_skips_guest_hold_and_cold_starts_same_sandbox_with_a_new_incarnation() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        let old = before.runtime.unwrap().id;
        h.storage
            .write_marker(before.working.as_ref().unwrap(), "durable", "latest");
        runtime.disappear(&old);
        let holds = h.guest.holds.load(Ordering::SeqCst);
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        assert_eq!(
            h.guest.holds.load(Ordering::SeqCst),
            holds,
            "held an absent guest"
        );
        let suspended = host.find(A).unwrap();
        assert_eq!(suspended.desired_execution, DesiredExecution::Suspended);
        assert_eq!(suspended.state, "suspended");
        assert!(suspended.runtime.is_none());
        assert!(runtime.live().is_empty());
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let after = assert_running(&host, &runtime, A);
        assert_eq!(after.id, A);
        assert_ne!(after.runtime.unwrap().id, old);
        assert_eq!(
            h.storage
                .marker(after.working.as_ref().unwrap(), "durable")
                .as_deref(),
            Some("latest")
        );
    }
}

#[tokio::test]
async fn unknown_identity_mismatch_and_permission_errors_never_destroy_a_possibly_live_guest() {
    for kind in [GVISOR, FIRECRACKER] {
        for observation in [
            Some(RuntimeObservation::Unknown {
                reason: "monitor timed out".into(),
            }),
            Some(RuntimeObservation::IdentityMismatch {
                reason: "PID reused".into(),
            }),
            None,
        ] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = backend(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let incarnation = before.runtime.unwrap().id;
            let working = before.working.unwrap();
            h.storage.write_marker(&working, "safe", "untouched");
            if let Some(observation) = observation {
                runtime.observe_as(&incarnation, observation);
            } else {
                *runtime.observation_error.lock().unwrap() =
                    Some("permission denied reading runtime state".into());
            }
            let calls = runtime.calls();
            let storage = h.storage.calls();
            host.lifecycle("start", A, "", None).await.unwrap();
            assert!(host.reconcile(A).await.is_err());
            let after = host.find(A).unwrap();
            assert_eq!(after.desired_execution, DesiredExecution::Running);
            assert!(!after.admits());
            assert!(after.controller_error.is_some());
            assert_eq!(after.runtime.unwrap().id, incarnation);
            assert_eq!(after.working.unwrap().uuid, working.uuid);
            assert_eq!(
                runtime.calls(),
                calls,
                "uncertain observation performed a runtime mutation"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "uncertain observation touched storage"
            );
            assert_eq!(
                h.storage.marker(&working, "safe").as_deref(),
                Some("untouched")
            );
            assert_eq!(runtime.live(), BTreeSet::from([incarnation]));
        }
    }
}

#[tokio::test]
async fn live_unresponsive_guest_stays_fenced_without_runtime_replacement_until_readiness_recovers()
{
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = assert_running(&host, &runtime, A);
        let incarnation = before.runtime.unwrap().id;
        let calls = runtime.calls();
        let storage = h.storage.calls();
        let probes = h.guest.probes.load(Ordering::SeqCst);
        h.guest.unresponsive.store(true, Ordering::SeqCst);
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        assert!(host.reconcile(A).await.is_err());
        let unready = host.find(A).unwrap();
        assert_eq!(unready.desired_execution, DesiredExecution::Running);
        assert!(!unready.ready && !unready.admits());
        assert_eq!(unready.runtime.unwrap().id, incarnation);
        assert_eq!(
            runtime.calls(),
            calls,
            "guest failure was mistaken for runtime death"
        );
        assert_eq!(h.storage.calls(), storage);
        assert!(h.guest.probes.load(Ordering::SeqCst) > probes);
        assert_pending(&host, &request);
        h.guest.unresponsive.store(false, Ordering::SeqCst);
        host.reconcile(A).await.unwrap();
        let recovered = assert_running(&host, &runtime, A);
        assert_eq!(recovered.runtime.unwrap().id, incarnation);
        assert_eq!(runtime.launches(), 1);
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "completed"
        );
    }
}

#[tokio::test]
async fn real_guest_busy_or_live_hold_failure_never_falls_back_to_destructive_suspend() {
    for kind in [GVISOR, FIRECRACKER] {
        for busy in [true, false] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = backend(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            let before = assert_running(&host, &runtime, A);
            let incarnation = before.runtime.unwrap().id;
            let working = before.working.unwrap();
            h.storage.write_marker(&working, "busy", "not-checkpointed");
            h.guest.busy.store(busy, Ordering::SeqCst);
            h.guest.unresponsive.store(!busy, Ordering::SeqCst);
            let calls = runtime.calls();
            let storage = h.storage.calls();
            let holds = h.guest.holds.load(Ordering::SeqCst);
            let request = new_uuid();
            host.lifecycle("suspend", A, &request, None).await.unwrap();
            assert!(host.reconcile(A).await.is_err());
            assert!(h.guest.holds.load(Ordering::SeqCst) > holds);
            let pending = host.find(A).unwrap();
            assert_eq!(pending.desired_execution, DesiredExecution::Suspended);
            assert_eq!(pending.runtime.as_ref().unwrap().id, incarnation);
            assert!(!pending.admits());
            assert_pending(&host, &request);
            assert_eq!(
                runtime.calls(),
                calls,
                "live guest failure stopped/deleted its runtime"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "busy guest was sealed or rolled back"
            );
            assert_eq!(
                h.storage.marker(&working, "busy").as_deref(),
                Some("not-checkpointed")
            );
            h.guest.busy.store(false, Ordering::SeqCst);
            h.guest.unresponsive.store(false, Ordering::SeqCst);
            host.reconcile(A).await.unwrap();
            assert_eq!(host.find(A).unwrap().state, "suspended");
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap().state,
                "completed"
            );
        }
    }
}

/// Runtime notifications are hints, scoped to the exact identity. Neither a
/// delayed duplicate exit nor a notification after deletion can affect a new
/// incarnation or revive a deleted desired target.
#[tokio::test]
async fn exit_identity_resolution_ignores_replaced_incarnations_and_deletion_never_resurrects() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let old = host.find(A).unwrap().runtime.unwrap().id;
        let mut exits = runtime.subscribe_exits().unwrap();
        runtime.exit(&old);
        assert_eq!(exits.recv().await.unwrap().incarnation, old);
        assert_eq!(
            host.sandbox_for_incarnation(&old).unwrap().as_deref(),
            Some(A)
        );
        host.reconcile(A).await.unwrap();
        let replacement = assert_running(&host, &runtime, A).runtime.unwrap().id;
        runtime.emit_exit(&old);
        let stale = exits.recv().await.unwrap();
        assert!(
            host.sandbox_for_incarnation(&stale.incarnation)
                .unwrap()
                .is_none()
        );
        let before = host.find(A).unwrap();
        host.reconcile(A).await.unwrap();
        assert_eq!(host.find(A).unwrap().runtime.unwrap().id, replacement);
        assert_eq!(host.find(A).unwrap().generation, before.generation);
        host.delete(A).await.unwrap();
        let launches = runtime.launches();
        runtime.emit_exit(&replacement);
        for _ in 0..3 {
            host.reconcile(A).await.unwrap();
        }
        let deleted = host.find(A).unwrap();
        assert_eq!(deleted.desired_execution, DesiredExecution::Deleted);
        assert_eq!(deleted.state, "deleted");
        assert!(runtime.live().is_empty());
        assert_eq!(runtime.launches(), launches);
        assert_eq!(
            code_of(&host.lifecycle("start", A, "", None).await.unwrap_err()),
            Code::FailedPrecondition
        );
        assert!(
            host.create(intent(A, on(kind, plain()))).await.is_err(),
            "deleted identity was reused"
        );
    }
}

#[tokio::test]
async fn resync_finds_a_missed_exit_without_desired_revision_or_status_storms() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        runtime.disappear(&before.runtime.unwrap().id); // deliberately no event
        assert!(host.controller_keys().unwrap().iter().any(|id| id == A));
        for id in host.controller_keys().unwrap() {
            host.reconcile(&id).await.unwrap();
        }
        let restored = assert_running(&host, &runtime, A);
        assert_eq!(restored.generation, before.generation);
        assert_eq!(restored.revision, before.revision);
        assert!(restored.status_version > before.status_version);
        for _ in 0..5 {
            host.reconcile(A).await.unwrap();
        }
        let stable = assert_running(&host, &runtime, A);
        assert_eq!(stable.generation, restored.generation);
        assert_eq!(
            stable.status_version, restored.status_version,
            "unchanged observation republished status"
        );
        assert_eq!(runtime.launches(), 2);
    }
}

/// Unlike the pass-level cases, this exercises the actual controller driver:
/// after the completed Create RPC, an exit hint alone must launch replacement.
#[tokio::test]
async fn exit_after_command_completion_automatically_recovers_without_another_rpc() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        let old = before.runtime.unwrap().id;
        let working = before.working.unwrap();
        h.storage.write_marker(&working, "automatic", "retained");
        let first_pass = FakeBoundary::new();
        *runtime.observe_boundary.lock().unwrap() = Some(first_pass.clone());
        let shared = Arc::new(tokio::sync::Mutex::new(host));
        let controller = crate::controller::Controller::start(shared.clone());
        first_pass.entered().await;
        first_pass.release();
        drop(bounded("sandbox worker drain", controller.lock_sandbox(A)).await); // startup rescan finished
        let replacement = FakeBoundary::new();
        *runtime.launch_boundary.lock().unwrap() = Some(replacement.clone());
        runtime.exit(&old);
        // The periodic scan is 10s away; this must be the exit event path.
        tokio::time::timeout(Duration::from_secs(1), replacement.entered())
            .await
            .expect("exit event did not trigger automatic replacement");
        replacement.release();
        drop(bounded("sandbox worker drain", controller.lock_sandbox(A)).await);
        let host = shared.lock().await;
        let after = assert_running(&host, &runtime, A);
        assert_ne!(after.runtime.unwrap().id, old);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage
                .marker(after.working.as_ref().unwrap(), "automatic")
                .as_deref(),
            Some("retained")
        );
        drop(host);
        bounded("controller shutdown", controller.shutdown()).await;
    }
}

#[tokio::test]
async fn actual_periodic_controller_resync_recovers_when_no_exit_notification_was_sent() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        let old = before.runtime.unwrap().id;
        let first_pass = FakeBoundary::new();
        *runtime.observe_boundary.lock().unwrap() = Some(first_pass.clone());
        let shared = Arc::new(tokio::sync::Mutex::new(host));
        let controller = crate::controller::Controller::start(shared.clone());
        first_pass.entered().await;
        first_pass.release();
        drop(bounded("sandbox worker drain", controller.lock_sandbox(A)).await);
        let replacement = FakeBoundary::new();
        *runtime.launch_boundary.lock().unwrap() = Some(replacement.clone());
        runtime.disappear(&old); // no broadcast and no enqueue
        // Await the real 10s controller tick. ConnectRPC derives deadlines from
        // std::Instant and converts them to Tokio instants, so advancing Tokio
        // time would permanently offset later readiness deadlines even after
        // resume(). Pure scheduler tests cover the exact virtual-time interval.
        tokio::time::timeout(Duration::from_secs(15), replacement.entered())
            .await
            .expect("periodic scan did not recover a missed exit");
        replacement.release();
        drop(bounded("sandbox worker drain", controller.lock_sandbox(A)).await);
        let host = shared.lock().await;
        let after = assert_running(&host, &runtime, A);
        assert_ne!(after.runtime.unwrap().id, old);
        assert_eq!(after.generation, before.generation);
        assert_eq!(runtime.live().len(), 1);
        drop(host);
        bounded("controller shutdown", controller.shutdown()).await;
    }
}

#[tokio::test]
async fn absent_paused_target_is_explicitly_unsatisfied_and_never_silently_booted() {
    for kind in [GVISOR, FIRECRACKER] {
        for reopened in [false, true] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = backend(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            host.lifecycle_converged("pause", A, "", None)
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let working = before.working.unwrap();
            h.storage.write_marker(&working, "paused", "retained");
            runtime.disappear(&before.runtime.unwrap().id);
            if reopened {
                drop(host);
                host = h.host(BOTH);
                host.recover().await.unwrap();
                assert_eq!(
                    host.find(A).unwrap().state,
                    "unsatisfied",
                    "startup hid lost paused RAM"
                );
            }
            for _ in 0..3 {
                assert!(host.reconcile(A).await.is_err());
                let after = host.find(A).unwrap();
                assert_eq!(after.desired_execution, DesiredExecution::Paused);
                assert_eq!(after.state, "unsatisfied");
                assert_eq!(after.ready_reason, "PausedMemoryLost");
                assert!(!after.ready && !after.admits());
                assert_eq!(after.generation, before.generation);
                let public = host.get(A).unwrap();
                assert_eq!(
                    public.state.as_known(),
                    Some(pb::SandboxState::SANDBOX_STATE_UNSATISFIED)
                );
                assert_eq!(
                    public.spec.execution.as_known(),
                    Some(pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED)
                );
                let status = public.status.as_option().unwrap();
                assert_eq!(
                    status.phase.as_known(),
                    Some(pb::SandboxState::SANDBOX_STATE_UNSATISFIED)
                );
                let ready = status
                    .conditions
                    .iter()
                    .find(|c| c.r#type == "Ready")
                    .unwrap();
                assert_eq!(
                    ready.status.as_known(),
                    Some(pb::ConditionStatus::CONDITION_STATUS_FALSE)
                );
                assert_eq!(ready.reason, "PausedMemoryLost");
                assert_eq!(ready.observed_generation, after.generation);
            }
            assert_eq!(
                runtime.launches(),
                1,
                "booted solely to satisfy a vanished pause"
            );
            assert_eq!(runtime.writer_overlap_count(), 0);
            assert_eq!(
                h.storage.marker(&working, "paused").as_deref(),
                Some("retained")
            );
        }
    }
}

#[tokio::test]
async fn request_replay_checks_original_intent_before_current_cas_and_status_does_not_change_cas() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let before = host.find(A).unwrap();
    let revision = before.revision;
    let generation = before.generation;
    let request = new_uuid();
    host.lifecycle("pause", A, &request, Some(revision))
        .await
        .unwrap();
    let accepted = host.find(A).unwrap().revision;
    assert_eq!(accepted, revision + 1);
    assert_eq!(host.find(A).unwrap().generation, generation + 1);
    host.lifecycle("pause", A, &request, Some(revision))
        .await
        .unwrap();
    assert_eq!(
        host.find(A).unwrap().revision,
        accepted,
        "replay accepted new intent"
    );
    assert_eq!(host.find(A).unwrap().generation, generation + 1);
    assert_eq!(
        code_of(
            &host
                .lifecycle("start", A, &request, Some(revision))
                .await
                .unwrap_err()
        ),
        Code::Aborted
    );
    assert_eq!(
        code_of(
            &host
                .lifecycle("pause", A, &request, Some(accepted))
                .await
                .unwrap_err()
        ),
        Code::Aborted
    );
    host.reconcile(A).await.unwrap();
    let completed = host.catalog.operation(&request).unwrap().unwrap();
    assert_eq!(completed.state, "completed");
    host.lifecycle("pause", A, &request, Some(revision))
        .await
        .unwrap();
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        completed
    );
    let stale = new_uuid();
    assert_eq!(
        code_of(
            &host
                .lifecycle("start", A, &stale, Some(revision))
                .await
                .unwrap_err()
        ),
        Code::Aborted
    );
    let rejected = host.catalog.operation(&stale).unwrap().unwrap();
    assert_eq!(rejected.state, "failed");
    assert_eq!(rejected.error_code.as_deref(), Some("aborted"));
    for _ in 0..3 {
        host.reconcile(A).await.unwrap();
    }
    assert_eq!(
        host.find(A).unwrap().revision,
        accepted,
        "status observation changed CAS epoch"
    );
    host.lifecycle("start", A, &new_uuid(), Some(accepted))
        .await
        .unwrap();
    host.reconcile(A).await.unwrap();
    host.lifecycle("pause", A, &request, Some(revision))
        .await
        .unwrap();
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        completed,
        "terminal replay was rewritten"
    );
}

/// A worker is held at a primitive boundary, not by a sleep. Another Host
/// connection can durably accept the opposite command while work is in flight.
#[tokio::test]
async fn concurrent_start_and_suspend_converge_to_the_latest_accepted_generation() {
    for latest in ["start", "suspend"] {
        let mut h = Harness::new();
        let mut host = h.host("{}");
        host.create_converged(intent(A, plain())).await.unwrap();
        let first = if latest == "suspend" {
            host.lifecycle_converged("suspend", A, "", None)
                .await
                .unwrap();
            "start"
        } else {
            "suspend"
        };
        let first_request = new_uuid();
        host.lifecycle(first, A, &first_request, None)
            .await
            .unwrap();
        let boundary = FakeBoundary::new();
        if first == "start" {
            *h.runtime.launch_boundary.lock().unwrap() = Some(boundary.clone());
        } else {
            *h.runtime.observe_boundary.lock().unwrap() = Some(boundary.clone());
        }
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await;
        let latest_request = new_uuid();
        host.lifecycle(latest, A, &latest_request, None)
            .await
            .unwrap();
        let generation = host.find(A).unwrap().generation;
        boundary.release();
        let _ = bounded("reconciliation task", pass).await.unwrap();
        for _ in 0..3 {
            host.reconcile(A).await.unwrap();
        }
        let after = host.find(A).unwrap();
        assert_eq!(after.generation, generation);
        assert_eq!(after.observed_generation, generation);
        let superseded = host.catalog.operation(&first_request).unwrap().unwrap();
        assert_eq!(superseded.state, "failed");
        assert_eq!(superseded.error_code.as_deref(), Some("aborted"));
        assert!(superseded.error.as_ref().unwrap().contains(&latest_request));
        assert_eq!(
            host.catalog
                .operation(&latest_request)
                .unwrap()
                .unwrap()
                .state,
            "completed"
        );
        assert_eq!(
            h.runtime.writer_overlap_count(),
            0,
            "supersession briefly overlapped writers"
        );
        if latest == "start" {
            assert_running(&host, &h.runtime, A);
            assert_eq!(h.runtime.live().len(), 1);
        } else {
            assert_eq!(after.desired_execution, DesiredExecution::Suspended);
            assert_eq!(after.state, "suspended");
            assert!(after.runtime.is_none());
            assert!(h.runtime.live().is_empty());
        }
    }
}

#[tokio::test]
async fn delayed_running_observation_cannot_publish_ready_for_newer_suspend_intent() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let boundary = FakeBoundary::new();
    *h.runtime.observe_boundary.lock().unwrap() = Some(boundary.clone());
    let mut observer = host.fork().unwrap();
    let pass = tokio::spawn(async move { observer.reconcile(A).await });
    boundary.entered().await; // Running has already been sampled by the fake.
    host.lifecycle("suspend", A, "", None).await.unwrap();
    let generation = host.find(A).unwrap().generation;
    boundary.release();
    let _ = bounded("reconciliation task", pass).await.unwrap();
    let after = host.find(A).unwrap();
    assert_eq!(after.desired_execution, DesiredExecution::Suspended);
    assert_eq!(after.generation, generation);
    assert!(
        !after.admits(),
        "old observation reopened admission for newer intent"
    );
    host.reconcile(A).await.unwrap();
    assert_eq!(host.find(A).unwrap().state, "suspended");
}

#[tokio::test]
async fn suspend_retries_fenced_teardown_checkpoint_and_working_retirement_faults() {
    for fault in [
        "teardown",
        "checkpoint-before",
        "checkpoint-after",
        "retire-working",
    ] {
        let mut h = Harness::new();
        let mut host = h.host("{}");
        host.create_converged(intent(A, plain())).await.unwrap();
        let working = host.find(A).unwrap().working.unwrap();
        h.storage.write_marker(&working, "fault", fault);
        let request = new_uuid();
        host.lifecycle("suspend", A, &request, None).await.unwrap();
        match fault {
            "teardown" => h.runtime.fail_delete.store(true, Ordering::SeqCst),
            "checkpoint-before" => h.storage.fail_checkpoint.store(true, Ordering::SeqCst),
            "checkpoint-after" => h
                .storage
                .fail_checkpoint_after_write
                .store(true, Ordering::SeqCst),
            "retire-working" => h.storage.fail_delete_working.store(true, Ordering::SeqCst),
            _ => unreachable!(),
        }
        assert!(host.reconcile(A).await.is_err(), "{fault}");
        let pending = host.find(A).unwrap();
        assert_eq!(pending.desired_execution, DesiredExecution::Suspended);
        assert!(!pending.admits());
        assert_pending(&host, &request);
        assert_eq!(h.storage.marker(&working, "fault").as_deref(), Some(fault));
        h.runtime.fail_delete.store(false, Ordering::SeqCst);
        h.storage.fail_checkpoint.store(false, Ordering::SeqCst);
        h.storage
            .fail_checkpoint_after_write
            .store(false, Ordering::SeqCst);
        h.storage.fail_delete_working.store(false, Ordering::SeqCst);
        host.reconcile(A).await.unwrap();
        assert_eq!(host.find(A).unwrap().state, "suspended");
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "completed"
        );
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let after = assert_running(&host, &h.runtime, A);
        assert_eq!(
            h.storage
                .marker(after.working.as_ref().unwrap(), "fault")
                .as_deref(),
            Some(fault)
        );
    }
}

#[tokio::test]
async fn launch_retry_reclaims_uncertain_planned_incarnation_without_losing_latest_working_set() {
    for kind in [GVISOR, FIRECRACKER] {
        for spawned in [false, true] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = backend(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let working = before.working.unwrap();
            h.storage.write_marker(&working, "launch", "latest");
            runtime.disappear(&before.runtime.unwrap().id);
            let request = new_uuid();
            host.lifecycle("start", A, &request, None).await.unwrap();
            runtime.fail_launch.store(!spawned, Ordering::SeqCst);
            runtime
                .fail_launch_after_spawn
                .store(spawned, Ordering::SeqCst);
            assert!(host.reconcile(A).await.is_err());
            assert_pending(&host, &request);
            assert!(!host.find(A).unwrap().admits());
            assert_eq!(
                h.storage.marker(&working, "launch").as_deref(),
                Some("latest")
            );
            runtime.fail_launch.store(false, Ordering::SeqCst);
            runtime
                .fail_launch_after_spawn
                .store(false, Ordering::SeqCst);
            host.reconcile(A).await.unwrap();
            let after = assert_running(&host, &runtime, A);
            assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
            assert_eq!(
                h.storage
                    .marker(after.working.as_ref().unwrap(), "launch")
                    .as_deref(),
                Some("latest")
            );
            assert_eq!(
                runtime.live().len(),
                1,
                "uncertain launch leaked a live incarnation"
            );
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap().state,
                "completed"
            );
        }
    }
}

#[tokio::test]
async fn startup_replacement_retains_the_current_working_set_and_durable_running_target() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = backend(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let before = assert_running(&host, &runtime, A);
        let working = before.working.unwrap();
        let old = before.runtime.unwrap().id;
        h.storage
            .write_marker(&working, "restart", "after-checkpoint");
        drop(host);
        let mut host = h.host(BOTH);
        host.recover().await.unwrap();
        let recovered = host.find(A).unwrap();
        assert_eq!(recovered.desired_execution, DesiredExecution::Running);
        assert_eq!(recovered.generation, before.generation);
        assert!(!recovered.admits());
        assert!(!runtime.live().contains(&old));
        host.reconcile(A).await.unwrap();
        let after = assert_running(&host, &runtime, A);
        assert_ne!(after.runtime.unwrap().id, old);
        assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage
                .marker(after.working.as_ref().unwrap(), "restart")
                .as_deref(),
            Some("after-checkpoint")
        );
    }
}

#[tokio::test]
async fn missing_current_working_set_is_a_recovery_failure_not_permission_to_clone_an_old_checkpoint()
 {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let before = host.find(A).unwrap();
    h.runtime.disappear(&before.runtime.unwrap().id);
    h.storage
        .delete_working(before.working.as_ref().unwrap())
        .await
        .unwrap();
    let launches = h.runtime.launches();
    assert!(host.reconcile(A).await.is_err());
    let after = host.find(A).unwrap();
    assert_eq!(after.desired_execution, DesiredExecution::Running);
    assert!(!after.admits());
    assert_eq!(
        h.runtime.launches(),
        launches,
        "rolled back after losing the current working set"
    );
}

#[tokio::test]
async fn disabled_runtime_sandboxes_can_reconcile_reserved_and_delete() {
    for (disabled_config, kind) in [
        ("{}", FIRECRACKER),
        (
            r#"{"runsc": null, "firecracker": {}, "runtime": "firecracker"}"#,
            GVISOR,
        ),
    ] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        host.reserve(intent(B, on(kind, plain()))).await.unwrap();
        drop(host);

        let mut host = h.host(disabled_config);
        host.recover().await.unwrap();
        // Reserved sandbox without an incarnation reconciles cleanly.
        host.reconcile(B).await.unwrap();
        assert_eq!(host.find(B).unwrap().state, "reserved");

        // Starting the disabled runtime's suspended sandbox is still refused.
        let err = host
            .lifecycle("start", A, &new_uuid(), None)
            .await
            .unwrap_err();
        assert_eq!(code_of(&err), Code::FailedPrecondition);

        // Deleting both suspended and reserved sandboxes succeeds and frees names/storage.
        host.delete(A).await.unwrap();
        host.reconcile(A).await.unwrap();
        assert_eq!(host.find(A).unwrap().state, "deleted");
        assert!(host.gates.id_of(A).is_none());

        host.delete(B).await.unwrap();
        host.reconcile(B).await.unwrap();
        assert_eq!(host.find(B).unwrap().state, "deleted");
        assert!(host.gates.id_of(B).is_none());
    }
}

#[tokio::test]
async fn refused_lifecycle_command_leaves_no_pending_operation_and_replays_failed() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.reserve(intent(A, plain())).await.unwrap();
    let request = new_uuid();
    let err = host
        .lifecycle("start", A, &request, Some(1))
        .await
        .unwrap_err();
    assert_eq!(code_of(&err), Code::FailedPrecondition);
    assert!(host.catalog.pending_operations().unwrap().is_empty());
    let recorded = host.catalog.operation(&request).unwrap().unwrap();
    assert_eq!(recorded.state, "failed");
    assert_eq!(recorded.error_code.as_deref(), Some("failed_precondition"));
    let replay_err = host
        .lifecycle("start", A, &request, Some(1))
        .await
        .unwrap_err();
    assert_eq!(code_of(&replay_err), Code::FailedPrecondition);
}
