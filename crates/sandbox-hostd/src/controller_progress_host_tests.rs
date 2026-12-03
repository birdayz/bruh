//! Superseded storage/guest progress must retain the latest command and the
//! newest files. All interleavings use bounded primitive response boundaries;
//! no scheduler, service, wall-clock retry or live backend is involved.
use super::*;

const BOTH: &str = r#"{"firecracker":{}}"#;

fn runtime(h: &Harness, kind: i32) -> Arc<FakeRuntime> {
    if kind == FIRECRACKER {
        h.vm.clone()
    } else {
        h.runtime.clone()
    }
}

fn assert_operation(
    host: &Host,
    request: &str,
    action: &str,
    generation: u64,
    state: &str,
    outcome: pb::OperationOutcome,
) -> Operation {
    let operation = host.catalog.operation(request).unwrap().unwrap();
    assert_eq!(operation.id, request);
    assert_eq!(operation.action, action);
    assert_eq!(operation.target, A);
    assert_eq!(operation.generation, generation);
    assert_eq!(operation.state, state);
    let public = host.operation(request).unwrap();
    assert_eq!(public.id, request);
    assert_eq!(public.action, action);
    assert_eq!(public.target, A);
    assert_eq!(public.generation, generation);
    assert_eq!(public.outcome.to_i32(), outcome as i32);
    operation
}

fn assert_pending(host: &Host, request: &str, action: &str, generation: u64, revision: u64) {
    let record = host.find(A).unwrap();
    assert_eq!(record.pending_operation.as_deref(), Some(request));
    assert_eq!(record.generation, generation);
    assert_eq!(record.revision, revision);
    assert!(!record.ready && !record.admits(), "{record:?}");
    assert_operation(
        host,
        request,
        action,
        generation,
        "pending",
        pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
    );
}

fn assert_running(
    host: &Host,
    runtime: &FakeRuntime,
    generation: u64,
    revision: u64,
) -> SandboxRecord {
    let record = host.find(A).unwrap();
    assert_eq!(record.desired_execution, DesiredExecution::Running);
    assert_eq!(record.generation, generation);
    assert_eq!(record.observed_generation, generation);
    assert_eq!(record.revision, revision);
    assert_eq!(record.state, "running");
    assert!(record.ready && record.admits(), "{record:?}");
    assert!(record.pending_operation.is_none());
    assert_eq!(
        runtime.live(),
        BTreeSet::from([record.runtime.as_ref().unwrap().id.clone()])
    );
    assert_eq!(runtime.writer_overlap_count(), 0);
    assert_eq!(runtime.writer_peak(&record.working.as_ref().unwrap().id), 1);
    record
}

fn assert_marker(h: &Harness, working: &WorkingSet, value: &str) {
    assert_eq!(h.storage.marker(working, "value").as_deref(), Some(value));
}

/// This connection is independently opened from the on-disk database while a
/// worker is blocked inside a primitive, not forked from its in-memory record.
fn assert_durable_pending(
    h: &Harness,
    accepted: &SandboxRecord,
    request: &str,
    epoch: u64,
) -> SandboxRecord {
    let reader = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
    let record: SandboxRecord = reader.record("sandboxes", A).unwrap().unwrap();
    assert_eq!(record.desired_execution, accepted.desired_execution);
    assert_eq!(record.generation, accepted.generation);
    assert_eq!(record.revision, accepted.revision);
    assert_eq!(record.pending_operation.as_deref(), Some(request));
    assert_eq!(record.write_epoch, epoch);
    assert!(!record.ready && !record.admits());
    let operation = reader.operation(request).unwrap().unwrap();
    assert_eq!(operation.id, request);
    assert_eq!(operation.target, A);
    assert_eq!(operation.generation, accepted.generation);
    assert_eq!(operation.state, "pending");
    record
}

fn assert_retired_capture(h: &Harness, record: &SandboxRecord, capture: &Checkpoint) {
    assert!(record.planned_checkpoint.is_none());
    assert!(record.planned_checkpoint_revision.is_none());
    assert!(record.planned_checkpoint_epoch.is_none());
    assert!(record.planned_checkpoint_working.is_none());
    assert!(!h.storage.has_checkpoint(&capture.id));
}

async fn abort_pass(pass: tokio::task::JoinHandle<Result<()>>) {
    pass.abort();
    let error = bounded("interrupted progress pass exits", pass)
        .await
        .unwrap_err();
    assert!(error.is_cancelled(), "{error}");
}

async fn failed_capture(h: &Harness, host: &mut Host) -> (SandboxRecord, Checkpoint) {
    host.lifecycle("suspend", A, &new_uuid(), None)
        .await
        .unwrap();
    h.storage
        .fail_checkpoint_after_write
        .store(true, Ordering::SeqCst);
    let result = host.reconcile(A).await;
    h.storage
        .fail_checkpoint_after_write
        .store(false, Ordering::SeqCst);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("checkpoint failed after write")
    );
    let record = host.find(A).unwrap();
    let capture =
        h.storage.checkpoints.lock().unwrap()[record.planned_checkpoint.as_ref().unwrap()].clone();
    assert_eq!(record.planned_checkpoint_revision, Some(record.revision));
    assert_eq!(record.planned_checkpoint_epoch, Some(record.write_epoch));
    assert_eq!(
        record.planned_checkpoint_working.as_deref(),
        Some(record.working.as_ref().unwrap().id.as_str())
    );
    (record, capture)
}

/// An explicitly adversarial durable shape: an older controller retained a
/// capture against a held or sealed working set. The real after-write failure
/// path is covered separately; it cannot naturally leave a live paused writer.
async fn seed_retained_capture(h: &Harness, host: &mut Host) -> Checkpoint {
    let mut record = host.find(A).unwrap();
    let working = record.working.as_ref().unwrap().clone();
    let capture = h.storage.checkpoint(&working, &new_uuid()).await.unwrap();
    record.planned_checkpoint = Some(capture.id.clone());
    record.planned_checkpoint_revision = Some(record.revision);
    record.planned_checkpoint_epoch = Some(record.write_epoch);
    record.planned_checkpoint_working = Some(working.id);
    host.save(&record).unwrap();
    capture
}

fn writer_effects(runtime: &FakeRuntime) -> Vec<String> {
    runtime
        .calls()
        .into_iter()
        .filter(|call| {
            call.starts_with("launch ")
                || call.starts_with("restore ")
                || call.starts_with("resume ")
        })
        .collect()
}

struct SealedPlanFixture {
    host: Host,
    split: SandboxRecord,
    generation: Generation,
    kept: Generation,
    snapshot: pb::Snapshot,
    request: String,
}

/// Start from an actual completed memory capture, interrupted before storage
/// retirement, then reproduce the previous generation-before-selection order.
/// The older filesystem snapshot deliberately lacks the newest working write.
async fn split_memory_capture(h: &mut Harness) -> SealedPlanFixture {
    let mut host = h.host(BOTH);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let working = host.find(A).unwrap().working.unwrap();
    h.storage
        .write_marker(&working, "value", "older-pinned-files");
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    let kept = host
        .generation(host.find(A).unwrap().checkpoint.as_ref().unwrap())
        .unwrap();
    let snapshot = host.create_snapshot(A, "sealed-plan-kept").await.unwrap();
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let working = host.find(A).unwrap().working.unwrap();
    h.storage
        .write_marker(&working, "value", "newest-sealed-plan-files");
    h.guest.track_holds();
    let request = new_uuid();
    host.lifecycle("suspend-memory", A, &request, None)
        .await
        .unwrap();
    let accepted = host.find(A).unwrap();
    let boundary = FakeBoundary::new();
    let cut = boundary.clone();
    let mut worker = host.fork().unwrap();
    worker.sealed_publication_hook = Some(Arc::new(move || {
        let cut = cut.clone();
        Box::pin(async move {
            cut.wait().await;
            Ok(())
        })
    }));
    let pass = tokio::spawn(async move { worker.reconcile(A).await });
    boundary.entered().await;
    let reader = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
    let selected: SandboxRecord = reader.record("sandboxes", A).unwrap().unwrap();
    let generation: Generation = reader
        .record("generations", selected.checkpoint.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert!(generation.memory.is_some());
    assert_eq!(generation.consistency, "memory");
    assert_eq!(
        generation.memory.as_ref().unwrap().hold_token,
        h.guest.held_token().unwrap()
    );
    drop(reader);
    abort_pass(pass).await;
    let mut split = selected;
    split.checkpoint = accepted.checkpoint;
    split.launch_source = LaunchSource::Current;
    split.prepared_generation = None;
    split.planned_checkpoint = Some(generation.id.clone());
    split.planned_checkpoint_revision = Some(split.revision);
    split.planned_checkpoint_epoch = Some(split.write_epoch);
    split.planned_checkpoint_working = Some(split.working.as_ref().unwrap().id.clone());
    split.fence = accepted.fence;
    split.state = "recovery_required".into();
    host.catalog
        .put_record_and_pins("sandboxes", A, &split, &owner(A), &sandbox_pins(&split))
        .unwrap();
    host.gates.sync(&split);
    SealedPlanFixture {
        host,
        split,
        generation,
        kept,
        snapshot,
        request,
    }
}

fn assert_unadopted_sealed_plan(
    h: &Harness,
    expected: &SandboxRecord,
    generation: &Generation,
    kept: &Generation,
    snapshot: &pb::Snapshot,
    request: &str,
) -> SandboxRecord {
    let reader = Catalog::open(&h.dir.path().join("catalog.sqlite")).unwrap();
    let record: SandboxRecord = reader.record("sandboxes", A).unwrap().unwrap();
    assert_eq!(record.desired_execution, DesiredExecution::Suspended);
    assert!(record.suspend_memory);
    assert_eq!(record.generation, expected.generation);
    assert_eq!(record.revision, expected.revision);
    assert_eq!(record.write_epoch, expected.write_epoch);
    assert_eq!(record.pending_operation.as_deref(), Some(request));
    assert_eq!(record.checkpoint, expected.checkpoint);
    assert_eq!(record.launch_source, expected.launch_source);
    assert_eq!(record.prepared_generation, expected.prepared_generation);
    assert_eq!(
        serde_json::to_value(&record.working).unwrap(),
        serde_json::to_value(&expected.working).unwrap()
    );
    assert_eq!(record.planned_working, expected.planned_working);
    assert_eq!(record.planned_checkpoint, expected.planned_checkpoint);
    assert_eq!(
        record.planned_checkpoint_revision,
        expected.planned_checkpoint_revision
    );
    assert_eq!(
        record.planned_checkpoint_epoch,
        expected.planned_checkpoint_epoch
    );
    assert_eq!(
        record.planned_checkpoint_working,
        expected.planned_checkpoint_working
    );
    assert!(record.fence.is_some());
    assert!(!record.ready && !record.admits());
    assert!(record.runtime.is_none() && record.planned_runtime.is_none());
    let operation = reader.operation(request).unwrap().unwrap();
    assert_eq!(operation.id, request);
    assert_eq!(operation.action, "suspend-memory");
    assert_eq!(operation.target, A);
    assert_eq!(operation.generation, expected.generation);
    assert_eq!(operation.state, "pending");
    let stored: Generation = reader
        .record("generations", expected.planned_checkpoint.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(stored).unwrap(),
        serde_json::to_value(generation).unwrap()
    );
    let still_kept: Generation = reader.record("generations", &kept.id).unwrap().unwrap();
    assert_eq!(
        serde_json::to_value(still_kept).unwrap(),
        serde_json::to_value(kept).unwrap()
    );
    let named: NamedSnapshot = reader.record("snapshots", &snapshot.id).unwrap().unwrap();
    assert_eq!(named.generation, kept.id);
    assert!(!named.deleted);
    let pins = reader.references(&generation_key(&kept.id)).unwrap();
    assert!(pins.contains(&snapshot_key(&snapshot.id)));
    assert!(pins.contains(&owner(A)));
    assert!(h.storage.has_checkpoint(&kept.payload.id));
    record
}

/// A checkpoint exists even though capture returned an error. Reopening W for
/// another writer must retire that capture, not allow a later Suspend to reuse
/// it and delete the newer contents of W.
#[tokio::test]
async fn failed_checkpoint_after_write_cannot_replace_writes_after_a_superseding_start() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = runtime(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        let working = before.working.clone().unwrap();
        let old_incarnation = before.runtime.unwrap().id;
        h.storage
            .write_marker(&working, "value", "before-failed-capture");
        let suspend = new_uuid();
        host.lifecycle("suspend", A, &suspend, Some(before.revision))
            .await
            .unwrap();
        h.storage
            .fail_checkpoint_after_write
            .store(true, Ordering::SeqCst);
        assert!(host.reconcile(A).await.is_err());
        let interrupted = host.find(A).unwrap();
        let abandoned = interrupted
            .planned_checkpoint
            .clone()
            .expect("capture plan was lost");
        assert!(
            h.storage.has_checkpoint(&abandoned),
            "fault did not occur after snapshot creation"
        );
        assert_eq!(interrupted.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            interrupted.planned_checkpoint_revision,
            Some(interrupted.revision)
        );
        assert_eq!(
            interrupted.planned_checkpoint_epoch,
            Some(interrupted.write_epoch)
        );
        assert_eq!(
            interrupted.planned_checkpoint_working.as_deref(),
            Some(working.id.as_str())
        );
        assert!(runtime.live().is_empty());
        assert_pending(
            &host,
            &suspend,
            "suspend",
            before.generation + 1,
            before.revision + 1,
        );

        let start = new_uuid();
        host.lifecycle("start", A, &start, Some(interrupted.revision))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        assert_pending(
            &host,
            &start,
            "start",
            interrupted.generation + 1,
            interrupted.revision + 1,
        );
        let superseded = assert_operation(
            &host,
            &suspend,
            "suspend",
            interrupted.generation,
            "failed",
            pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
        );
        assert_eq!(superseded.error_code.as_deref(), Some("aborted"));
        assert!(superseded.error.as_ref().unwrap().contains(&start));
        h.storage
            .fail_checkpoint_after_write
            .store(false, Ordering::SeqCst);
        host.reconcile(A).await.unwrap();
        let reopened = assert_running(&host, &runtime, accepted.generation, accepted.revision);
        assert_ne!(reopened.runtime.as_ref().unwrap().id, old_incarnation);
        assert_eq!(reopened.working.as_ref().unwrap().uuid, working.uuid);
        assert!(reopened.write_epoch > interrupted.write_epoch);
        assert!(reopened.planned_checkpoint.is_none());
        assert!(reopened.planned_checkpoint_revision.is_none());
        assert!(reopened.planned_checkpoint_epoch.is_none());
        assert!(reopened.planned_checkpoint_working.is_none());
        assert!(
            !h.storage.has_checkpoint(&abandoned),
            "abandoned capture remained reusable"
        );
        assert_marker(
            &h,
            reopened.working.as_ref().unwrap(),
            "before-failed-capture",
        );
        assert_operation(
            &host,
            &start,
            "start",
            accepted.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );

        h.storage.write_marker(
            reopened.working.as_ref().unwrap(),
            "value",
            "after-superseding-start",
        );
        let latest_suspend = new_uuid();
        host.lifecycle_converged("suspend", A, &latest_suspend, Some(reopened.revision))
            .await
            .unwrap();
        let sealed = host.find(A).unwrap();
        assert_ne!(sealed.checkpoint.as_deref(), Some(abandoned.as_str()));
        assert_eq!(sealed.generation, reopened.generation + 1);
        assert_eq!(sealed.revision, reopened.revision + 1);
        assert_eq!(sealed.prepared_generation, sealed.checkpoint);
        assert_marker(
            &h,
            sealed.working.as_ref().unwrap(),
            "after-superseding-start",
        );
        let latest_start = new_uuid();
        host.lifecycle_converged("start", A, &latest_start, Some(sealed.revision))
            .await
            .unwrap();
        let after = assert_running(&host, &runtime, sealed.generation + 1, sealed.revision + 1);
        assert_marker(
            &h,
            after.working.as_ref().unwrap(),
            "after-superseding-start",
        );
        assert_operation(
            &host,
            &latest_suspend,
            "suspend",
            sealed.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );
        assert_operation(
            &host,
            &latest_start,
            "start",
            after.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );
        assert_eq!(
            host.catalog.operation(&suspend).unwrap().unwrap(),
            superseded
        );
    }
}

/// Each old Suspend is superseded after it has reached a different storage
/// effect. Its returned progress may retain owned identities, never complete
/// the new Start or reopen admission on its behalf.
#[tokio::test]
async fn storage_progress_supersession_preserves_latest_operation_and_marker_bearing_identity() {
    for kind in [GVISOR, FIRECRACKER] {
        for stage in [
            "checkpoint-before",
            "checkpoint-after",
            "retire-working",
            "prepared-clone",
        ] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = runtime(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            let initial = host.find(A).unwrap().working.unwrap();
            h.storage
                .write_marker(&initial, "value", "older-selected-checkpoint");
            host.lifecycle_converged("suspend", A, "", None)
                .await
                .unwrap();
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let before = host.find(A).unwrap();
            let working = before.working.clone().unwrap();
            let old_incarnation = before.runtime.unwrap().id;
            h.storage.write_marker(&working, "value", stage);
            let suspend = new_uuid();
            host.lifecycle("suspend", A, &suspend, Some(before.revision))
                .await
                .unwrap();
            let boundary = FakeBoundary::new();
            match stage {
                "checkpoint-before" => {
                    *h.storage.checkpoint_before.lock().unwrap() = Some(boundary.clone())
                }
                "checkpoint-after" => {
                    *h.storage.checkpoint_after.lock().unwrap() = Some(boundary.clone())
                }
                "retire-working" => {
                    *h.storage.delete_working_before.lock().unwrap() = Some(boundary.clone())
                }
                "prepared-clone" => *h.storage.clone_after.lock().unwrap() = Some(boundary.clone()),
                _ => unreachable!(),
            }
            let mut worker = host.fork().unwrap();
            let pass = tokio::spawn(async move { worker.reconcile(A).await });
            boundary.entered().await;
            let at_boundary = host.find(A).unwrap();
            assert_pending(
                &host,
                &suspend,
                "suspend",
                before.generation + 1,
                before.revision + 1,
            );
            assert!(
                runtime.live().is_empty(),
                "{stage}: checkpoint work retained a writer"
            );
            let boundary_working = if stage == "prepared-clone" {
                let id = at_boundary
                    .planned_working
                    .as_ref()
                    .expect("clone identity was not durable");
                let clone = h.storage.working.lock().unwrap().get(id).cloned().unwrap();
                assert_ne!(clone.uuid, working.uuid);
                assert_marker(&h, &clone, stage);
                clone
            } else {
                assert_eq!(at_boundary.working.as_ref().unwrap().uuid, working.uuid);
                assert_marker(&h, &working, stage);
                working.clone()
            };
            if stage == "checkpoint-after" {
                assert!(
                    h.storage
                        .has_checkpoint(at_boundary.planned_checkpoint.as_ref().unwrap())
                );
            }
            if matches!(stage, "retire-working" | "prepared-clone") {
                assert_ne!(
                    at_boundary.checkpoint, before.checkpoint,
                    "{stage}: never published the new capture"
                );
                if stage == "retire-working" {
                    assert_eq!(at_boundary.prepared_generation, at_boundary.checkpoint);
                } else {
                    assert!(at_boundary.working.is_none());
                    assert!(at_boundary.prepared_generation.is_none());
                }
            }

            let start = new_uuid();
            host.lifecycle("start", A, &start, Some(at_boundary.revision))
                .await
                .unwrap();
            let latest = host.find(A).unwrap();
            assert_eq!(latest.desired_execution, DesiredExecution::Running);
            assert_pending(
                &host,
                &start,
                "start",
                at_boundary.generation + 1,
                at_boundary.revision + 1,
            );
            let superseded = assert_operation(
                &host,
                &suspend,
                "suspend",
                at_boundary.generation,
                "failed",
                pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
            );
            assert!(superseded.error.as_ref().unwrap().contains(&start));
            boundary.release();
            assert!(
                bounded("superseded storage pass", pass)
                    .await
                    .unwrap()
                    .is_err(),
                "{stage}"
            );
            assert_pending(&host, &start, "start", latest.generation, latest.revision);
            let stale = host.find(A).unwrap();
            assert_eq!(stale.desired_execution, DesiredExecution::Running);
            assert!(
                stale.runtime.is_none(),
                "{stage}: stale Suspend launched a writer"
            );
            if stage.starts_with("checkpoint-") {
                assert_eq!(
                    stale.working.as_ref().unwrap().uuid,
                    working.uuid,
                    "{stage}"
                );
                assert_marker(&h, stale.working.as_ref().unwrap(), stage);
            }
            // A completed primitive must either remain durably owned or have
            // been cleaned up; it cannot leave an untracked prepared clone.
            if h.storage
                .working
                .lock()
                .unwrap()
                .contains_key(&boundary_working.id)
            {
                assert!(
                    stale
                        .working
                        .as_ref()
                        .is_some_and(|w| w.uuid == boundary_working.uuid)
                        || stale.planned_working.as_deref() == Some(boundary_working.id.as_str()),
                    "{stage}: marker-bearing progress lost its durable identity: {stale:?}"
                );
            }
            host.reconcile(A).await.unwrap();
            let running = assert_running(&host, &runtime, latest.generation, latest.revision);
            assert_ne!(running.runtime.as_ref().unwrap().id, old_incarnation);
            assert_marker(&h, running.working.as_ref().unwrap(), stage);
            if stage.starts_with("checkpoint-") {
                assert_eq!(running.working.as_ref().unwrap().uuid, working.uuid);
            }
            assert_operation(
                &host,
                &start,
                "start",
                latest.generation,
                "completed",
                pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
            );
            // Prove any abandoned capture is also ineligible for the next
            // suspension after this newly opened writer changes the files.
            h.storage.write_marker(
                running.working.as_ref().unwrap(),
                "value",
                "written-after-supersession",
            );
            host.lifecycle_converged("suspend", A, "", None)
                .await
                .unwrap();
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let after = assert_running(&host, &runtime, latest.generation + 2, latest.revision + 2);
            assert_marker(
                &h,
                after.working.as_ref().unwrap(),
                "written-after-supersession",
            );
            assert_eq!(
                host.catalog.operation(&suspend).unwrap().unwrap(),
                superseded
            );
        }
    }
}

/// Release has succeeded in the guest but its old Start has not seen the
/// response. A newer Pause must remain unready and pending until its own pass
/// holds and verifies that exact incarnation.
#[tokio::test]
async fn successful_release_response_cannot_settle_or_admit_a_superseding_pause() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = runtime(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        h.guest.track_holds();
        host.lifecycle_converged("pause", A, "", None)
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        let incarnation = before.runtime.as_ref().unwrap().id.clone();
        let working = before.working.as_ref().unwrap().clone();
        h.storage
            .write_marker(&working, "value", "release-boundary");
        let old_hold = h.guest.held_token().unwrap();
        let start = new_uuid();
        host.lifecycle("start", A, &start, Some(before.revision))
            .await
            .unwrap();
        let starting = host.find(A).unwrap();
        let boundary = h.guest.pause_next_release();
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await; // Release applied; only its response is held.
        assert!(h.guest.held_token().is_none());
        assert_eq!(
            h.guest.releases().as_slice(),
            std::slice::from_ref(&old_hold)
        );
        assert!(runtime.frozen().is_empty());
        assert!(!host.find(A).unwrap().admits());
        assert_pending(
            &host,
            &start,
            "start",
            starting.generation,
            starting.revision,
        );
        let pause = new_uuid();
        host.lifecycle("pause", A, &pause, Some(starting.revision))
            .await
            .unwrap();
        let latest = host.find(A).unwrap();
        assert_pending(
            &host,
            &pause,
            "pause",
            starting.generation + 1,
            starting.revision + 1,
        );
        let superseded = assert_operation(
            &host,
            &start,
            "start",
            starting.generation,
            "failed",
            pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
        );
        boundary.release();
        assert!(
            bounded("superseded guest Release pass", pass)
                .await
                .unwrap()
                .is_err()
        );
        assert_pending(&host, &pause, "pause", latest.generation, latest.revision);
        let stale = host.find(A).unwrap();
        assert_eq!(stale.desired_execution, DesiredExecution::Paused);
        assert_eq!(stale.runtime.as_ref().unwrap().id, incarnation);
        assert_eq!(stale.working.as_ref().unwrap().uuid, working.uuid);
        assert!(h.guest.held_token().is_none());
        host.reconcile(A).await.unwrap();
        let paused = host.find(A).unwrap();
        assert_eq!(paused.desired_execution, DesiredExecution::Paused);
        assert_eq!(paused.state, "paused");
        assert_eq!(paused.generation, latest.generation);
        assert_eq!(paused.observed_generation, latest.generation);
        assert_eq!(paused.revision, latest.revision);
        assert!(paused.pending_operation.is_none());
        assert!(!paused.ready && !paused.admits());
        assert_eq!(paused.runtime.as_ref().unwrap().id, incarnation);
        assert_eq!(paused.working.as_ref().unwrap().uuid, working.uuid);
        let latest_hold = h
            .guest
            .held_token()
            .expect("new Pause did not Hold the guest");
        assert_eq!(
            paused.guest_hold_token.as_deref(),
            Some(latest_hold.as_str())
        );
        assert_eq!(runtime.frozen(), BTreeSet::from([incarnation.clone()]));
        assert_eq!(runtime.live(), BTreeSet::from([incarnation]));
        assert_eq!(runtime.launches(), 1);
        assert_eq!(runtime.writer_overlap_count(), 0);
        assert_marker(&h, &working, "release-boundary");
        assert_operation(
            &host,
            &pause,
            "pause",
            latest.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );
        assert_eq!(host.catalog.operation(&start).unwrap().unwrap(), superseded);
        host.lifecycle_converged("start", A, "", Some(paused.revision))
            .await
            .unwrap();
        assert_running(&host, &runtime, paused.generation + 1, paused.revision + 1);
        assert!(h.guest.held_token().is_none());
        assert_eq!(h.guest.releases(), [old_hold, latest_hold]);
    }
}

/// Execution stays Suspended throughout: only the requested mode changes.
/// Generation, command revision, immutable operation identity and observed
/// checkpoint mode must not be accidentally coupled.
#[tokio::test]
async fn memory_to_filesystem_mode_only_command_advances_generation_once_and_replays_exactly() {
    let mut h = Harness::new();
    let mut host = h.host(BOTH);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let running = host.find(A).unwrap();
    h.storage.write_marker(
        running.working.as_ref().unwrap(),
        "value",
        "memory-mode-files",
    );
    let memory_request = new_uuid();
    host.lifecycle_converged("suspend-memory", A, &memory_request, Some(running.revision))
        .await
        .unwrap();
    let memory = host.find(A).unwrap();
    assert_eq!(memory.desired_execution, DesiredExecution::Suspended);
    assert!(memory.suspend_memory);
    assert_eq!(memory.generation, running.generation + 1);
    assert_eq!(memory.revision, running.revision + 1);
    let memory_checkpoint = memory.checkpoint.as_ref().unwrap().clone();
    let saved = host.generation(&memory_checkpoint).unwrap();
    assert!(saved.memory.is_some());
    assert_eq!(saved.consistency, "memory");
    assert_eq!(
        host.get(A).unwrap().suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_MEMORY as i32
    );
    let memory_operation = assert_operation(
        &host,
        &memory_request,
        "suspend-memory",
        memory.generation,
        "completed",
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
    );
    // A mode-only command cannot rewrite a memory generation that is also a
    // named snapshot's immutable warm-start source.
    let snapshot = host.create_snapshot(A, "memory-mode-source").await.unwrap();
    assert_eq!(
        host.snapshot_by_id(&snapshot.id).unwrap().generation,
        memory_checkpoint
    );
    let before = host.find(A).unwrap();
    let working = before.working.as_ref().unwrap().clone();
    assert_eq!(before.generation, memory.generation);
    assert_eq!(before.revision, memory.revision);
    assert_eq!(before.prepared_generation, before.checkpoint);
    let runtime_calls = h.vm.calls();
    let request = new_uuid();
    let accepted = host
        .lifecycle("suspend", A, &request, Some(before.revision))
        .await
        .unwrap();
    let pending = host.find(A).unwrap();
    assert_eq!(pending.desired_execution, DesiredExecution::Suspended);
    assert!(!pending.suspend_memory);
    assert_eq!(pending.generation, before.generation + 1);
    assert_eq!(pending.revision, before.revision + 1);
    assert_eq!(pending.status_version, before.status_version + 1);
    assert_eq!(pending.observed_generation, before.generation);
    assert_eq!(pending.working.as_ref().unwrap().uuid, working.uuid);
    assert_eq!(
        pending.checkpoint.as_deref(),
        Some(memory_checkpoint.as_str())
    );
    assert_pending(
        &host,
        &request,
        "suspend",
        pending.generation,
        pending.revision,
    );
    assert_eq!(accepted.generation, pending.generation);
    assert_eq!(accepted.revision, pending.revision);
    assert_eq!(accepted.operation_id, request);
    assert_eq!(
        accepted.spec.as_option().unwrap().execution.to_i32(),
        pb::SandboxExecution::SANDBOX_EXECUTION_SUSPENDED as i32
    );
    assert_eq!(
        accepted.status.as_option().unwrap().observed_generation,
        before.generation
    );
    // Until reconciliation, observed mode truthfully describes the selected
    // checkpoint, not the newly requested filesystem semantics.
    assert_eq!(
        accepted.suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_MEMORY as i32
    );
    let accepted_operation = host.catalog.operation(&request).unwrap().unwrap();
    let frozen_intent = host.catalog.operation_intent(&request).unwrap().unwrap();
    assert_eq!(
        frozen_intent["expected_revision"].as_u64(),
        Some(before.revision)
    );
    assert_eq!(
        frozen_intent["generation"].as_u64(),
        Some(pending.generation)
    );
    let replay = host
        .lifecycle("suspend", A, &request, Some(before.revision))
        .await
        .unwrap();
    assert_eq!(replay, accepted);
    assert_eq!(host.find(A).unwrap().revision, pending.revision);
    assert_eq!(host.find(A).unwrap().generation, pending.generation);
    assert_eq!(host.find(A).unwrap().status_version, pending.status_version);
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        accepted_operation
    );
    assert_eq!(
        code_of(
            &host
                .lifecycle("suspend", A, &request, Some(pending.revision))
                .await
                .unwrap_err()
        ),
        Code::Aborted,
        "same action/target with a different original CAS was accepted as replay"
    );
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        accepted_operation
    );

    host.reconcile(A).await.unwrap();
    let after = host.find(A).unwrap();
    assert_eq!(after.desired_execution, DesiredExecution::Suspended);
    assert!(!after.suspend_memory);
    assert_eq!(after.state, "suspended");
    assert_eq!(after.generation, pending.generation);
    assert_eq!(after.revision, pending.revision);
    assert_eq!(after.observed_generation, after.generation);
    assert!(after.status_version > pending.status_version);
    assert!(!after.ready && !after.admits());
    assert!(after.pending_operation.is_none());
    assert!(after.runtime.is_none() && after.planned_runtime.is_none());
    assert_eq!(after.prepared_generation, after.checkpoint);
    assert_ne!(
        after.checkpoint.as_deref(),
        Some(memory_checkpoint.as_str())
    );
    let filesystem = host.generation(after.checkpoint.as_ref().unwrap()).unwrap();
    assert!(
        filesystem.memory.is_none(),
        "mode-only convergence retained warm-restore state"
    );
    assert_eq!(filesystem.consistency, "filesystem/crash");
    assert_marker(&h, after.working.as_ref().unwrap(), "memory-mode-files");
    assert_eq!(
        h.vm.calls(),
        runtime_calls,
        "mode conversion launched, restored or mutated a runtime"
    );
    assert!(h.vm.live().is_empty());
    assert_eq!(h.vm.writer_overlap_count(), 0);
    assert_eq!(
        host.generation(&memory_checkpoint).unwrap().memory,
        saved.memory
    );
    assert_eq!(
        host.generation(&memory_checkpoint).unwrap().payload.uuid,
        saved.payload.uuid
    );
    assert!(
        h.storage.has_checkpoint(&saved.payload.id),
        "pinned memory payload was collected"
    );
    assert_eq!(
        host.snapshot_by_id(&snapshot.id).unwrap().generation,
        memory_checkpoint
    );
    let public = host.get(A).unwrap();
    assert_eq!(
        public.suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_FILESYSTEM as i32
    );
    assert_eq!(
        public.state.to_i32(),
        pb::SandboxState::SANDBOX_STATE_SUSPENDED as i32
    );
    assert_eq!(public.generation, after.generation);
    assert_eq!(public.revision, after.revision);
    let status = public.status.as_option().unwrap();
    assert_eq!(status.observed_generation, after.generation);
    assert_eq!(
        status.phase.to_i32(),
        pb::SandboxState::SANDBOX_STATE_SUSPENDED as i32
    );
    assert!(status.incarnation_id.is_empty());
    let ready = status
        .conditions
        .iter()
        .find(|c| c.r#type == "Ready")
        .unwrap();
    assert_eq!(
        ready.status.to_i32(),
        pb::ConditionStatus::CONDITION_STATUS_FALSE as i32
    );
    assert_eq!(ready.reason, "Suspended");
    assert_eq!(ready.observed_generation, after.generation);
    let completed = assert_operation(
        &host,
        &request,
        "suspend",
        pending.generation,
        "completed",
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
    );
    assert_eq!(
        completed.result.as_ref().unwrap()["sandbox"],
        serde_json::to_value(&public).unwrap()
    );
    assert_eq!(
        host.lifecycle("suspend", A, &request, Some(before.revision))
            .await
            .unwrap(),
        public
    );
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        completed
    );
    assert_eq!(
        host.catalog.operation_intent(&request).unwrap().unwrap(),
        frozen_intent
    );
    assert_eq!(
        host.catalog.operation(&memory_request).unwrap().unwrap(),
        memory_operation
    );
    for _ in 0..2 {
        host.reconcile(A).await.unwrap();
    }
    let stable = host.find(A).unwrap();
    assert_eq!(stable.generation, after.generation);
    assert_eq!(stable.revision, after.revision);
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap(),
        completed
    );
    // Replaying the older memory command returns historical convergence but
    // must not reverse the current filesystem target or its accepted epochs.
    host.lifecycle("suspend-memory", A, &memory_request, Some(running.revision))
        .await
        .unwrap();
    let current = host.find(A).unwrap();
    assert!(!current.suspend_memory);
    assert_eq!(current.generation, after.generation);
    assert_eq!(current.revision, after.revision);
    assert_eq!(
        host.get(A).unwrap().suspend_mode.to_i32(),
        pb::SuspendMode::SUSPEND_MODE_FILESYSTEM as i32
    );
    assert_eq!(
        host.catalog.operation(&memory_request).unwrap().unwrap(),
        memory_operation
    );
}

/// The command record and epoch must be durable before a writer-opening
/// primitive begins, not merely after it returns. A process loss
/// at each entry must leave the abandoned capture permanently ineligible.
#[tokio::test]
async fn writer_entry_persists_epoch_and_capture_retirement_before_effect_and_survives_crash() {
    for kind in [GVISOR, FIRECRACKER] {
        for stage in [
            "launch",
            "restore",
            "resume",
            "release",
            "warm-release",
            "suspend-resume",
        ] {
            if kind != FIRECRACKER && matches!(stage, "restore" | "warm-release") {
                continue;
            }
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = runtime(&h, kind);
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            let working = host.find(A).unwrap().working.unwrap();
            h.storage.write_marker(&working, "value", stage);
            h.guest.track_holds();
            let capture = if stage == "launch" {
                let (_, capture) = failed_capture(&h, &mut host).await;
                capture
            } else {
                if matches!(stage, "restore" | "warm-release") {
                    host.lifecycle_converged("suspend-memory", A, "", None)
                        .await
                        .unwrap();
                } else {
                    host.lifecycle_converged("pause", A, "", None)
                        .await
                        .unwrap();
                    if stage == "release" {
                        // A real interrupted Start leaves a resumed but still
                        // host-held incarnation. The next Start reaches owned
                        // Release directly, without a second resume epoch.
                        host.lifecycle("start", A, &new_uuid(), None).await.unwrap();
                        let probe = h.guest.pause_next_probe();
                        let mut worker = host.fork().unwrap();
                        let pass = tokio::spawn(async move { worker.reconcile(A).await });
                        probe.entered().await;
                        abort_pass(pass).await;
                        probe.release();
                        assert_eq!(host.find(A).unwrap().state, "running");
                        assert!(h.guest.held_token().is_some());
                    }
                }
                seed_retained_capture(&h, &mut host).await
            };
            let before = host.find(A).unwrap();
            let action = if stage == "suspend-resume" {
                "suspend"
            } else {
                "start"
            };
            let request = new_uuid();
            host.lifecycle(action, A, &request, Some(before.revision))
                .await
                .unwrap();
            let accepted = host.find(A).unwrap();
            let runtime_boundary = FakeBoundary::new();
            let guest_boundary = if matches!(stage, "release" | "warm-release") {
                Some(h.guest.pause_next_release_before())
            } else {
                match stage {
                    "resume" | "suspend-resume" => {
                        *runtime.resume_before.lock().unwrap() = Some(runtime_boundary.clone())
                    }
                    _ => *runtime.launch_boundary.lock().unwrap() = Some(runtime_boundary.clone()),
                }
                None
            };
            let launches = runtime.launches();
            let calls = runtime.calls();
            let releases = h.guest.releases();
            let owned_hold = h.guest.held_token();
            let mut worker = host.fork().unwrap();
            let pass = tokio::spawn(async move { worker.reconcile(A).await });
            if let Some(boundary) = &guest_boundary {
                boundary.entered().await;
            } else {
                runtime_boundary.entered().await;
            }
            let increments = if stage == "warm-release" { 2 } else { 1 };
            let durable =
                assert_durable_pending(&h, &accepted, &request, before.write_epoch + increments);
            assert_retired_capture(&h, &durable, &capture);
            assert_eq!(durable.launch_source, LaunchSource::Current);
            assert!(durable.prepared_generation.is_none());
            assert_eq!(
                durable.working.as_ref().unwrap().uuid,
                before.working.as_ref().unwrap().uuid
            );
            assert_marker(&h, durable.working.as_ref().unwrap(), stage);
            match stage {
                "launch" | "restore" => {
                    assert!(
                        runtime.live().is_empty(),
                        "{stage}: primitive already opened a writer"
                    );
                    assert_eq!(runtime.launches(), launches);
                }
                "resume" | "suspend-resume" => {
                    assert!(
                        runtime
                            .frozen()
                            .contains(&before.runtime.as_ref().unwrap().id)
                    );
                    assert_eq!(
                        runtime.calls(),
                        calls,
                        "{stage}: resume effect happened before entry"
                    );
                }
                _ => {
                    assert_eq!(h.guest.held_token(), owned_hold);
                    assert!(owned_hold.is_some());
                    assert_eq!(
                        h.guest.releases(),
                        releases,
                        "Release was attempted before its entry gate"
                    );
                }
            }
            assert_eq!(runtime.writer_overlap_count(), 0);
            abort_pass(pass).await;
            // An in-memory guest handler may outlive its cancelled client;
            // unblock that old transport before replacing the incarnation.
            if let Some(boundary) = guest_boundary {
                boundary.release();
            }
            drop(host);
            let mut host = h.host(BOTH);
            host.recover().await.unwrap();
            let recovered = assert_durable_pending(&h, &accepted, &request, durable.write_epoch);
            assert_retired_capture(&h, &recovered, &capture);
            host.reconcile(A).await.unwrap();
            assert_operation(
                &host,
                &request,
                action,
                accepted.generation,
                "completed",
                pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
            );
            if action == "suspend" {
                assert_eq!(host.find(A).unwrap().state, "suspended");
                host.lifecycle_converged("start", A, "", None)
                    .await
                    .unwrap();
            }
            let running = host.find(A).unwrap();
            assert_running(&host, &runtime, running.generation, running.revision);
            assert_marker(&h, running.working.as_ref().unwrap(), stage);
            h.storage.write_marker(
                running.working.as_ref().unwrap(),
                "value",
                "written-after-entry-crash",
            );
            host.lifecycle_converged("suspend", A, "", None)
                .await
                .unwrap();
            host.lifecycle_converged("start", A, "", None)
                .await
                .unwrap();
            let after = host.find(A).unwrap();
            assert_running(&host, &runtime, after.generation, after.revision);
            assert_marker(
                &h,
                after.working.as_ref().unwrap(),
                "written-after-entry-crash",
            );
            assert!(!h.storage.has_checkpoint(&capture.id));
        }
    }
}

/// Failed cleanup must retain exact ownership and keep every writer closed,
/// including after a second daemon restart.
#[tokio::test]
async fn abandoned_capture_cleanup_failure_blocks_start_across_reopen_until_exact_retirement() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = runtime(&h, kind);
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let working = host.find(A).unwrap().working.unwrap();
        h.storage
            .write_marker(&working, "value", "cleanup-owned-current-files");
        let (interrupted, capture) = failed_capture(&h, &mut host).await;
        let request = new_uuid();
        host.lifecycle("start", A, &request, Some(interrupted.revision))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        let effects = writer_effects(&runtime);
        h.storage
            .fail_delete_checkpoint
            .store(true, Ordering::SeqCst);
        for restart in 0..3 {
            if restart != 0 {
                drop(host);
                host = h.host(BOTH);
                host.recover().await.unwrap();
            }
            let error = host.reconcile(A).await.unwrap_err();
            assert!(format!("{error:#}").contains("checkpoint teardown failed"));
            let durable = assert_durable_pending(&h, &accepted, &request, interrupted.write_epoch);
            assert_eq!(durable.planned_checkpoint, interrupted.planned_checkpoint);
            assert_eq!(
                durable.planned_checkpoint_revision,
                interrupted.planned_checkpoint_revision
            );
            assert_eq!(
                durable.planned_checkpoint_epoch,
                interrupted.planned_checkpoint_epoch
            );
            assert_eq!(
                durable.planned_checkpoint_working,
                interrupted.planned_checkpoint_working
            );
            assert_eq!(
                h.storage.checkpoints.lock().unwrap()[&capture.id].uuid,
                capture.uuid
            );
            assert_eq!(durable.working.as_ref().unwrap().uuid, working.uuid);
            assert_marker(&h, &working, "cleanup-owned-current-files");
            assert_eq!(
                writer_effects(&runtime),
                effects,
                "cleanup failure opened a writer"
            );
            assert!(runtime.live().is_empty());
            assert!(h.guest.releases().is_empty());
            assert_pending(
                &host,
                &request,
                "start",
                accepted.generation,
                accepted.revision,
            );
        }
        h.storage
            .fail_delete_checkpoint
            .store(false, Ordering::SeqCst);
        let boundary = FakeBoundary::new();
        *runtime.launch_boundary.lock().unwrap() = Some(boundary.clone());
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await;
        let entry = assert_durable_pending(&h, &accepted, &request, interrupted.write_epoch + 1);
        assert_retired_capture(&h, &entry, &capture);
        assert_eq!(entry.launch_source, LaunchSource::Current);
        assert!(entry.prepared_generation.is_none());
        assert_eq!(writer_effects(&runtime), effects);
        assert!(runtime.live().is_empty());
        abort_pass(pass).await;
        drop(host);
        let mut host = h.host(BOTH);
        host.recover().await.unwrap();
        host.reconcile(A).await.unwrap();
        let running = assert_running(&host, &runtime, accepted.generation, accepted.revision);
        assert_eq!(running.working.as_ref().unwrap().uuid, working.uuid);
        assert_marker(&h, &working, "cleanup-owned-current-files");
        assert_operation(
            &host,
            &request,
            "start",
            accepted.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );
        h.storage
            .write_marker(&working, "value", "after-cleanup-retry-and-crash");
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let after = host.find(A).unwrap();
        assert_running(&host, &runtime, after.generation, after.revision);
        assert_marker(
            &h,
            after.working.as_ref().unwrap(),
            "after-cleanup-retry-and-crash",
        );
    }
}

/// Only disposable, identity-verified prepared copies may be recovered from a
/// pinned sealed memory source. Conversion must not manufacture RAM or capture
/// a foreign replacement working set.
#[tokio::test]
async fn memory_to_filesystem_conversion_recovers_disposable_clones_and_refuses_foreign_identity() {
    for fault in [
        "missing",
        "initial-before",
        "initial-after",
        "conversion-before",
        "conversion-after",
        "clone-failure",
        "uuid-mismatch",
    ] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        host.create_converged(intent(A, on(FIRECRACKER, plain())))
            .await
            .unwrap();
        let working = host.find(A).unwrap().working.unwrap();
        h.storage
            .write_marker(&working, "value", "sealed-memory-source-files");
        let memory_request = new_uuid();
        host.lifecycle("suspend-memory", A, &memory_request, None)
            .await
            .unwrap();
        if fault.starts_with("initial-") {
            let boundary = FakeBoundary::new();
            if fault == "initial-before" {
                *h.storage.clone_before.lock().unwrap() = Some(boundary.clone());
            } else {
                *h.storage.clone_after.lock().unwrap() = Some(boundary.clone());
            }
            let mut worker = host.fork().unwrap();
            let pass = tokio::spawn(async move { worker.reconcile(A).await });
            boundary.entered().await;
            let durable = host.find(A).unwrap();
            assert_eq!(durable.state, "suspended");
            assert!(durable.working.is_none());
            assert!(durable.planned_working.is_some());
            abort_pass(pass).await;
        } else {
            host.reconcile(A).await.unwrap();
        }
        let memory = host.find(A).unwrap();
        let source = host
            .generation(memory.checkpoint.as_ref().unwrap())
            .unwrap();
        assert!(source.memory.is_some());
        let snapshot = host
            .create_snapshot(A, "memory-recovery-source")
            .await
            .unwrap();
        let calls = h.vm.calls();
        let mut foreign = None;
        if fault == "uuid-mismatch" {
            let expected = memory.working.as_ref().unwrap();
            let replacement = WorkingSet {
                id: expected.id.clone(),
                uuid: new_uuid(),
            };
            h.storage
                .working
                .lock()
                .unwrap()
                .insert(expected.id.clone(), replacement.clone());
            h.storage
                .markers
                .lock()
                .unwrap()
                .get_mut(&expected.id)
                .unwrap()
                .insert("value".into(), "foreign-contents".into());
            foreign = Some(replacement);
        } else if !fault.starts_with("initial-") {
            h.storage
                .delete_working(memory.working.as_ref().unwrap())
                .await
                .unwrap();
        }
        if fault.starts_with("initial-") {
            drop(host);
            host = h.host(BOTH);
            host.recover().await.unwrap();
        }
        let before = host.find(A).unwrap();
        let request = new_uuid();
        host.lifecycle("suspend", A, &request, Some(before.revision))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        assert_eq!(accepted.generation, before.generation + 1);
        assert_eq!(accepted.revision, before.revision + 1);
        if fault.starts_with("conversion-") {
            let boundary = FakeBoundary::new();
            if fault == "conversion-before" {
                *h.storage.clone_before.lock().unwrap() = Some(boundary.clone());
            } else {
                *h.storage.clone_after.lock().unwrap() = Some(boundary.clone());
            }
            let mut worker = host.fork().unwrap();
            let pass = tokio::spawn(async move { worker.reconcile(A).await });
            boundary.entered().await;
            let entry = assert_durable_pending(&h, &accepted, &request, before.write_epoch);
            assert!(entry.working.is_none());
            assert!(entry.planned_working.is_some());
            assert_eq!(entry.checkpoint.as_deref(), Some(source.id.as_str()));
            abort_pass(pass).await;
            drop(host);
            host = h.host(BOTH);
            host.recover().await.unwrap();
            assert_durable_pending(&h, &accepted, &request, before.write_epoch);
        }
        if fault == "clone-failure" {
            h.storage
                .fail_clone_checkpoint
                .store(true, Ordering::SeqCst);
        }
        if matches!(fault, "clone-failure" | "uuid-mismatch") {
            let storage_calls = h.storage.calls();
            for restart in 0..2 {
                if restart != 0 {
                    drop(host);
                    host = h.host(BOTH);
                    host.recover().await.unwrap();
                }
                let error = host.reconcile(A).await.unwrap_err();
                if fault == "clone-failure" {
                    assert_eq!(code_of(&error), Code::Unavailable);
                    assert!(
                        error
                            .to_string()
                            .contains("sealed source could not be prepared")
                    );
                } else {
                    assert_eq!(code_of(&error), Code::FailedPrecondition);
                    assert!(
                        error
                            .to_string()
                            .contains("prepared working-set identity changed")
                    );
                    assert_eq!(
                        h.storage.calls(),
                        storage_calls,
                        "foreign object was captured or deleted"
                    );
                    let foreign = foreign.as_ref().unwrap();
                    assert_eq!(
                        h.storage.working.lock().unwrap()[&foreign.id].uuid,
                        foreign.uuid
                    );
                    assert_marker(&h, foreign, "foreign-contents");
                }
                let pending = assert_durable_pending(&h, &accepted, &request, before.write_epoch);
                assert_eq!(pending.checkpoint.as_deref(), Some(source.id.as_str()));
                assert_eq!(
                    pending.launch_source,
                    LaunchSource::Checkpoint {
                        generation: source.id.clone()
                    }
                );
                assert!(pending.controller_error.is_some());
                assert_eq!(
                    host.get(A).unwrap().suspend_mode.to_i32(),
                    pb::SuspendMode::SUSPEND_MODE_MEMORY as i32
                );
                assert_eq!(h.vm.calls(), calls);
                assert!(h.vm.live().is_empty());
            }
            if fault == "uuid-mismatch" {
                assert_eq!(host.generation(&source.id).unwrap().memory, source.memory);
                assert_eq!(
                    host.snapshot_by_id(&snapshot.id).unwrap().generation,
                    source.id
                );
                assert!(h.storage.has_checkpoint(&source.payload.id));
                continue;
            }
            h.storage
                .fail_clone_checkpoint
                .store(false, Ordering::SeqCst);
        }
        host.reconcile(A).await.unwrap();
        let after = host.find(A).unwrap();
        assert_eq!(after.desired_execution, DesiredExecution::Suspended);
        assert!(!after.suspend_memory);
        assert_eq!(after.state, "suspended");
        assert_eq!(after.generation, accepted.generation);
        assert_eq!(after.revision, accepted.revision);
        assert_eq!(after.observed_generation, after.generation);
        assert!(after.pending_operation.is_none());
        assert!(!after.ready && !after.admits());
        assert!(after.runtime.is_none() && after.planned_runtime.is_none());
        assert_eq!(after.prepared_generation, after.checkpoint);
        assert_ne!(after.checkpoint.as_deref(), Some(source.id.as_str()));
        let filesystem = host.generation(after.checkpoint.as_ref().unwrap()).unwrap();
        assert!(filesystem.memory.is_none());
        assert_eq!(filesystem.consistency, "filesystem/crash");
        assert_marker(
            &h,
            after.working.as_ref().unwrap(),
            "sealed-memory-source-files",
        );
        assert_eq!(
            h.vm.calls(),
            calls,
            "{fault}: mode conversion performed runtime work"
        );
        assert!(h.vm.live().is_empty());
        assert_eq!(h.vm.writer_overlap_count(), 0);
        assert_eq!(
            host.get(A).unwrap().suspend_mode.to_i32(),
            pb::SuspendMode::SUSPEND_MODE_FILESYSTEM as i32
        );
        assert_eq!(host.generation(&source.id).unwrap().memory, source.memory);
        assert_eq!(
            host.generation(&source.id).unwrap().payload.uuid,
            source.payload.uuid
        );
        assert!(h.storage.has_checkpoint(&source.payload.id));
        assert_eq!(
            host.snapshot_by_id(&snapshot.id).unwrap().generation,
            source.id
        );
        assert_operation(
            &host,
            &request,
            "suspend",
            accepted.generation,
            "completed",
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        );
    }
}

/// A catalogued memory generation is not sufficient recovery authority. Every
/// capture binding and discovered physical payload must independently match;
/// rejection retains the pending command and exact source ownership on disk.
#[tokio::test]
async fn split_memory_plan_rejects_each_invalid_binding_source_and_payload_across_reopen() {
    for fault in [
        "revision",
        "epoch",
        "working",
        "source",
        "runtime",
        "payload-id",
        "payload-uuid",
        "payload-profile",
        "missing",
        "permission",
        "eperm",
    ] {
        let mut h = Harness::new();
        let SealedPlanFixture {
            mut host,
            mut split,
            mut generation,
            kept,
            snapshot,
            request,
        } = split_memory_capture(&mut h).await;
        let working = split.working.as_ref().unwrap().clone();
        let mut physical = h.storage.checkpoints.lock().unwrap()[&generation.id].clone();
        match fault {
            "revision" => split.planned_checkpoint_revision = Some(split.revision + 1),
            "epoch" => split.planned_checkpoint_epoch = Some(split.write_epoch + 1),
            "working" => split.planned_checkpoint_working = Some(new_uuid()),
            "source" => generation.source = B.into(),
            "runtime" => generation.runtime = RuntimeKind::Gvisor,
            "payload-id" => physical.id = new_uuid(),
            "payload-uuid" => physical.uuid = new_uuid(),
            "payload-profile" => physical.filesystem_profile = "foreign-profile".into(),
            _ => {}
        }
        host.catalog
            .put_record_and_pins("sandboxes", A, &split, &owner(A), &sandbox_pins(&split))
            .unwrap();
        host.catalog
            .put_record("generations", &generation.id, &generation)
            .unwrap();
        if fault == "missing" {
            h.storage.checkpoints.lock().unwrap().remove(&generation.id);
        } else {
            h.storage
                .checkpoints
                .lock()
                .unwrap()
                .insert(generation.id.clone(), physical.clone());
        }
        let calls = h.vm.calls();
        let storage = h.storage.calls();
        let operation = host.catalog.operation(&request).unwrap().unwrap();
        for restart in 0..3 {
            if restart != 0 {
                drop(host);
                host = h.host(BOTH);
                host.recover().await.unwrap();
            }
            if matches!(fault, "permission" | "eperm") {
                let discovery = if fault == "permission" {
                    CheckpointDiscovery::Error(std::io::ErrorKind::PermissionDenied)
                } else {
                    CheckpointDiscovery::Errno(libc::EPERM)
                };
                h.storage
                    .checkpoint_discovery
                    .lock()
                    .unwrap()
                    .insert(generation.id.clone(), [discovery].into());
            }
            let error = host.reconcile(A).await.unwrap_err();
            let (code, reason, diagnostic) = match fault {
                "revision" | "epoch" | "working" => (
                    Code::FailedPrecondition,
                    "IncompleteMemorySuspension",
                    "memory suspension lost its incarnation before a sealed memory checkpoint",
                ),
                "source" | "runtime" => (
                    Code::FailedPrecondition,
                    "CheckpointRecoveryUnknown",
                    "sealed capture belongs to another source",
                ),
                "payload-id" | "payload-uuid" | "payload-profile" => (
                    Code::FailedPrecondition,
                    "CheckpointRecoveryUnknown",
                    "sealed planned checkpoint payload identity changed",
                ),
                "missing" => (
                    Code::Internal,
                    "CheckpointRecoveryUnknown",
                    "sealed planned checkpoint payload is missing",
                ),
                _ => (Code::Internal, "CheckpointRecoveryUnknown", ""),
            };
            assert_eq!(code_of(&error), code, "{fault}: {error:#}");
            if matches!(fault, "permission" | "eperm") {
                let io = error
                    .downcast_ref::<std::io::Error>()
                    .expect("discovery lost its typed error");
                assert_eq!(io.kind(), std::io::ErrorKind::PermissionDenied);
                if fault == "eperm" {
                    assert_eq!(io.raw_os_error(), Some(libc::EPERM));
                }
            } else {
                assert!(
                    format!("{error:#}").contains(diagnostic),
                    "{fault}: {error:#}"
                );
            }
            let durable =
                assert_unadopted_sealed_plan(&h, &split, &generation, &kept, &snapshot, &request);
            assert_eq!(durable.ready_reason, reason, "{fault}");
            assert!(
                durable
                    .controller_error
                    .as_ref()
                    .unwrap()
                    .contains(&error.to_string())
            );
            assert_eq!(durable.observed_generation, durable.generation);
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap(),
                operation
            );
            assert_eq!(
                host.operation(&request).unwrap().outcome.to_i32(),
                pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED as i32
            );
            let public = host.get(A).unwrap();
            let ready = public
                .status
                .as_option()
                .unwrap()
                .conditions
                .iter()
                .find(|condition| condition.r#type == "Ready")
                .unwrap();
            assert_eq!(ready.reason, reason);
            assert_ne!(
                ready.status.to_i32(),
                pb::ConditionStatus::CONDITION_STATUS_TRUE as i32
            );
            assert_marker(&h, &working, "newest-sealed-plan-files");
            assert_eq!(
                h.vm.calls(),
                calls,
                "{fault}: rejected seal performed runtime work"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "{fault}: rejected seal changed storage"
            );
            assert!(h.vm.live().is_empty());
            assert_eq!(h.vm.writer_overlap_count(), 0);
            assert!(h.guest.releases().is_empty());
            if fault == "missing" {
                assert!(!h.storage.has_checkpoint(&generation.id));
            } else {
                let actual = h.storage.checkpoints.lock().unwrap()[&generation.id].clone();
                assert_eq!(actual.id, physical.id);
                assert_eq!(actual.uuid, physical.uuid);
                assert_eq!(actual.filesystem_profile, physical.filesystem_profile);
            }
        }
    }
}

/// A stale publisher may hold a real captured Generation, but cannot replace a
/// newer source identity or a differently published immutable Generation. Its
/// failed publication must leave both durable ownership and caller state intact.
#[tokio::test]
async fn sealed_publication_refuses_changed_source_or_conflicting_generation_without_overwrite() {
    for fault in [
        "epoch",
        "working-id",
        "working-uuid",
        "planned-working",
        "existing-generation",
    ] {
        let mut h = Harness::new();
        let SealedPlanFixture {
            mut host,
            split,
            generation,
            kept,
            snapshot,
            request,
        } = split_memory_capture(&mut h).await;
        let working = split.working.as_ref().unwrap().clone();
        let mut latest = split.clone();
        let mut stored = generation.clone();
        match fault {
            "epoch" => latest.write_epoch += 1,
            "working-id" => latest.working.as_mut().unwrap().id = new_uuid(),
            "working-uuid" => latest.working.as_mut().unwrap().uuid = new_uuid(),
            "planned-working" => latest.planned_working = Some(new_uuid()),
            "existing-generation" => stored.consistency = "conflicting-publication".into(),
            _ => unreachable!(),
        }
        host.catalog
            .put_record_and_pins("sandboxes", A, &latest, &owner(A), &sandbox_pins(&latest))
            .unwrap();
        host.catalog
            .put_record("generations", &generation.id, &stored)
            .unwrap();
        let operation = host.catalog.operation(&request).unwrap().unwrap();
        let calls = h.vm.calls();
        let storage = h.storage.calls();
        for restart in 0..2 {
            if restart != 0 {
                drop(host);
                host = h.host(BOTH);
                host.recover().await.unwrap();
            }
            let mut caller = split.clone();
            let before = serde_json::to_value(&caller).unwrap();
            let error = host
                .publish_sealed_checkpoint(&mut caller, &generation)
                .await
                .unwrap_err();
            if fault == "existing-generation" {
                assert_eq!(code_of(&error), Code::FailedPrecondition);
                assert!(
                    error
                        .to_string()
                        .contains("sealed generation identity was already published differently")
                );
            } else {
                assert_eq!(code_of(&error), Code::Aborted);
                assert!(
                    error
                        .to_string()
                        .contains("checkpoint source changed before sealed publication")
                );
            }
            assert_eq!(
                serde_json::to_value(&caller).unwrap(),
                before,
                "failed publication changed its caller record"
            );
            assert_unadopted_sealed_plan(&h, &latest, &stored, &kept, &snapshot, &request);
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap(),
                operation
            );
            assert_marker(&h, &working, "newest-sealed-plan-files");
            assert!(h.storage.has_checkpoint(&generation.payload.id));
            assert_eq!(
                h.storage.checkpoints.lock().unwrap()[&generation.payload.id].uuid,
                generation.payload.uuid
            );
            assert_eq!(h.vm.calls(), calls);
            assert_eq!(h.storage.calls(), storage);
            assert!(h.vm.live().is_empty());
            assert_eq!(h.vm.writer_overlap_count(), 0);
            assert!(h.guest.releases().is_empty());
        }
    }
}
