//! A successful delete command is not proof that the exact writer is absent.
//! Inject evidence only after the command succeeded, at the Host proof boundary.
use super::*;

const FULL_BOTH: &str = r#"{"firecracker":{},"network":{"full":true,"dns":["192.168.1.1"]}}"#;

fn non_absent_evidence() -> [RuntimeObservation; 3] {
    [
        RuntimeObservation::Running,
        RuntimeObservation::Unknown {
            reason: "owned cgroup inventory unreadable after delete".into(),
        },
        RuntimeObservation::IdentityMismatch {
            reason: "runtime path replaced after delete".into(),
        },
    ]
}

fn assert_not_publicly_ready(host: &Host) {
    let public = host.get(A).unwrap();
    let ready = public
        .status
        .conditions
        .iter()
        .find(|condition| condition.r#type == "Ready")
        .unwrap();
    assert_ne!(
        ready.status.as_known(),
        Some(pb::ConditionStatus::CONDITION_STATUS_TRUE)
    );
}

#[tokio::test]
async fn startup_delete_success_requires_absent_proof_before_forgetting_runtime_or_lease() {
    for kind in [GVISOR, FIRECRACKER] {
        for observation in non_absent_evidence() {
            let mut h = Harness::new();
            let mut host = h.host(FULL_BOTH);
            let runtime = if kind == FIRECRACKER {
                h.vm.clone()
            } else {
                h.runtime.clone()
            };
            host.create_converged(intent(A, on(kind, full())))
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let incarnation = before.runtime.as_ref().unwrap().id.clone();
            let working = before.working.clone().unwrap();
            h.storage
                .write_marker(&working, "proof", "startup-current-files");
            let lease: Lease = host
                .catalog
                .record("leases", &incarnation)
                .unwrap()
                .unwrap();
            let storage = h.storage.calls();
            let boundary = FakeBoundary::new();
            *runtime.delete_after.lock().unwrap() = Some(boundary.clone());
            let mut recovering = host.fork().unwrap();
            let pass = tokio::spawn(async move { recovering.recover().await });
            boundary.entered().await; // delete returned success except for this response gate.
            runtime.observe_as(&incarnation, observation);
            boundary.release();
            bounded("startup absence proof", pass)
                .await
                .unwrap()
                .unwrap();
            let blocked = host.find(A).unwrap();
            assert_eq!(blocked.desired_execution, DesiredExecution::Running);
            assert_eq!(blocked.state, "recovery_required");
            assert_eq!(blocked.ready_reason, "StartupTeardownUnknown");
            assert!(!blocked.admits());
            assert!(blocked.fence.is_some() && blocked.controller_error.is_some());
            assert_eq!(blocked.runtime.as_ref().unwrap().id, incarnation);
            assert_eq!(
                blocked.planned_runtime.as_deref(),
                Some(incarnation.as_str())
            );
            assert_eq!(blocked.working.as_ref().unwrap().uuid, working.uuid);
            assert_eq!(blocked.generation, before.generation);
            assert_eq!(blocked.revision, before.revision);
            assert_eq!(
                runtime.launches(),
                1,
                "unproven teardown launched a replacement"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "unproven teardown sealed/deleted working files"
            );
            let retained: Lease = host
                .catalog
                .record("leases", &incarnation)
                .unwrap()
                .unwrap();
            assert_eq!(retained.address, lease.address);
            assert_not_publicly_ready(&host);
            runtime.observations.lock().unwrap().remove(&incarnation);
            host.recover().await.unwrap();
            assert!(
                host.catalog
                    .record::<Lease>("leases", &incarnation)
                    .unwrap()
                    .is_none()
            );
            host.reconcile(A).await.unwrap();
            let after = host.find(A).unwrap();
            assert!(after.admits());
            assert_ne!(after.runtime.as_ref().unwrap().id, incarnation);
            assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
            assert_eq!(
                h.storage.marker(&working, "proof").as_deref(),
                Some("startup-current-files")
            );
            assert_eq!(runtime.writer_overlap_count(), 0);
        }
    }
}

#[tokio::test]
async fn delete_and_both_replacement_cleanup_paths_require_fresh_absence_before_releasing_ownership()
 {
    for kind in [GVISOR, FIRECRACKER] {
        for path in ["delete", "recorded-absent", "planned-without-handle"] {
            for observation in non_absent_evidence() {
                let mut h = Harness::new();
                let mut host = h.host(FULL_BOTH);
                let runtime = if kind == FIRECRACKER {
                    h.vm.clone()
                } else {
                    h.runtime.clone()
                };
                let named = |id: &str| {
                    let mut value = intent(id, on(kind, full()));
                    value.name = "proof-owner".into();
                    value
                };
                let request = if path == "planned-without-handle" {
                    host.create(named(A)).await.unwrap();
                    runtime
                        .fail_launch_after_spawn
                        .store(true, Ordering::SeqCst);
                    assert!(host.reconcile(A).await.is_err());
                    runtime
                        .fail_launch_after_spawn
                        .store(false, Ordering::SeqCst);
                    assert!(host.find(A).unwrap().runtime.is_none());
                    operation_id("create", A)
                } else {
                    host.create_converged(named(A)).await.unwrap();
                    if path == "delete" {
                        host.delete(A).await.unwrap();
                        operation_id("delete", A)
                    } else {
                        let request = new_uuid();
                        host.lifecycle("start", A, &request, None).await.unwrap();
                        request
                    }
                };
                let accepted = host.find(A).unwrap();
                let incarnation = accepted.planned_runtime.as_ref().unwrap().clone();
                let working = accepted.working.as_ref().unwrap().clone();
                h.storage
                    .write_marker(&working, "proof", "must-survive-unproven-cleanup");
                let lease: Lease = host
                    .catalog
                    .record("leases", &incarnation)
                    .unwrap()
                    .unwrap();
                let storage = h.storage.calls();
                let launches = runtime.launches();
                if path == "recorded-absent" {
                    // The first probe sees a known recorded handle as Absent;
                    // its post-delete proof is a distinct observation below.
                    runtime.disappear(&incarnation);
                } else if path == "planned-without-handle" {
                    assert!(runtime.live().contains(&incarnation));
                }
                let boundary = FakeBoundary::new();
                *runtime.delete_after.lock().unwrap() = Some(boundary.clone());
                let mut worker = host.fork().unwrap();
                let pass = tokio::spawn(async move { worker.reconcile(A).await });
                boundary.entered().await;
                runtime.observe_as(&incarnation, observation);
                boundary.release();
                assert!(
                    bounded("replacement/deletion absence proof", pass)
                        .await
                        .unwrap()
                        .is_err()
                );
                let blocked = host.find(A).unwrap();
                assert_eq!(blocked.desired_execution, accepted.desired_execution);
                assert_eq!(blocked.generation, accepted.generation);
                assert_eq!(blocked.revision, accepted.revision);
                assert_eq!(
                    blocked.write_epoch, accepted.write_epoch,
                    "unproven cleanup admitted a writer"
                );
                assert_eq!(
                    blocked.runtime.as_ref().map(|runtime| &runtime.id),
                    accepted.runtime.as_ref().map(|runtime| &runtime.id)
                );
                assert_eq!(
                    blocked.planned_runtime.as_deref(),
                    Some(incarnation.as_str())
                );
                assert_eq!(blocked.working.as_ref().unwrap().uuid, working.uuid);
                assert_eq!(blocked.planned_working, accepted.planned_working);
                assert_eq!(blocked.checkpoint, accepted.checkpoint);
                assert!(!blocked.admits());
                assert!(blocked.live() && blocked.fence.is_some());
                assert_eq!(
                    host.catalog.operation(&request).unwrap().unwrap().state,
                    "pending"
                );
                assert_eq!(
                    runtime.launches(),
                    launches,
                    "unverified cleanup launched another writer"
                );
                assert_eq!(
                    h.storage.calls(),
                    storage,
                    "unverified cleanup deleted/cloned/sealed files"
                );
                assert_eq!(
                    h.storage.working.lock().unwrap()[&working.id].uuid,
                    working.uuid
                );
                assert_eq!(
                    h.storage.marker(&working, "proof").as_deref(),
                    Some("must-survive-unproven-cleanup")
                );
                let retained: Lease = host
                    .catalog
                    .record("leases", &incarnation)
                    .unwrap()
                    .unwrap();
                assert_eq!(retained.address, lease.address);
                assert_eq!(
                    h.tools.as_ref().unwrap().tools.lock().unwrap().ports.len(),
                    1,
                    "released the network port before proof"
                );
                assert_eq!(host.gates.id_of("proof-owner").as_deref(), Some(A));
                assert_eq!(
                    code_of(&host.reserve(named(B)).await.unwrap_err()),
                    Code::AlreadyExists
                );
                assert_not_publicly_ready(&host);
                runtime.observations.lock().unwrap().remove(&incarnation);
                host.reconcile(A).await.unwrap();
                assert_eq!(
                    host.catalog.operation(&request).unwrap().unwrap().state,
                    "completed"
                );
                assert!(
                    host.catalog
                        .record::<Lease>("leases", &incarnation)
                        .unwrap()
                        .is_none()
                );
                if path == "delete" {
                    assert_eq!(host.find(A).unwrap().state, "deleted");
                    assert!(!h.storage.working.lock().unwrap().contains_key(&working.id));
                    assert!(host.gates.id_of("proof-owner").is_none());
                    assert_eq!(runtime.launches(), launches);
                    assert_eq!(
                        code_of(&host.create(named(A)).await.unwrap_err()),
                        Code::AlreadyExists
                    );
                    host.reserve(named(B)).await.unwrap();
                    assert_eq!(host.gates.id_of("proof-owner").as_deref(), Some(B));
                } else {
                    let running = host.find(A).unwrap();
                    assert!(running.admits());
                    assert_ne!(running.runtime.as_ref().unwrap().id, incarnation);
                    assert_eq!(running.working.as_ref().unwrap().uuid, working.uuid);
                    assert_eq!(
                        h.storage.marker(&working, "proof").as_deref(),
                        Some("must-survive-unproven-cleanup")
                    );
                    assert_eq!(runtime.launches(), launches + 1);
                    assert_eq!(host.gates.id_of("proof-owner").as_deref(), Some(A));
                }
                assert_eq!(runtime.writer_overlap_count(), 0);
                assert_eq!(runtime.writer_peak(&working.id), 1);
            }
        }
    }
}

#[tokio::test]
async fn suspend_delete_success_cannot_seal_or_complete_before_an_absent_observation() {
    for kind in [GVISOR, FIRECRACKER] {
        for observation in non_absent_evidence() {
            let mut h = Harness::new();
            let mut host = h.host(FULL_BOTH);
            let runtime = if kind == FIRECRACKER {
                h.vm.clone()
            } else {
                h.runtime.clone()
            };
            host.create_converged(intent(A, on(kind, full())))
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let incarnation = before.runtime.as_ref().unwrap().id.clone();
            let working = before.working.clone().unwrap();
            h.storage
                .write_marker(&working, "proof", "suspend-current-files");
            let lease: Lease = host
                .catalog
                .record("leases", &incarnation)
                .unwrap()
                .unwrap();
            let request = new_uuid();
            host.lifecycle("suspend", A, &request, None).await.unwrap();
            let accepted = host.find(A).unwrap();
            let storage = h.storage.calls();
            let boundary = FakeBoundary::new();
            *runtime.delete_after.lock().unwrap() = Some(boundary.clone());
            let mut worker = host.fork().unwrap();
            let pass = tokio::spawn(async move { worker.reconcile(A).await });
            boundary.entered().await;
            runtime.observe_as(&incarnation, observation);
            boundary.release();
            assert!(
                bounded("suspend absence proof", pass)
                    .await
                    .unwrap()
                    .is_err()
            );
            let blocked = host.find(A).unwrap();
            assert_eq!(blocked.desired_execution, DesiredExecution::Suspended);
            assert_eq!(blocked.generation, accepted.generation);
            assert_eq!(blocked.revision, accepted.revision);
            assert_eq!(blocked.runtime.as_ref().unwrap().id, incarnation);
            assert_eq!(
                blocked.planned_runtime.as_deref(),
                Some(incarnation.as_str())
            );
            assert_eq!(blocked.working.as_ref().unwrap().uuid, working.uuid);
            assert!(blocked.checkpoint.is_none());
            assert!(!blocked.admits());
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap().state,
                "pending"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "suspension sealed/deleted files before writer exclusion"
            );
            let retained: Lease = host
                .catalog
                .record("leases", &incarnation)
                .unwrap()
                .unwrap();
            assert_eq!(retained.address, lease.address);
            assert_eq!(runtime.launches(), 1);
            assert_not_publicly_ready(&host);
            runtime.observations.lock().unwrap().remove(&incarnation);
            host.reconcile(A).await.unwrap();
            assert_eq!(host.find(A).unwrap().state, "suspended");
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap().state,
                "completed"
            );
            assert!(
                host.catalog
                    .record::<Lease>("leases", &incarnation)
                    .unwrap()
                    .is_none()
            );
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let after = host.find(A).unwrap();
            assert!(after.admits());
            assert_eq!(
                h.storage
                    .marker(after.working.as_ref().unwrap(), "proof")
                    .as_deref(),
                Some("suspend-current-files")
            );
            assert_eq!(runtime.writer_overlap_count(), 0);
        }
    }
}

#[tokio::test]
async fn startup_working_set_error_isolates_affected_sandbox_instead_of_aborting_daemon() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    host.create_converged(intent(B, plain())).await.unwrap();

    // Simulate a sandbox whose planned working set exists but fails discovery
    // during startup recovery (e.g. an identity error on one sandbox).
    let mut broken = host.find(A).unwrap();
    let planned_working = broken.working.take().unwrap().id;
    broken.planned_working = Some(planned_working.clone());
    host.save(&broken).unwrap();
    h.storage
        .fail_discover_working
        .lock()
        .unwrap()
        .insert(planned_working.clone());

    let healthy_incarnation = host.find(B).unwrap().runtime.unwrap().id;
    drop(host);

    let mut recovering = h.host("{}");
    recovering.recover().await.unwrap();

    let after_a = recovering.find(A).unwrap();
    assert_eq!(after_a.state, "recovery_required");
    assert_eq!(after_a.ready_reason, "StartupWorkingSetUnknown");
    assert!(
        after_a
            .controller_error
            .as_deref()
            .is_some_and(|e| e.contains("startup working-set recovery"))
    );
    assert!(after_a.runtime.is_none());

    // Other sandboxes still had their incarnations torn down and can recover.
    assert!(!h.runtime.live().contains(&healthy_incarnation));
    recovering.reconcile(B).await.unwrap();
    assert!(recovering.find(B).unwrap().admits());

    // Once the working set recovers, A can also reconcile normally.
    h.storage
        .fail_discover_working
        .lock()
        .unwrap()
        .remove(&planned_working);
    recovering.reconcile(A).await.unwrap();
    assert!(recovering.find(A).unwrap().admits());
}

#[tokio::test]
async fn startup_network_release_error_isolates_affected_sandbox_instead_of_aborting_daemon() {
    let mut h = Harness::new();
    let mut host = h.host(FULL_BOTH);
    host.create_converged(intent(A, on(GVISOR, full())))
        .await
        .unwrap();
    host.create_converged(intent(B, on(GVISOR, full())))
        .await
        .unwrap();

    let broken_incarnation = host.find(A).unwrap().runtime.unwrap().id;
    let healthy_incarnation = host.find(B).unwrap().runtime.unwrap().id;
    assert!(
        host.catalog
            .record::<Lease>("leases", &broken_incarnation)
            .unwrap()
            .is_some()
    );
    h.fail_release_network
        .lock()
        .unwrap()
        .insert(broken_incarnation.clone());
    drop(host);

    let mut recovering = h.host(FULL_BOTH);
    recovering.recover().await.unwrap();

    let after_a = recovering.find(A).unwrap();
    assert_eq!(after_a.state, "recovery_required");
    assert_eq!(after_a.ready_reason, "StartupTeardownUnknown");
    assert!(
        after_a
            .controller_error
            .as_deref()
            .is_some_and(|e| e.contains("startup network release"))
    );
    assert_eq!(
        after_a.runtime.as_ref().map(|r| r.id.as_str()),
        Some(broken_incarnation.as_str())
    );
    assert!(!after_a.admits());
    assert!(
        recovering
            .catalog
            .record::<Lease>("leases", &broken_incarnation)
            .unwrap()
            .is_some()
    );

    // Other sandboxes still had their incarnations torn down and can recover.
    assert!(!h.runtime.live().contains(&healthy_incarnation));
    recovering.reconcile(B).await.unwrap();
    assert!(recovering.find(B).unwrap().admits());

    // Once network release succeeds, A releases the old lease and reconciles normally.
    h.fail_release_network
        .lock()
        .unwrap()
        .remove(&broken_incarnation);
    recovering.reconcile(A).await.unwrap();
    assert!(recovering.find(A).unwrap().admits());
    assert!(
        recovering
            .catalog
            .record::<Lease>("leases", &broken_incarnation)
            .unwrap()
            .is_none()
    );
}
