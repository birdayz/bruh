//! Modern progress is recovered from a closed catalog, never by retrying only
//! the original Host. Primitive gates model a process loss after durable plans
//! but before a successful primitive's result can be published.
use super::*;
use crate::records::DesiredExecution;

const REOPEN_BOTH: &str = r#"{"firecracker":{}}"#;
const REOPEN_NAME: &str = "reopen-source";

fn reopen_backend(h: &Harness, kind: i32) -> Arc<FakeRuntime> {
    if kind == FIRECRACKER {
        h.vm.clone()
    } else {
        h.runtime.clone()
    }
}

fn named_intent(id: &str, kind: i32, name: &str) -> Intent {
    Intent {
        name: name.into(),
        ..intent(id, on(kind, plain()))
    }
}

fn assert_durable_command(host: &Host, accepted: &SandboxRecord, request: &str, state: &str) {
    let record = host.find(&accepted.id).unwrap();
    assert_eq!(record.id, accepted.id);
    assert_eq!(record.name, accepted.name);
    assert_eq!(record.desired_execution, accepted.desired_execution);
    assert_eq!(record.generation, accepted.generation);
    assert_eq!(record.revision, accepted.revision);
    let operation = host.catalog.operation(request).unwrap().unwrap();
    assert_eq!(operation.id, request);
    assert_eq!(operation.state, state);
    assert_eq!(operation.generation, accepted.generation);
    if state == "pending" {
        assert_eq!(record.pending_operation.as_deref(), Some(request));
        assert!(!record.admits());
    }
}

fn assert_reopened_running(host: &Host, runtime: &FakeRuntime) -> SandboxRecord {
    let record = host.find(A).unwrap();
    assert_eq!(record.desired_execution, DesiredExecution::Running);
    assert_eq!(record.state, "running");
    assert!(record.admits(), "{record:?}");
    assert_eq!(record.observed_generation, record.generation);
    assert_eq!(
        runtime.live(),
        BTreeSet::from([record.runtime.as_ref().unwrap().id.clone()])
    );
    assert_eq!(runtime.writer_overlap_count(), 0);
    assert_eq!(runtime.writer_peak(&record.working.as_ref().unwrap().id), 1);
    record
}

fn assert_pinned(host: &Host, storage: &FakeStorage, snapshot: &pb::Snapshot, generation: &str) {
    assert_eq!(host.get_snapshot(&snapshot.id).unwrap().id, snapshot.id);
    let named: NamedSnapshot = host
        .catalog
        .record("snapshots", &snapshot.id)
        .unwrap()
        .unwrap();
    assert!(!named.deleted);
    assert_eq!(named.generation, generation);
    assert!(storage.has_checkpoint(generation));
    assert_eq!(
        storage.checkpoint_markers.lock().unwrap()[generation]["value"],
        "at-pinned-snapshot"
    );
    assert!(
        host.catalog
            .references(&generation_key(generation))
            .unwrap()
            .contains(&snapshot_key(&snapshot.id))
    );
}

/// An older named snapshot must survive every cleanup/replacement, while the
/// current writable identity contains a deliberately newer value.
async fn running_with_pinned_snapshot(
    h: &mut Harness,
    kind: i32,
) -> (Host, Arc<FakeRuntime>, pb::Snapshot, String) {
    let mut host = h.host(REOPEN_BOTH);
    let runtime = reopen_backend(h, kind);
    host.create_converged(named_intent(A, kind, REOPEN_NAME))
        .await
        .unwrap();
    let working = host.find(A).unwrap().working.unwrap();
    h.storage
        .write_marker(&working, "value", "at-pinned-snapshot");
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    let generation = host.find(A).unwrap().checkpoint.unwrap();
    let snapshot = host.create_snapshot(A, "reopen-kept").await.unwrap();
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let working = host.find(A).unwrap().working.unwrap();
    h.storage
        .write_marker(&working, "value", "newest-working-write");
    (host, runtime, snapshot, generation)
}

async fn interrupt_reconcile(mut host: Host, boundary: Arc<FakeBoundary>) {
    let pass = tokio::spawn(async move { host.reconcile(A).await });
    boundary.entered().await;
    pass.abort();
    let cancelled = bounded("interrupted reconciliation exits", pass)
        .await
        .unwrap_err();
    assert!(cancelled.is_cancelled(), "{cancelled}");
}

async fn interrupt_recovery(mut host: Host, boundary: Arc<FakeBoundary>) {
    let recovery = tokio::spawn(async move { host.recover().await });
    boundary.entered().await;
    recovery.abort();
    let cancelled = bounded("interrupted startup recovery exits", recovery)
        .await
        .unwrap_err();
    assert!(cancelled.is_cancelled(), "{cancelled}");
}

#[tokio::test]
async fn accepted_fresh_create_survives_two_reopens_before_its_first_pass() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let runtime = reopen_backend(&h, kind);
        let mut host = h.host(REOPEN_BOTH);
        host.create(named_intent(A, kind, REOPEN_NAME))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        let request = operation_id("create", A);
        assert_eq!(accepted.desired_execution, DesiredExecution::Running);
        assert_eq!(accepted.state, "reserved");
        assert!(!accepted.execution_started);
        assert!(accepted.working.is_none() && accepted.planned_working.is_none());
        assert!(accepted.planned_runtime.is_some());
        assert_eq!(runtime.launches(), 0);
        assert_durable_command(&host, &accepted, &request, "pending");
        drop(host);

        for _ in 0..2 {
            let mut reopened = h.host(REOPEN_BOTH);
            reopened.recover().await.unwrap();
            assert_durable_command(&reopened, &accepted, &request, "pending");
            assert!(runtime.live().is_empty());
            assert!(!reopened.find(A).unwrap().execution_started);
            drop(reopened);
        }

        let mut host = h.host(REOPEN_BOTH);
        host.recover().await.unwrap();
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(running.name.as_deref(), Some(REOPEN_NAME));
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_eq!(runtime.launches(), 1);
        let terminal = host.catalog.operation(&request).unwrap();
        // Replaying Create is the same permanent operation, not another launch
        // or command-acceptance revision after recovery.
        host.create(named_intent(A, kind, REOPEN_NAME))
            .await
            .unwrap();
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_eq!(host.catalog.operation(&request).unwrap(), terminal);
        assert_eq!(runtime.launches(), 1);
    }
}

#[tokio::test]
async fn suspended_source_start_without_a_prepared_clone_survives_two_startup_replacements() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(REOPEN_BOTH);
        let runtime = reopen_backend(&h, kind);
        host.create_converged(named_intent(A, kind, REOPEN_NAME))
            .await
            .unwrap();
        let working = host.find(A).unwrap().working.unwrap();
        h.storage
            .write_marker(&working, "value", "at-pinned-snapshot");
        let suspend = new_uuid();
        host.lifecycle("suspend", A, &suspend, None).await.unwrap();
        let boundary = FakeBoundary::new();
        *h.storage.clone_before.lock().unwrap() = Some(boundary.clone());
        interrupt_reconcile(host, boundary).await;

        let mut host = h.host(REOPEN_BOTH);
        let source = host.find(A).unwrap();
        assert_eq!(source.state, "suspended");
        assert!(source.working.is_none());
        assert!(source.prepared_generation.is_none());
        assert!(source.planned_working.is_some());
        assert!(
            h.storage
                .discover_working(source.planned_working.as_deref().unwrap())
                .await
                .unwrap()
                .is_none()
        );
        let generation = source.checkpoint.unwrap();
        let snapshot = host.create_snapshot(A, "reopen-kept").await.unwrap();
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        let accepted = host.find(A).unwrap();
        assert_eq!(
            host.catalog.operation(&suspend).unwrap().unwrap().state,
            "failed"
        );
        drop(host);

        for _ in 0..2 {
            let mut reopened = h.host(REOPEN_BOTH);
            reopened.recover().await.unwrap();
            assert_durable_command(&reopened, &accepted, &request, "pending");
            assert_pinned(&reopened, &h.storage, &snapshot, &generation);
            assert!(runtime.live().is_empty());
            drop(reopened);
        }

        let mut host = h.host(REOPEN_BOTH);
        host.recover().await.unwrap();
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(
            h.storage
                .marker(running.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("at-pinned-snapshot")
        );
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_pinned(&host, &h.storage, &snapshot, &generation);
    }
}

#[tokio::test]
async fn suspend_fault_progress_is_durable_across_reopen_and_repeated_recovery() {
    for kind in [GVISOR, FIRECRACKER] {
        for fault in [
            "teardown",
            "checkpoint-before",
            "checkpoint-after",
            "retire-working",
        ] {
            let mut h = Harness::new();
            let (mut host, runtime, snapshot, pinned) =
                running_with_pinned_snapshot(&mut h, kind).await;
            let working = host.find(A).unwrap().working.unwrap();
            let request = new_uuid();
            host.lifecycle("suspend", A, &request, None).await.unwrap();
            let accepted = host.find(A).unwrap();
            match fault {
                "teardown" => runtime.fail_delete.store(true, Ordering::SeqCst),
                "checkpoint-before" => h.storage.fail_checkpoint.store(true, Ordering::SeqCst),
                "checkpoint-after" => h
                    .storage
                    .fail_checkpoint_after_write
                    .store(true, Ordering::SeqCst),
                "retire-working" => h.storage.fail_delete_working.store(true, Ordering::SeqCst),
                _ => unreachable!(),
            }
            assert!(host.reconcile(A).await.is_err(), "{kind}/{fault}");
            let interrupted = host.find(A).unwrap();
            assert!(interrupted.runtime.is_some() || interrupted.working.is_some());
            assert_durable_command(&host, &accepted, &request, "pending");
            drop(host);

            for _ in 0..2 {
                let mut reopened = h.host(REOPEN_BOTH);
                reopened.recover().await.unwrap();
                assert_durable_command(&reopened, &accepted, &request, "pending");
                assert_eq!(
                    h.storage.marker(&working, "value").as_deref(),
                    Some("newest-working-write")
                );
                assert_pinned(&reopened, &h.storage, &snapshot, &pinned);
                assert!(runtime.live().is_empty());
                drop(reopened);
            }

            runtime.fail_delete.store(false, Ordering::SeqCst);
            h.storage.fail_checkpoint.store(false, Ordering::SeqCst);
            h.storage
                .fail_checkpoint_after_write
                .store(false, Ordering::SeqCst);
            h.storage.fail_delete_working.store(false, Ordering::SeqCst);
            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.reconcile(A).await.unwrap();
            assert_eq!(host.find(A).unwrap().state, "suspended", "{kind}/{fault}");
            assert_durable_command(&host, &accepted, &request, "completed");
            assert_pinned(&host, &h.storage, &snapshot, &pinned);
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let running = assert_reopened_running(&host, &runtime);
            assert_eq!(
                h.storage
                    .marker(running.working.as_ref().unwrap(), "value")
                    .as_deref(),
                Some("newest-working-write"),
                "{kind}/{fault}"
            );
        }
    }
}

#[tokio::test]
async fn suspend_successful_primitive_results_survive_crash_before_publication() {
    for kind in [GVISOR, FIRECRACKER] {
        for cut in [
            "checkpoint-before",
            "checkpoint-after",
            "retire-before",
            "retire-after",
            "clone-before",
            "clone-after",
        ] {
            let mut h = Harness::new();
            let (mut host, runtime, snapshot, pinned) =
                running_with_pinned_snapshot(&mut h, kind).await;
            let request = new_uuid();
            host.lifecycle("suspend", A, &request, None).await.unwrap();
            let accepted = host.find(A).unwrap();
            let boundary = FakeBoundary::new();
            match cut {
                "checkpoint-before" => {
                    *h.storage.checkpoint_before.lock().unwrap() = Some(boundary.clone())
                }
                "checkpoint-after" => {
                    *h.storage.checkpoint_after.lock().unwrap() = Some(boundary.clone())
                }
                "retire-before" => {
                    *h.storage.delete_working_before.lock().unwrap() = Some(boundary.clone())
                }
                "retire-after" => {
                    *h.storage.delete_working_after.lock().unwrap() = Some(boundary.clone())
                }
                "clone-before" => *h.storage.clone_before.lock().unwrap() = Some(boundary.clone()),
                "clone-after" => *h.storage.clone_after.lock().unwrap() = Some(boundary.clone()),
                _ => unreachable!(),
            }
            interrupt_reconcile(host, boundary).await;

            for _ in 0..2 {
                let mut reopened = h.host(REOPEN_BOTH);
                reopened.recover().await.unwrap();
                assert_durable_command(&reopened, &accepted, &request, "pending");
                assert_pinned(&reopened, &h.storage, &snapshot, &pinned);
                assert!(runtime.live().is_empty());
                drop(reopened);
            }

            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.reconcile(A).await.unwrap();
            let suspended = host.find(A).unwrap();
            assert_eq!(suspended.state, "suspended", "{kind}/{cut}");
            assert_eq!(
                h.storage.checkpoint_markers.lock().unwrap()
                    [suspended.checkpoint.as_ref().unwrap()]["value"],
                "newest-working-write",
                "{kind}/{cut}"
            );
            assert_durable_command(&host, &accepted, &request, "completed");
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let running = assert_reopened_running(&host, &runtime);
            assert_eq!(
                h.storage
                    .marker(running.working.as_ref().unwrap(), "value")
                    .as_deref(),
                Some("newest-working-write"),
                "{kind}/{cut}"
            );
            assert_pinned(&host, &h.storage, &snapshot, &pinned);
        }
    }
}

#[tokio::test]
async fn failed_launch_retains_owned_identity_and_latest_files_across_repeated_crashes() {
    for kind in [GVISOR, FIRECRACKER] {
        for spawned in [false, true] {
            let mut h = Harness::new();
            let (mut host, runtime, snapshot, pinned) =
                running_with_pinned_snapshot(&mut h, kind).await;
            let before = host.find(A).unwrap();
            let working = before.working.unwrap();
            runtime.disappear(&before.runtime.unwrap().id);
            let request = new_uuid();
            host.lifecycle("start", A, &request, None).await.unwrap();
            let accepted = host.find(A).unwrap();
            runtime.fail_launch.store(!spawned, Ordering::SeqCst);
            runtime
                .fail_launch_after_spawn
                .store(spawned, Ordering::SeqCst);
            assert!(host.reconcile(A).await.is_err());
            let interrupted = host.find(A).unwrap();
            let uncertain = interrupted
                .runtime
                .as_ref()
                .map(|r| r.id.clone())
                .or(interrupted.planned_runtime.clone())
                .unwrap();
            assert_eq!(runtime.live().contains(&uncertain), spawned);
            assert_durable_command(&host, &accepted, &request, "pending");
            drop(host);

            // The first recovery is itself interrupted by a teardown refusal.
            // A second process must still know exactly which writer to remove.
            runtime.fail_delete.store(true, Ordering::SeqCst);
            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            let retained = host.find(A).unwrap();
            assert!(
                retained.runtime.as_ref().is_some_and(|r| r.id == uncertain)
                    || retained.planned_runtime.as_deref() == Some(uncertain.as_str())
            );
            assert_durable_command(&host, &accepted, &request, "pending");
            assert_eq!(
                h.storage.marker(&working, "value").as_deref(),
                Some("newest-working-write")
            );
            drop(host);

            runtime.fail_delete.store(false, Ordering::SeqCst);
            runtime.fail_launch.store(false, Ordering::SeqCst);
            runtime
                .fail_launch_after_spawn
                .store(false, Ordering::SeqCst);
            let boundary = FakeBoundary::new();
            *runtime.delete_after.lock().unwrap() = Some(boundary.clone());
            let host = h.host(REOPEN_BOTH);
            interrupt_recovery(host, boundary).await;

            // This time teardown succeeded, but the process died before the
            // catalog could forget the owned incarnation. Its retained identity
            // must remain harmless and recoverable on the third startup.
            let mut host = h.host(REOPEN_BOTH);
            let retained = host.find(A).unwrap();
            assert!(
                retained.runtime.as_ref().is_some_and(|r| r.id == uncertain)
                    || retained.planned_runtime.as_deref() == Some(uncertain.as_str())
            );
            assert!(!runtime.live().contains(&uncertain));
            assert_durable_command(&host, &accepted, &request, "pending");
            assert_eq!(
                h.storage.marker(&working, "value").as_deref(),
                Some("newest-working-write")
            );
            host.recover().await.unwrap();
            drop(host);

            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.reconcile(A).await.unwrap();
            let running = assert_reopened_running(&host, &runtime);
            assert_ne!(running.runtime.as_ref().unwrap().id, uncertain);
            assert_eq!(running.working.as_ref().unwrap().uuid, working.uuid);
            assert_eq!(
                h.storage
                    .marker(running.working.as_ref().unwrap(), "value")
                    .as_deref(),
                Some("newest-working-write")
            );
            assert_durable_command(&host, &accepted, &request, "completed");
            assert_pinned(&host, &h.storage, &snapshot, &pinned);
        }
    }
}

#[tokio::test]
async fn delete_finalizers_reopen_without_resurrection_or_early_name_release() {
    for kind in [GVISOR, FIRECRACKER] {
        for fault in ["runtime", "working", "checkpoint"] {
            let mut h = Harness::new();
            let (mut host, runtime, snapshot, pinned) =
                running_with_pinned_snapshot(&mut h, kind).await;
            // The selected newer checkpoint is not pinned by the named snapshot;
            // deletion must collect it while retaining the older pinned payload.
            host.lifecycle_converged("suspend", A, "", None)
                .await
                .unwrap();
            let collected = host.find(A).unwrap().checkpoint.unwrap();
            assert_ne!(collected, pinned);
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            host.delete(A).await.unwrap();
            let accepted = host.find(A).unwrap();
            let request = operation_id("delete", A);
            match fault {
                "runtime" => runtime.fail_delete.store(true, Ordering::SeqCst),
                "working" => h.storage.fail_delete_working.store(true, Ordering::SeqCst),
                "checkpoint" => h
                    .storage
                    .fail_delete_checkpoint
                    .store(true, Ordering::SeqCst),
                _ => unreachable!(),
            }
            assert!(host.reconcile(A).await.is_err(), "{kind}/{fault}");
            assert_durable_command(&host, &accepted, &request, "pending");
            drop(host);

            for _ in 0..2 {
                let mut reopened = h.host(REOPEN_BOTH);
                reopened.recover().await.unwrap();
                assert_durable_command(&reopened, &accepted, &request, "pending");
                let pending = reopened.find(A).unwrap();
                assert_ne!(pending.state, "deleted");
                assert!(
                    pending.runtime.is_some()
                        || pending.working.is_some()
                        || pending.planned_checkpoint.is_some()
                );
                assert_pinned(&reopened, &h.storage, &snapshot, &pinned);
                assert_eq!(
                    code_of(
                        &reopened
                            .create(named_intent(B, kind, REOPEN_NAME))
                            .await
                            .unwrap_err()
                    ),
                    Code::AlreadyExists
                );
                assert_eq!(
                    code_of(
                        &reopened
                            .lifecycle("start", A, &new_uuid(), None)
                            .await
                            .unwrap_err()
                    ),
                    Code::FailedPrecondition
                );
                drop(reopened);
            }

            runtime.fail_delete.store(false, Ordering::SeqCst);
            h.storage.fail_delete_working.store(false, Ordering::SeqCst);
            h.storage
                .fail_delete_checkpoint
                .store(false, Ordering::SeqCst);
            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.reconcile(A).await.unwrap();
            let deleted = host.find(A).unwrap();
            assert_eq!(deleted.state, "deleted");
            assert!(deleted.runtime.is_none() && deleted.working.is_none());
            assert!(deleted.planned_runtime.is_none() && deleted.planned_working.is_none());
            assert!(deleted.checkpoint.is_none() && deleted.planned_checkpoint.is_none());
            assert!(runtime.live().is_empty());
            assert!(!h.storage.has_checkpoint(&collected));
            assert!(
                host.catalog
                    .record_ids("pending_generation_gc")
                    .unwrap()
                    .is_empty()
            );
            assert_durable_command(&host, &accepted, &request, "completed");
            assert_pinned(&host, &h.storage, &snapshot, &pinned);
            assert_eq!(
                code_of(
                    &host
                        .create(named_intent(A, kind, REOPEN_NAME))
                        .await
                        .unwrap_err()
                ),
                Code::AlreadyExists
            );
            host.create_converged(named_intent(B, kind, REOPEN_NAME))
                .await
                .unwrap();
            let replacement = host.find(B).unwrap();
            let replacement_runtime = replacement.runtime.as_ref().unwrap().id.clone();
            let terminal = host.catalog.operation(&request).unwrap();
            drop(host);

            // Repeated stale work for the permanently deleted ID must not stop
            // the new name owner or reserve its name again after another crash.
            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.reconcile(B).await.unwrap();
            host.reconcile(A).await.unwrap();
            host.delete(A).await.unwrap();
            host.reconcile(A).await.unwrap();
            assert_eq!(host.find(REOPEN_NAME).unwrap().id, B);
            assert_ne!(
                host.find(B).unwrap().runtime.as_ref().unwrap().id,
                replacement_runtime
            );
            assert_eq!(host.find(A).unwrap().state, "deleted");
            assert_durable_command(&host, &accepted, &request, "completed");
            assert_eq!(host.catalog.operation(&request).unwrap(), terminal);
            assert_eq!(
                code_of(
                    &host
                        .create(named_intent(A, kind, "another-name"))
                        .await
                        .unwrap_err()
                ),
                Code::AlreadyExists
            );
            assert_eq!(runtime.live().len(), 1);
            assert_eq!(runtime.writer_overlap_count(), 0);
            assert_pinned(&host, &h.storage, &snapshot, &pinned);
        }
    }
}

#[tokio::test]
async fn unlaunched_create_keeps_provisioning_provenance_through_temporary_failures() {
    for kind in [GVISOR, FIRECRACKER] {
        for fault in ["unknown", "probe-error", "startup-delete"] {
            for restart in [false, true] {
                let mut h = Harness::new();
                let runtime = reopen_backend(&h, kind);
                let mut host = h.host(REOPEN_BOTH);
                host.create(named_intent(A, kind, REOPEN_NAME))
                    .await
                    .unwrap();
                let accepted = host.find(A).unwrap();
                let incarnation = accepted.planned_runtime.clone().unwrap();
                let request = operation_id("create", A);
                match fault {
                    "unknown" => {
                        runtime.observe_as(
                            &incarnation,
                            RuntimeObservation::Unknown {
                                reason: "transient initial probe uncertainty".into(),
                            },
                        );
                        assert!(host.reconcile(A).await.is_err());
                    }
                    "probe-error" => {
                        *runtime.observation_error.lock().unwrap() =
                            Some("initial probe permission denied".into());
                        assert!(host.reconcile(A).await.is_err());
                    }
                    "startup-delete" => {
                        runtime.fail_delete.store(true, Ordering::SeqCst);
                        host.recover().await.unwrap();
                    }
                    _ => unreachable!(),
                }
                let failed = host.find(A).unwrap();
                assert!(!failed.execution_started, "{kind}/{fault}/{restart}");
                assert_eq!(failed.write_epoch, 0);
                assert!(failed.working.is_none() && failed.planned_working.is_none());
                assert_eq!(runtime.launches(), 0);
                assert_durable_command(&host, &accepted, &request, "pending");
                runtime.observations.lock().unwrap().remove(&incarnation);
                *runtime.observation_error.lock().unwrap() = None;
                runtime.fail_delete.store(false, Ordering::SeqCst);
                if restart {
                    drop(host);
                    host = h.host(REOPEN_BOTH);
                    host.recover().await.unwrap();
                    assert_durable_command(&host, &accepted, &request, "pending");
                    drop(host);
                    host = h.host(REOPEN_BOTH);
                    host.recover().await.unwrap();
                } else if fault == "startup-delete" {
                    host.recover().await.unwrap();
                }
                host.reconcile(A).await.unwrap();
                assert_reopened_running(&host, &runtime);
                assert_durable_command(&host, &accepted, &request, "completed");
                assert_eq!(runtime.launches(), 1, "{kind}/{fault}/{restart}");
            }
        }
    }
}

#[tokio::test]
async fn suspended_start_preserves_its_sealed_source_until_a_writer_is_attempted() {
    for (kind, memory) in [(GVISOR, false), (FIRECRACKER, false), (FIRECRACKER, true)] {
        for fault in ["clone-error", "clone-cut", "prepared-rootfs-cut"] {
            for restart in [false, true] {
                let mut h = Harness::new();
                let mut host = h.host(REOPEN_BOTH);
                let runtime = reopen_backend(&h, kind);
                if memory {
                    h.guest.track_holds();
                }
                host.create_converged(named_intent(A, kind, REOPEN_NAME))
                    .await
                    .unwrap();
                let working = host.find(A).unwrap().working.unwrap();
                h.storage
                    .write_marker(&working, "value", "at-pinned-snapshot");
                let absent_clone = fault != "prepared-rootfs-cut";
                h.storage
                    .fail_clone_checkpoint
                    .store(absent_clone, Ordering::SeqCst);
                host.lifecycle_converged(
                    if memory { "suspend-memory" } else { "suspend" },
                    A,
                    "",
                    None,
                )
                .await
                .unwrap();
                h.storage
                    .fail_clone_checkpoint
                    .store(false, Ordering::SeqCst);
                let source = host.find(A).unwrap();
                assert_eq!(source.working.is_none(), absent_clone);
                let generation = source.checkpoint.clone().unwrap();
                let saved = host.generation(&generation).unwrap().memory;
                assert_eq!(saved.is_some(), memory);
                let kept = host.create_snapshot(A, "reopen-kept").await.unwrap();
                let launches = runtime.launches();
                let restores = runtime
                    .calls()
                    .iter()
                    .filter(|call| call.starts_with("restore "))
                    .count();
                let request = new_uuid();
                host.lifecycle("start", A, &request, None).await.unwrap();
                let accepted = host.find(A).unwrap();
                if fault == "clone-error" {
                    h.storage
                        .fail_clone_checkpoint
                        .store(true, Ordering::SeqCst);
                    assert!(host.reconcile(A).await.is_err());
                    h.storage
                        .fail_clone_checkpoint
                        .store(false, Ordering::SeqCst);
                } else {
                    let boundary = FakeBoundary::new();
                    if fault == "clone-cut" {
                        *h.storage.clone_before.lock().unwrap() = Some(boundary.clone());
                    } else {
                        *h.storage.rootfs_boundary.lock().unwrap() = Some(boundary.clone());
                    }
                    interrupt_reconcile(host, boundary).await;
                    host = h.host(REOPEN_BOTH);
                }
                assert_durable_command(&host, &accepted, &request, "pending");
                let interrupted = host.find(A).unwrap();
                assert_eq!(
                    interrupted.write_epoch, source.write_epoch,
                    "{kind}/{memory}/{fault}"
                );
                assert_eq!(interrupted.checkpoint.as_deref(), Some(generation.as_str()));
                assert_eq!(runtime.launches(), launches);
                assert!(runtime.live().is_empty());
                assert_pinned(&host, &h.storage, &kept, &generation);
                if restart {
                    for _ in 0..2 {
                        drop(host);
                        host = h.host(REOPEN_BOTH);
                        host.recover().await.unwrap();
                        assert_durable_command(&host, &accepted, &request, "pending");
                        assert_eq!(host.find(A).unwrap().write_epoch, source.write_epoch);
                    }
                } else if fault != "clone-error" {
                    host.recover().await.unwrap();
                }
                if let Some(saved) = &saved {
                    // Reopening hostd does not restore the real guest yet. Its
                    // saved RAM will contain precisely this owned Hold token.
                    h.guest.track_holds();
                    h.guest.set_held_token(&saved.hold_token);
                }
                host.reconcile(A).await.unwrap();
                let running = assert_reopened_running(&host, &runtime);
                assert_eq!(
                    h.storage
                        .marker(running.working.as_ref().unwrap(), "value")
                        .as_deref(),
                    Some("at-pinned-snapshot")
                );
                assert_eq!(runtime.launches(), launches + 1);
                assert_eq!(
                    runtime
                        .calls()
                        .iter()
                        .filter(|call| call.starts_with("restore "))
                        .count(),
                    restores + usize::from(memory),
                    "{kind}/{memory}/{fault}/{restart}"
                );
                if let Some(saved) = saved {
                    assert_eq!(h.guest.releases(), [saved.hold_token]);
                    assert!(h.guest.held_token().is_none());
                }
                assert_durable_command(&host, &accepted, &request, "completed");
                assert_pinned(&host, &h.storage, &kept, &generation);
            }
        }
    }
}

#[tokio::test]
async fn sealed_memory_generation_and_selection_are_durable_before_publication_returns() {
    for old_split in [false, true] {
        let mut h = Harness::new();
        let (mut host, runtime, kept, pinned) =
            running_with_pinned_snapshot(&mut h, FIRECRACKER).await;
        h.guest.track_holds();
        let request = new_uuid();
        host.lifecycle("suspend-memory", A, &request, None)
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        let boundary = FakeBoundary::new();
        let cut = boundary.clone();
        host.sealed_publication_hook = Some(Arc::new(move || {
            let cut = cut.clone();
            Box::pin(async move {
                cut.wait().await;
                Ok(())
            })
        }));
        let pass = tokio::spawn(async move { host.reconcile(A).await });
        boundary.entered().await;
        let independent = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
        let durable: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
        let durable_id = durable.checkpoint.as_deref().unwrap();
        let durable_generation: Generation = independent
            .record("generations", durable_id)
            .unwrap()
            .unwrap();
        assert_eq!(durable.state, "suspended");
        assert!(durable_generation.memory.is_some());
        assert!(
            independent
                .references(&generation_key(durable_id))
                .unwrap()
                .contains(&owner(A))
        );
        drop(independent);
        pass.abort();
        assert!(
            bounded("memory publication crash exits", pass)
                .await
                .unwrap_err()
                .is_cancelled()
        );
        let held = h
            .guest
            .held_token()
            .expect("saved memory lost its owned Hold");
        let saves = runtime
            .calls()
            .iter()
            .filter(|call| call.starts_with("save_memory "))
            .count();
        assert_eq!(saves, 1);
        assert!(runtime.live().is_empty());

        // Publication is atomic: there is no durable generation-only state between
        // the Generation write and sandbox selection, even when the process dies
        // before the publication call returns to the reconciler.
        let mut host = h.host(REOPEN_BOTH);
        let selected = host.find(A).unwrap();
        assert_eq!(selected.state, "suspended");
        let generation = selected.checkpoint.clone().unwrap();
        let sealed = host.generation(&generation).unwrap();
        assert_eq!(sealed.memory.as_ref().unwrap().hold_token, held);
        assert_eq!(sealed.consistency, "memory");
        assert_eq!(
            h.storage.checkpoint_markers.lock().unwrap()[&sealed.payload.id]["value"],
            "newest-working-write"
        );
        assert!(
            host.catalog
                .references(&generation_key(&generation))
                .unwrap()
                .contains(&owner(A))
        );
        assert_durable_command(&host, &accepted, &request, "pending");
        if old_split {
            // Compatibility with the previous publication ordering: the immutable
            // MEMORY generation committed, but selection and its pin did not. All
            // capture-plan guards come from this actual completed capture.
            let mut split = selected.clone();
            split.checkpoint = accepted.checkpoint.clone();
            split.prepared_generation = None;
            split.planned_checkpoint = Some(generation.clone());
            split.planned_checkpoint_revision = Some(selected.revision);
            split.planned_checkpoint_epoch = Some(selected.write_epoch);
            split.planned_checkpoint_working = Some(selected.working.as_ref().unwrap().id.clone());
            split.launch_source = crate::records::LaunchSource::Unspecified;
            split.state = "recovery_required".into();
            host.catalog
                .put_record_and_pins("sandboxes", A, &split, &owner(A), &sandbox_pins(&split))
                .unwrap();
        }
        for _ in 0..2 {
            drop(host);
            host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.sweep_orphans().await.unwrap();
            assert_durable_command(&host, &accepted, &request, "pending");
            let progress = host.find(A).unwrap();
            assert!(
                progress.checkpoint.as_deref() == Some(generation.as_str())
                    || progress.planned_checkpoint.as_deref() == Some(generation.as_str())
            );
            assert_eq!(
                host.generation(&generation)
                    .unwrap()
                    .memory
                    .as_ref()
                    .unwrap()
                    .hold_token,
                held
            );
            assert_pinned(&host, &h.storage, &kept, &pinned);
        }
        host.reconcile(A).await.unwrap();
        assert_eq!(
            host.find(A).unwrap().checkpoint.as_deref(),
            Some(generation.as_str())
        );
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_eq!(
            runtime
                .calls()
                .iter()
                .filter(|call| call.starts_with("save_memory "))
                .count(),
            saves
        );
        let snapshot = host
            .create_snapshot(A, "reopen-sealed-memory")
            .await
            .unwrap();
        assert_eq!(
            snapshot.mode.as_known(),
            Some(pb::SuspendMode::SUSPEND_MODE_MEMORY)
        );
        h.guest.track_holds();
        h.guest.set_held_token(&held);
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(
            h.storage
                .marker(running.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("newest-working-write")
        );
        assert_eq!(
            runtime
                .calls()
                .iter()
                .filter(|call| call.starts_with("restore "))
                .count(),
            1
        );
        assert_eq!(h.guest.releases(), [held]);
        assert!(h.guest.held_token().is_none());
        assert_pinned(&host, &h.storage, &kept, &pinned);
        assert_eq!(host.get_snapshot(&snapshot.id).unwrap().id, snapshot.id);
    }
}

async fn suspended_with_pinned_launch_source(
    h: &mut Harness,
    kind: i32,
    memory: bool,
) -> (Host, Arc<FakeRuntime>, pb::Snapshot, String, pb::Snapshot) {
    let (mut host, runtime, kept, pinned) = running_with_pinned_snapshot(h, kind).await;
    if memory {
        h.guest.track_holds();
    }
    host.lifecycle_converged(
        if memory { "suspend-memory" } else { "suspend" },
        A,
        "",
        None,
    )
    .await
    .unwrap();
    let source = host
        .create_snapshot(A, "reopen-launch-source")
        .await
        .unwrap();
    (host, runtime, kept, pinned, source)
}

fn assert_launch_source_pinned(host: &Host, storage: &FakeStorage, source: &pb::Snapshot) {
    assert_eq!(
        host.get_snapshot(&source.id).unwrap().generation_id,
        source.generation_id
    );
    assert!(
        host.catalog
            .references(&generation_key(&source.generation_id))
            .unwrap()
            .contains(&snapshot_key(&source.id))
    );
    assert!(storage.has_checkpoint(&source.generation_id));
    assert_eq!(
        storage.checkpoint_markers.lock().unwrap()[&source.generation_id]["value"],
        "newest-working-write"
    );
}

fn storage_working_effects(storage: &FakeStorage) -> Vec<String> {
    storage
        .calls()
        .into_iter()
        .filter(|call| {
            call.starts_with("delete_working ")
                || call.starts_with("clone_checkpoint ")
                || call.starts_with("create_working ")
        })
        .collect()
}

#[tokio::test]
async fn start_never_replaces_a_foreign_uuid_under_its_saved_prepared_working_id() {
    for (kind, memory) in [(GVISOR, false), (FIRECRACKER, false), (FIRECRACKER, true)] {
        let mut h = Harness::new();
        let (mut host, runtime, kept, pinned, source) =
            suspended_with_pinned_launch_source(&mut h, kind, memory).await;
        let prepared = host.find(A).unwrap().working.unwrap();
        let foreign = h.storage.add_working(&prepared.id);
        assert_ne!(foreign.uuid, prepared.uuid);
        h.storage
            .write_marker(&foreign, "foreign", "must-survive-start");
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        let accepted = host.find(A).unwrap();
        let effects = storage_working_effects(&h.storage);
        let launches = runtime.launches();
        for round in 0..3 {
            if round > 0 {
                drop(host);
                host = h.host(REOPEN_BOTH);
                host.recover().await.unwrap();
                host.sweep_orphans().await.unwrap();
            }
            let error = host.reconcile(A).await.unwrap_err();
            assert_eq!(
                code_of(&error),
                Code::FailedPrecondition,
                "{kind}/{memory}/{round}"
            );
            assert_durable_command(&host, &accepted, &request, "pending");
            let refused = host.find(A).unwrap();
            assert_eq!(refused.working.as_ref().unwrap().uuid, prepared.uuid);
            assert_eq!(refused.launch_source, accepted.launch_source);
            assert_eq!(refused.checkpoint, accepted.checkpoint);
            assert_eq!(refused.write_epoch, accepted.write_epoch);
            assert_eq!(storage_working_effects(&h.storage), effects);
            assert_eq!(
                h.storage.working.lock().unwrap()[&prepared.id].uuid,
                foreign.uuid
            );
            assert_eq!(
                h.storage.marker(&foreign, "foreign").as_deref(),
                Some("must-survive-start")
            );
            assert_eq!(runtime.launches(), launches);
            assert!(runtime.live().is_empty());
            assert_eq!(runtime.writer_overlap_count(), 0);
            assert_launch_source_pinned(&host, &h.storage, &source);
            assert_pinned(&host, &h.storage, &kept, &pinned);
        }
    }
}

#[tokio::test]
async fn replacement_of_a_lost_prepared_clone_is_adopted_after_publication_crash() {
    for (kind, memory) in [(GVISOR, false), (FIRECRACKER, false), (FIRECRACKER, true)] {
        let mut h = Harness::new();
        let (mut host, runtime, kept, pinned, source) =
            suspended_with_pinned_launch_source(&mut h, kind, memory).await;
        let suspended = host.find(A).unwrap();
        let lost = suspended.working.unwrap();
        let saved = host.generation(&source.generation_id).unwrap().memory;
        h.storage.delete_working(&lost).await.unwrap();
        let launches = runtime.launches();
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        let accepted = host.find(A).unwrap();
        let boundary = FakeBoundary::new();
        *h.storage.clone_after.lock().unwrap() = Some(boundary.clone());
        let pass = tokio::spawn(async move { host.reconcile(A).await });
        boundary.entered().await;
        let independent = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
        let progress: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
        assert!(
            progress.working.is_none(),
            "replacement UUID was not cleared before cloning"
        );
        let replacement_id = progress.planned_working.clone().unwrap();
        assert_ne!(
            replacement_id, lost.id,
            "replacement reused an ID with stale UUID provenance"
        );
        let replacement = h.storage.working.lock().unwrap()[&replacement_id].clone();
        assert_ne!(replacement.uuid, lost.uuid);
        assert_eq!(progress.write_epoch, accepted.write_epoch);
        assert_eq!(progress.launch_source, accepted.launch_source);
        assert_eq!(runtime.launches(), launches);
        assert_eq!(
            h.storage.marker(&replacement, "value").as_deref(),
            Some("newest-working-write")
        );
        drop(independent);
        pass.abort();
        assert!(
            bounded("replacement clone crash exits", pass)
                .await
                .unwrap_err()
                .is_cancelled()
        );
        let mut host = h.host(REOPEN_BOTH);
        for _ in 0..2 {
            host.recover().await.unwrap();
            host.sweep_orphans().await.unwrap();
            assert_durable_command(&host, &accepted, &request, "pending");
            assert_eq!(
                host.find(A).unwrap().working.as_ref().unwrap().uuid,
                replacement.uuid
            );
            assert!(!h.storage.working.lock().unwrap().contains_key(&lost.id));
            assert_launch_source_pinned(&host, &h.storage, &source);
            drop(host);
            host = h.host(REOPEN_BOTH);
        }
        if let Some(saved) = &saved {
            h.guest.track_holds();
            h.guest.set_held_token(&saved.hold_token);
        }
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(running.working.as_ref().unwrap().id, replacement_id);
        assert_eq!(running.working.as_ref().unwrap().uuid, replacement.uuid);
        assert_eq!(
            h.storage
                .marker(running.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("newest-working-write")
        );
        assert_eq!(runtime.launches(), launches + 1);
        assert_eq!(
            runtime
                .calls()
                .iter()
                .filter(|call| call.starts_with("restore "))
                .count(),
            usize::from(memory)
        );
        if let Some(saved) = saved {
            assert_eq!(h.guest.releases(), [saved.hold_token]);
        }
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_launch_source_pinned(&host, &h.storage, &source);
        assert_pinned(&host, &h.storage, &kept, &pinned);
    }
}

#[tokio::test]
async fn damaged_prepared_clone_retirement_is_exact_and_precedes_fresh_reservation() {
    for (kind, memory) in [(GVISOR, false), (FIRECRACKER, false), (FIRECRACKER, true)] {
        let mut h = Harness::new();
        let (mut host, runtime, kept, pinned, source) =
            suspended_with_pinned_launch_source(&mut h, kind, memory).await;
        let old = host.find(A).unwrap().working.unwrap();
        let saved = host.generation(&source.generation_id).unwrap().memory;
        h.storage
            .damaged_working
            .lock()
            .unwrap()
            .insert(old.id.clone());
        let content_error = h.storage.reopen_working(&old).await.unwrap_err();
        assert!(
            content_error
                .to_string()
                .contains("content verification failed")
        );
        assert_eq!(
            h.storage.discover_working(&old.id).await.unwrap().as_ref(),
            Some(&old)
        );
        let launches = runtime.launches();
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        let accepted = host.find(A).unwrap();
        assert_eq!(accepted.planned_working.as_deref(), Some(old.id.as_str()));
        let mut expected_effects = storage_working_effects(&h.storage);
        let working_ids: BTreeSet<_> = h.storage.working.lock().unwrap().keys().cloned().collect();
        h.storage.fail_delete_working.store(true, Ordering::SeqCst);
        for round in 0..3 {
            if round > 0 {
                drop(host);
                host = h.host(REOPEN_BOTH);
                host.recover().await.unwrap();
                host.sweep_orphans().await.unwrap();
            }
            let attempts_before = h.storage.working_delete_attempts.lock().unwrap().len();
            let error = host.reconcile(A).await.unwrap_err();
            assert!(error.to_string().contains("working set teardown failed"));
            let retained = host.find(A).unwrap();
            assert_eq!(retained.working.as_ref(), Some(&old));
            assert_eq!(retained.planned_working, accepted.planned_working);
            assert_eq!(retained.launch_source, accepted.launch_source);
            assert_eq!(retained.checkpoint, accepted.checkpoint);
            assert_eq!(retained.write_epoch, accepted.write_epoch);
            assert!(retained.runtime.is_none());
            assert_durable_command(&host, &accepted, &request, "pending");
            {
                let attempts = h.storage.working_delete_attempts.lock().unwrap();
                assert_eq!(attempts.last(), Some(&old));
                assert_eq!(&attempts[attempts_before..], std::slice::from_ref(&old));
            }
            expected_effects.push(format!("delete_working {}", old.id));
            assert_eq!(storage_working_effects(&h.storage), expected_effects);
            assert_eq!(
                h.storage
                    .working
                    .lock()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<BTreeSet<_>>(),
                working_ids
            );
            assert_eq!(
                h.storage.discover_working(&old.id).await.unwrap().as_ref(),
                Some(&old)
            );
            assert!(h.storage.damaged_working.lock().unwrap().contains(&old.id));
            assert_eq!(
                h.storage.marker(&old, "value").as_deref(),
                Some("newest-working-write")
            );
            assert_eq!(runtime.launches(), launches);
            assert!(runtime.live().is_empty());
            assert_launch_source_pinned(&host, &h.storage, &source);
            assert_pinned(&host, &h.storage, &kept, &pinned);
        }
        h.storage.fail_delete_working.store(false, Ordering::SeqCst);
        let calls_before = h.storage.calls().len();
        let attempts_before = h.storage.working_delete_attempts.lock().unwrap().len();
        let boundary = FakeBoundary::new();
        *h.storage.clone_after.lock().unwrap() = Some(boundary.clone());
        let pass = tokio::spawn(async move { host.reconcile(A).await });
        boundary.entered().await;
        let independent = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
        let progress: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
        assert!(progress.working.is_none());
        let replacement_id = progress.planned_working.clone().unwrap();
        assert_ne!(replacement_id, old.id);
        assert_eq!(progress.launch_source, accepted.launch_source);
        assert_eq!(progress.write_epoch, accepted.write_epoch);
        assert!(!h.storage.working.lock().unwrap().contains_key(&old.id));
        assert!(!h.storage.damaged_working.lock().unwrap().contains(&old.id));
        {
            let attempts = h.storage.working_delete_attempts.lock().unwrap();
            assert_eq!(attempts.last(), Some(&old));
            assert_eq!(&attempts[attempts_before..], std::slice::from_ref(&old));
        }
        let calls = h.storage.calls();
        let retirement = calls[calls_before..]
            .iter()
            .position(|call| call == &format!("delete_working {}", old.id))
            .unwrap();
        let cloning = calls[calls_before..]
            .iter()
            .position(|call| {
                call == &format!("clone_checkpoint {} {replacement_id}", source.generation_id)
            })
            .unwrap();
        assert!(
            retirement < cloning,
            "replacement was published before exact retirement"
        );
        let replacement = h.storage.working.lock().unwrap()[&replacement_id].clone();
        assert_ne!(replacement.uuid, old.uuid);
        assert_eq!(
            h.storage.marker(&replacement, "value").as_deref(),
            Some("newest-working-write")
        );
        assert_eq!(runtime.launches(), launches);
        assert!(runtime.live().is_empty());
        drop(independent);
        pass.abort();
        assert!(
            bounded("damaged replacement clone crash exits", pass)
                .await
                .unwrap_err()
                .is_cancelled()
        );
        let mut host = h.host(REOPEN_BOTH);
        for _ in 0..2 {
            host.recover().await.unwrap();
            host.sweep_orphans().await.unwrap();
            assert_durable_command(&host, &accepted, &request, "pending");
            assert_eq!(host.find(A).unwrap().working.as_ref(), Some(&replacement));
            assert!(!h.storage.working.lock().unwrap().contains_key(&old.id));
            assert_launch_source_pinned(&host, &h.storage, &source);
            drop(host);
            host = h.host(REOPEN_BOTH);
        }
        if let Some(saved) = &saved {
            h.guest.track_holds();
            h.guest.set_held_token(&saved.hold_token);
        }
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(running.working.as_ref(), Some(&replacement));
        assert_eq!(
            h.storage.marker(&replacement, "value").as_deref(),
            Some("newest-working-write")
        );
        assert_eq!(runtime.launches(), launches + 1);
        assert_eq!(
            runtime
                .calls()
                .iter()
                .filter(|call| call.starts_with("restore "))
                .count(),
            usize::from(memory)
        );
        if let Some(saved) = saved {
            assert_eq!(h.guest.releases(), [saved.hold_token]);
        }
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_launch_source_pinned(&host, &h.storage, &source);
        assert_pinned(&host, &h.storage, &kept, &pinned);
    }
}

fn assert_persisted_reconcile_diagnostic(h: &Harness, error: &anyhow::Error) -> SandboxRecord {
    let independent = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
    let record: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
    let message = format!("{error:#}");
    assert_eq!(record.controller_error.as_deref(), Some(message.as_str()));
    assert_eq!(record.error, record.controller_error);
    assert!(!record.ready);
    record
}

#[tokio::test]
async fn failed_sealed_publication_diagnostic_cannot_commit_partial_selection_or_lose_capture_plan()
{
    for kind in [GVISOR, FIRECRACKER] {
        for paused in [false, true] {
            for restart in [false, true] {
                let mut h = Harness::new();
                let (mut host, runtime, kept, pinned) =
                    running_with_pinned_snapshot(&mut h, kind).await;
                if paused {
                    host.lifecycle_converged("pause", A, "", None)
                        .await
                        .unwrap();
                }
                assert_eq!(
                    host.find(A).unwrap().state,
                    if paused { "paused" } else { "running" }
                );
                let request = new_uuid();
                host.lifecycle("suspend", A, &request, None).await.unwrap();
                let accepted = host.find(A).unwrap();
                // Filesystem suspension resumes a paused guest before sealing, so
                // that real writer attempt legitimately consumes one write epoch.
                let progress_epoch = accepted.write_epoch + u64::from(paused);
                host.catalog
                    .fail_next_at(crate::catalog::CatalogFault::PublishCheckpointAfterGeneration);
                let error = host.reconcile(A).await.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("PublishCheckpointAfterGeneration")
                );
                // The injected transaction already wrote its Generation, then
                // rolled back. Error reporting is an independent successful save.
                let failed = assert_persisted_reconcile_diagnostic(&h, &error);
                assert_eq!(failed.checkpoint, accepted.checkpoint);
                assert_eq!(failed.launch_source, accepted.launch_source);
                assert_eq!(failed.prepared_generation, accepted.prepared_generation);
                assert_eq!(failed.write_epoch, progress_epoch);
                assert_eq!(
                    failed.working.as_ref().unwrap().uuid,
                    accepted.working.as_ref().unwrap().uuid
                );
                assert_eq!(
                    failed.state, "recovery_required",
                    "{kind}/{paused}/{restart}"
                );
                assert!(failed.runtime.is_none());
                let public = host.get(A).unwrap();
                assert_eq!(
                    public.state.as_known(),
                    Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
                );
                let status = public.status.as_option().unwrap();
                assert_eq!(
                    status.phase.as_known(),
                    Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
                );
                assert!(status.incarnation_id.is_empty());
                let capture = failed
                    .planned_checkpoint
                    .clone()
                    .expect("failed publication discarded its capture plan");
                assert_eq!(failed.planned_checkpoint_revision, Some(accepted.revision));
                assert_eq!(failed.planned_checkpoint_epoch, Some(progress_epoch));
                assert_eq!(
                    failed.planned_checkpoint_working.as_deref(),
                    Some(failed.working.as_ref().unwrap().id.as_str())
                );
                assert!(
                    host.catalog
                        .record::<Generation>("generations", &capture)
                        .unwrap()
                        .is_none()
                );
                assert!(
                    host.catalog
                        .references(&generation_key(&capture))
                        .unwrap()
                        .is_empty()
                );
                assert!(h.storage.has_checkpoint(&capture));
                assert_eq!(
                    h.storage.checkpoint_markers.lock().unwrap()[&capture]["value"],
                    "newest-working-write"
                );
                assert_durable_command(&host, &accepted, &request, "pending");
                assert!(runtime.live().is_empty());
                assert_pinned(&host, &h.storage, &kept, &pinned);
                if restart {
                    for _ in 0..2 {
                        drop(host);
                        host = h.host(REOPEN_BOTH);
                        host.recover().await.unwrap();
                        host.sweep_orphans().await.unwrap();
                        let retained = host.find(A).unwrap();
                        assert_eq!(
                            retained.planned_checkpoint.as_deref(),
                            Some(capture.as_str())
                        );
                        assert_eq!(retained.checkpoint, accepted.checkpoint);
                        assert_eq!(retained.write_epoch, progress_epoch);
                        assert_durable_command(&host, &accepted, &request, "pending");
                    }
                }
                host.reconcile(A).await.unwrap();
                assert_eq!(
                    host.find(A).unwrap().checkpoint.as_deref(),
                    Some(capture.as_str())
                );
                assert!(
                    host.catalog
                        .record::<Generation>("generations", &capture)
                        .unwrap()
                        .is_some()
                );
                assert_durable_command(&host, &accepted, &request, "completed");
                host.lifecycle_converged("start", A, "", None)
                    .await
                    .unwrap();
                let running = assert_reopened_running(&host, &runtime);
                assert_eq!(
                    h.storage
                        .marker(running.working.as_ref().unwrap(), "value")
                        .as_deref(),
                    Some("newest-working-write")
                );
                assert_pinned(&host, &h.storage, &kept, &pinned);
            }
        }
    }
}

#[tokio::test]
async fn failed_writer_attempt_diagnostic_cannot_consume_a_sealed_memory_launch_source() {
    for restart in [false, true] {
        let mut h = Harness::new();
        let (mut host, runtime, kept, pinned, source) =
            suspended_with_pinned_launch_source(&mut h, FIRECRACKER, true).await;
        let saved = host
            .generation(&source.generation_id)
            .unwrap()
            .memory
            .unwrap();
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        let accepted = host.find(A).unwrap();
        let launches = runtime.launches();
        host.catalog
            .fail_next_at(crate::catalog::CatalogFault::WriterAttemptBeforeCommit);
        let error = host.reconcile(A).await.unwrap_err();
        assert!(error.to_string().contains("WriterAttemptBeforeCommit"));
        let failed = assert_persisted_reconcile_diagnostic(&h, &error);
        assert_eq!(failed.launch_source, accepted.launch_source);
        assert_eq!(failed.prepared_generation, accepted.prepared_generation);
        assert_eq!(failed.checkpoint, accepted.checkpoint);
        assert_eq!(failed.write_epoch, accepted.write_epoch);
        assert_eq!(failed.execution_started, accepted.execution_started);
        assert_eq!(
            failed.working.as_ref().unwrap().uuid,
            accepted.working.as_ref().unwrap().uuid
        );
        assert_eq!(runtime.launches(), launches);
        assert!(
            !runtime
                .calls()
                .iter()
                .any(|call| call.starts_with("restore "))
        );
        assert!(runtime.live().is_empty());
        assert!(h.guest.releases().is_empty());
        assert_durable_command(&host, &accepted, &request, "pending");
        assert_launch_source_pinned(&host, &h.storage, &source);
        if restart {
            for _ in 0..2 {
                drop(host);
                host = h.host(REOPEN_BOTH);
                host.recover().await.unwrap();
                host.sweep_orphans().await.unwrap();
                let retained = host.find(A).unwrap();
                assert_eq!(retained.launch_source, accepted.launch_source);
                assert_eq!(retained.prepared_generation, accepted.prepared_generation);
                assert_eq!(retained.write_epoch, accepted.write_epoch);
                assert_durable_command(&host, &accepted, &request, "pending");
            }
        }
        h.guest.track_holds();
        h.guest.set_held_token(&saved.hold_token);
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(
            h.storage
                .marker(running.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("newest-working-write")
        );
        assert_eq!(runtime.launches(), launches + 1);
        assert_eq!(
            runtime
                .calls()
                .iter()
                .filter(|call| call.starts_with("restore "))
                .count(),
            1
        );
        assert_eq!(h.guest.releases(), [saved.hold_token]);
        assert!(h.guest.held_token().is_none());
        assert_durable_command(&host, &accepted, &request, "completed");
        assert_launch_source_pinned(&host, &h.storage, &source);
        assert_pinned(&host, &h.storage, &kept, &pinned);
    }
}

fn checkpoint_delete_attempts(storage: &FakeStorage, id: &str) -> usize {
    let expected = format!("delete_checkpoint {id}");
    storage
        .calls()
        .iter()
        .filter(|call| *call == &expected)
        .count()
}

async fn stage_unpinned_checkpoint_cleanup(
    h: &mut Harness,
    kind: i32,
) -> (Host, pb::Snapshot, String, pb::Snapshot, Generation) {
    let (mut host, _, kept, pinned) = running_with_pinned_snapshot(h, kind).await;
    let garbage = host
        .create_snapshot(A, "reopen-adversarial-gc")
        .await
        .unwrap();
    let named: NamedSnapshot = host
        .catalog
        .record("snapshots", &garbage.id)
        .unwrap()
        .unwrap();
    h.storage
        .fail_delete_checkpoint
        .store(true, Ordering::SeqCst);
    assert!(host.delete_snapshot(&garbage.id).await.is_err());
    h.storage
        .fail_delete_checkpoint
        .store(false, Ordering::SeqCst);
    let pending: Generation = host
        .catalog
        .record("pending_generation_gc", &named.generation)
        .unwrap()
        .unwrap();
    (host, kept, pinned, garbage, pending)
}

fn assert_cleanup_pending(host: &Host, garbage: &pb::Snapshot, pending: &Generation) {
    let retained: Generation = host
        .catalog
        .record("pending_generation_gc", &pending.id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.payload.id, pending.payload.id);
    assert_eq!(retained.payload.uuid, pending.payload.uuid);
    assert_eq!(
        retained.payload.filesystem_profile,
        pending.payload.filesystem_profile
    );
    assert!(
        host.catalog
            .record::<Generation>("generations", &pending.id)
            .unwrap()
            .is_none()
    );
    let tombstone: Value = host
        .catalog
        .record("generation_tombstones", &pending.id)
        .unwrap()
        .unwrap();
    assert_eq!(tombstone, json!({"deleting": true}));
    assert_eq!(
        host.catalog
            .operation(&operation_id("delete_snapshot", &garbage.id))
            .unwrap()
            .unwrap()
            .state,
        "pending"
    );
}

fn assert_permission_error(error: &anyhow::Error, fault: &str) {
    let io = error
        .downcast_ref::<std::io::Error>()
        .expect("discovery error lost its typed cause");
    assert_eq!(io.kind(), std::io::ErrorKind::PermissionDenied);
    if fault == "eperm" {
        assert_eq!(io.raw_os_error(), Some(libc::EPERM));
    }
}

#[tokio::test]
async fn checkpoint_gc_rejects_foreign_payloads_and_permission_uncertainty_across_reopen() {
    for kind in [GVISOR, FIRECRACKER] {
        for fault in ["id", "uuid", "profile", "permission", "eperm"] {
            let mut h = Harness::new();
            let (host, kept, pinned, garbage, pending) =
                stage_unpinned_checkpoint_cleanup(&mut h, kind).await;
            let mut foreign = pending.payload.clone();
            match fault {
                "id" => foreign.id = new_uuid(),
                "uuid" => foreign.uuid = new_uuid(),
                "profile" => foreign.filesystem_profile = "foreign-filesystem-profile".into(),
                _ => {}
            }
            let mismatch = matches!(fault, "id" | "uuid" | "profile");
            if mismatch {
                h.storage
                    .checkpoints
                    .lock()
                    .unwrap()
                    .insert(pending.payload.id.clone(), foreign.clone());
            }
            let attempts = checkpoint_delete_attempts(&h.storage, &pending.payload.id);
            drop(host);
            for _ in 0..2 {
                let mut host = h.host(REOPEN_BOTH);
                host.recover().await.unwrap();
                let discovery = match fault {
                    "permission" => {
                        CheckpointDiscovery::Error(std::io::ErrorKind::PermissionDenied)
                    }
                    "eperm" => CheckpointDiscovery::Errno(libc::EPERM),
                    _ => CheckpointDiscovery::Payload(foreign.clone()),
                };
                h.storage
                    .checkpoint_discovery
                    .lock()
                    .unwrap()
                    .insert(pending.payload.id.clone(), [discovery].into());
                let error = host.sweep_orphans().await.unwrap_err();
                if mismatch {
                    assert_eq!(code_of(&error), Code::FailedPrecondition, "{kind}/{fault}");
                } else {
                    assert_permission_error(&error, fault);
                }
                assert_cleanup_pending(&host, &garbage, &pending);
                assert_eq!(
                    checkpoint_delete_attempts(&h.storage, &pending.payload.id),
                    attempts
                );
                let physical = h.storage.checkpoints.lock().unwrap()[&pending.payload.id].clone();
                assert_eq!(physical.id, foreign.id);
                assert_eq!(physical.uuid, foreign.uuid);
                assert_eq!(physical.filesystem_profile, foreign.filesystem_profile);
                assert!(
                    h.storage.checkpoint_discovery.lock().unwrap()[&pending.payload.id].is_empty()
                );
                assert_pinned(&host, &h.storage, &kept, &pinned);
                drop(host);
            }
            h.storage
                .checkpoints
                .lock()
                .unwrap()
                .insert(pending.payload.id.clone(), pending.payload.clone());
            let mut host = h.host(REOPEN_BOTH);
            host.recover().await.unwrap();
            host.sweep_orphans().await.unwrap();
            host.delete_snapshot(&garbage.id).await.unwrap();
            assert!(!h.storage.has_checkpoint(&pending.payload.id));
            assert_pinned(&host, &h.storage, &kept, &pinned);
        }
    }
}

#[tokio::test]
async fn checkpoint_delete_error_requires_authoritative_postdelete_absence() {
    for kind in [GVISOR, FIRECRACKER] {
        for verification in ["absent", "permission", "eperm"] {
            let mut h = Harness::new();
            let (mut host, kept, pinned, garbage, pending) =
                stage_unpinned_checkpoint_cleanup(&mut h, kind).await;
            let attempts = checkpoint_delete_attempts(&h.storage, &pending.payload.id);
            h.storage
                .fail_delete_checkpoint_after_remove
                .store(true, Ordering::SeqCst);
            let second = match verification {
                "absent" => CheckpointDiscovery::Absent,
                "permission" => CheckpointDiscovery::Error(std::io::ErrorKind::PermissionDenied),
                "eperm" => CheckpointDiscovery::Errno(libc::EPERM),
                _ => unreachable!(),
            };
            h.storage.checkpoint_discovery.lock().unwrap().insert(
                pending.payload.id.clone(),
                [CheckpointDiscovery::Actual, second].into(),
            );
            let result = host.sweep_orphans().await;
            if verification == "absent" {
                result.unwrap();
                assert!(
                    host.catalog
                        .record::<Generation>("pending_generation_gc", &pending.id)
                        .unwrap()
                        .is_none()
                );
            } else {
                assert_permission_error(&result.unwrap_err(), verification);
                assert_cleanup_pending(&host, &garbage, &pending);
            }
            assert!(!h.storage.has_checkpoint(&pending.payload.id));
            assert_eq!(
                checkpoint_delete_attempts(&h.storage, &pending.payload.id),
                attempts + 1
            );
            assert!(h.storage.checkpoint_discovery.lock().unwrap()[&pending.payload.id].is_empty());
            drop(host);
            for _ in 0..2 {
                let mut host = h.host(REOPEN_BOTH);
                host.recover().await.unwrap();
                host.sweep_orphans().await.unwrap();
                host.delete_snapshot(&garbage.id).await.unwrap();
                assert!(
                    host.catalog
                        .record::<Generation>("pending_generation_gc", &pending.id)
                        .unwrap()
                        .is_none()
                );
                let tombstone: Value = host
                    .catalog
                    .record("generation_tombstones", &pending.id)
                    .unwrap()
                    .unwrap();
                assert_eq!(tombstone, json!({"deleted": true}));
                assert_eq!(
                    host.catalog
                        .operation(&operation_id("delete_snapshot", &garbage.id))
                        .unwrap()
                        .unwrap()
                        .state,
                    "completed"
                );
                assert_eq!(
                    checkpoint_delete_attempts(&h.storage, &pending.payload.id),
                    attempts + 1
                );
                assert_pinned(&host, &h.storage, &kept, &pinned);
                drop(host);
            }
        }
    }
}

#[tokio::test]
async fn checkpoint_delete_error_rejects_identity_replacement_on_the_second_discovery() {
    for kind in [GVISOR, FIRECRACKER] {
        for changed in ["id", "uuid", "profile"] {
            let mut h = Harness::new();
            let (mut host, kept, pinned, garbage, pending) =
                stage_unpinned_checkpoint_cleanup(&mut h, kind).await;
            let attempts = checkpoint_delete_attempts(&h.storage, &pending.payload.id);
            let mut replacement = pending.payload.clone();
            match changed {
                "id" => replacement.id = new_uuid(),
                "uuid" => replacement.uuid = new_uuid(),
                "profile" => replacement.filesystem_profile = "post-delete-foreign-profile".into(),
                _ => unreachable!(),
            }
            h.storage
                .checkpoints
                .lock()
                .unwrap()
                .insert(pending.payload.id.clone(), replacement.clone());
            h.storage
                .checkpoint_markers
                .lock()
                .unwrap()
                .get_mut(&pending.payload.id)
                .unwrap()
                .insert("foreign".into(), "post-delete-replacement".into());
            // The first sample represents the exact authorized payload before
            // replacement. Delete then fails without mutating the replacement,
            // and the SECOND discovery reads the physical foreign object.
            h.storage.checkpoint_discovery.lock().unwrap().insert(
                pending.payload.id.clone(),
                [
                    CheckpointDiscovery::Payload(pending.payload.clone()),
                    CheckpointDiscovery::Actual,
                ]
                .into(),
            );
            h.storage
                .fail_delete_checkpoint
                .store(true, Ordering::SeqCst);
            let error = host.sweep_orphans().await.unwrap_err();
            assert_eq!(
                code_of(&error),
                Code::FailedPrecondition,
                "post-delete {kind}/{changed}: {error:#}"
            );
            assert_eq!(
                checkpoint_delete_attempts(&h.storage, &pending.payload.id),
                attempts + 1
            );
            assert!(h.storage.checkpoint_discovery.lock().unwrap()[&pending.payload.id].is_empty());
            for round in 0..3 {
                if round > 0 {
                    drop(host);
                    host = h.host(REOPEN_BOTH);
                    host.recover().await.unwrap();
                    let error = host.sweep_orphans().await.unwrap_err();
                    assert_eq!(code_of(&error), Code::FailedPrecondition);
                }
                assert_cleanup_pending(&host, &garbage, &pending);
                let physical = h.storage.checkpoints.lock().unwrap()[&pending.payload.id].clone();
                assert_eq!(physical.id, replacement.id);
                assert_eq!(physical.uuid, replacement.uuid);
                assert_eq!(physical.filesystem_profile, replacement.filesystem_profile);
                assert_eq!(
                    h.storage.checkpoint_markers.lock().unwrap()[&pending.payload.id]["foreign"],
                    "post-delete-replacement"
                );
                assert_eq!(
                    checkpoint_delete_attempts(&h.storage, &pending.payload.id),
                    attempts + 1
                );
                assert_pinned(&host, &h.storage, &kept, &pinned);
            }
        }
    }
}

#[tokio::test]
async fn gc_pending_with_an_already_deleted_checkpoint_is_reopen_and_sweep_idempotent() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        h.storage
            .strict_checkpoint_delete
            .store(true, Ordering::SeqCst);
        let (mut host, runtime, snapshot, pinned) =
            running_with_pinned_snapshot(&mut h, kind).await;
        let working = host.find(A).unwrap().working.unwrap();
        let garbage = host.create_snapshot(A, "reopen-garbage").await.unwrap();
        let named: NamedSnapshot = host
            .catalog
            .record("snapshots", &garbage.id)
            .unwrap()
            .unwrap();
        h.storage
            .fail_delete_checkpoint
            .store(true, Ordering::SeqCst);
        assert!(host.delete_snapshot(&garbage.id).await.is_err());
        assert!(host.sweep_orphans().await.is_err());
        let pending: Generation = host
            .catalog
            .record("pending_generation_gc", &named.generation)
            .unwrap()
            .unwrap();
        assert!(
            host.catalog
                .record::<Generation>("generations", &named.generation)
                .unwrap()
                .is_none()
        );
        assert!(h.storage.has_checkpoint(&pending.payload.id));
        let request = operation_id("delete_snapshot", &garbage.id);
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "pending"
        );
        h.storage
            .fail_delete_checkpoint
            .store(false, Ordering::SeqCst);
        h.storage.delete_checkpoint(&pending.payload).await.unwrap();
        assert!(!h.storage.has_checkpoint(&pending.payload.id));
        // Deliberately prove this is a storage-faithful absence case. An
        // unconditional successful fake delete would make the regression vacuous.
        assert!(h.storage.delete_checkpoint(&pending.payload).await.is_err());
        drop(host);

        for _ in 0..2 {
            let mut reopened = h.host(REOPEN_BOTH);
            reopened.recover().await.unwrap();
            reopened.sweep_orphans().await.unwrap();
            reopened.sweep_orphans().await.unwrap();
            assert!(
                reopened
                    .catalog
                    .record_ids("pending_generation_gc")
                    .unwrap()
                    .is_empty()
            );
            let tombstone: Value = reopened
                .catalog
                .record("generation_tombstones", &named.generation)
                .unwrap()
                .unwrap();
            assert_eq!(tombstone, json!({"deleted": true}));
            assert!(!h.storage.has_checkpoint(&pending.payload.id));
            assert_pinned(&reopened, &h.storage, &snapshot, &pinned);
            assert_eq!(
                h.storage.marker(&working, "value").as_deref(),
                Some("newest-working-write")
            );
            reopened.delete_snapshot(&garbage.id).await.unwrap();
            assert_eq!(
                reopened.catalog.operation(&request).unwrap().unwrap().state,
                "completed"
            );
            assert_eq!(
                code_of(&reopened.get_snapshot(&garbage.id).unwrap_err()),
                Code::NotFound
            );
            drop(reopened);
        }

        let mut host = h.host(REOPEN_BOTH);
        host.recover().await.unwrap();
        host.reconcile(A).await.unwrap();
        let running = assert_reopened_running(&host, &runtime);
        assert_eq!(running.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage
                .marker(running.working.as_ref().unwrap(), "value")
                .as_deref(),
            Some("newest-working-write")
        );
        assert_pinned(&host, &h.storage, &snapshot, &pinned);
    }
}
