//! Shared-catalog decisions with independently forked Hosts. Boundaries stop
//! external work after stale preflight reads, before final catalog publication.
use super::*;
use crate::catalog::CatalogFault;
use std::future::{Future, poll_fn};
use std::task::Poll;

const CATALOG_FC: &str = r#"{"firecracker":{"disk_bytes":4294967296}}"#;
const LAST_BASELINE: &str =
    r#"{"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#;

fn catalog_vm() -> Spec {
    on(FIRECRACKER, plain())
}

fn catalog_snapshot(name: &str) -> Spec {
    Spec {
        runtime: FIRECRACKER,
        snapshot: name.into(),
        ..Default::default()
    }
}

fn forget_generation_disk(host: &Host, id: &str) {
    let mut generation = host.generation(id).unwrap();
    generation.disk_bytes = 0;
    host.catalog
        .put_record("generations", id, &generation)
        .unwrap();
}

/// Reservation replay is not a worker and must never publish a captured whole
/// legacy record after a same-generation replacement. A fixed replay may avoid
/// metadata I/O altogether; the historical path stops at that exact await.
#[tokio::test]
async fn legacy_disk_replay_cannot_forget_a_live_replacement() {
    for create in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host(CATALOG_FC);
        host.create_converged(intent(A, catalog_vm()))
            .await
            .unwrap();
        let mut legacy = host.find(A).unwrap();
        let working = legacy.working.clone().unwrap();
        let original = legacy.runtime.as_ref().unwrap().id.clone();
        h.storage
            .write_marker(&working, "latest", "retained-writes");
        legacy.resources.disk_bytes = 0;
        host.save(&legacy).unwrap();

        let boundary = FakeBoundary::new();
        *h.storage.working_disk_boundary.lock().unwrap() = Some(boundary.clone());
        let mut replay_host = host.fork().unwrap();
        let mut replay = tokio::spawn(async move {
            if create {
                replay_host.create(intent(A, Spec::default())).await
            } else {
                replay_host.reserve(intent(A, Spec::default())).await
            }
        });
        let metadata_pending = bounded("replay or legacy metadata", async {
            tokio::select! {
                result = &mut replay => {
                    result.unwrap().unwrap();
                    false
                }
                _ = boundary.entered() => true,
            }
        })
        .await;
        if !metadata_pending {
            // The safe fast path leaves no metadata wait for reconciliation.
            h.storage.working_disk_boundary.lock().unwrap().take();
        }

        h.vm.disappear(&original);
        host.reconcile(A).await.unwrap();
        let replacement = host.find(A).unwrap();
        let replacement_id = replacement.runtime.as_ref().unwrap().id.clone();
        assert_ne!(replacement_id, original);
        assert_eq!(replacement.generation, legacy.generation);
        assert_eq!(replacement.revision, legacy.revision);
        assert_eq!(replacement.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(h.vm.live(), BTreeSet::from([replacement_id.clone()]));
        if metadata_pending {
            boundary.release();
            bounded("delayed legacy replay", replay)
                .await
                .unwrap()
                .unwrap();
        }

        let published = host.find(A).unwrap();
        assert_eq!(published.runtime.as_ref().unwrap().id, replacement_id);
        assert_eq!(published.planned_runtime, replacement.planned_runtime);
        assert_eq!(published.working.as_ref().unwrap().uuid, working.uuid);
        assert!(published.status_version >= replacement.status_version);
        assert_eq!(
            h.storage
                .marker(published.working.as_ref().unwrap(), "latest")
                .as_deref(),
            Some("retained-writes")
        );
        host.reconcile(A).await.unwrap();
        assert_eq!(h.vm.launches(), 2, "stale replay caused a third writer");
        assert_eq!(h.vm.live(), BTreeSet::from([replacement_id]));
        assert_eq!(h.vm.writer_overlap_count(), 0);
        assert_eq!(h.vm.writer_peak(&working.id), 1);
    }
}

/// The command counters deliberately do not change: only runtime ownership and
/// the write epoch distinguish this healthy replacement from the failing pass.
/// Exercise reconcile's real error handler, not a publication helper directly.
#[tokio::test]
async fn old_observation_error_cannot_diagnose_a_same_revision_healthy_replacement() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(CATALOG_FC);
        let runtime = if kind == FIRECRACKER {
            h.vm.clone()
        } else {
            h.runtime.clone()
        };
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let first_working = host.find(A).unwrap().working.unwrap();
        h.storage
            .write_marker(&first_working, "value", "older-pinned-files");
        let suspend_request = new_uuid();
        host.lifecycle_converged("suspend", A, &suspend_request, None)
            .await
            .unwrap();
        let checkpoint = host.find(A).unwrap().checkpoint.unwrap();
        let kept = host.create_snapshot(A, "diagnostic-kept").await.unwrap();
        let start_request = new_uuid();
        host.lifecycle_converged("start", A, &start_request, None)
            .await
            .unwrap();
        let old = host.find(A).unwrap();
        let working = old.working.as_ref().unwrap().clone();
        let old_runtime = old.runtime.as_ref().unwrap().id.clone();
        h.storage
            .write_marker(&working, "value", "newer-than-pinned-files");
        let launches = runtime.launches();
        let delayed_error = "captured-old-incarnation-observation-error";
        *runtime.observation_error.lock().unwrap() = Some(delayed_error.into());
        let boundary = FakeBoundary::new();
        *runtime.observe_boundary.lock().unwrap() = Some(boundary.clone());
        let mut old_worker = host.fork().unwrap();
        // The fixture's 30s boundary owns this deliberate hold; replacement
        // forks retain the production 5s observation deadline.
        old_worker.observation_timeout = None;
        let pass = tokio::spawn(async move { old_worker.reconcile(A).await });
        boundary.entered().await;

        // FakeRuntime already captured Some(error); clearing it only permits
        // the other fork to observe absence and converge a real replacement.
        *runtime.observation_error.lock().unwrap() = None;
        runtime.disappear(&old_runtime);
        h.storage
            .write_marker(&working, "replacement", "same-revision-latest-files");
        let mut replacing_worker = host.fork().unwrap();
        replacing_worker.reconcile(A).await.unwrap();
        let replacement = host.find(A).unwrap();
        let replacement_runtime = replacement.runtime.as_ref().unwrap().id.clone();
        assert_ne!(replacement_runtime, old_runtime);
        assert_eq!(replacement.generation, old.generation);
        assert_eq!(replacement.revision, old.revision);
        assert!(replacement.write_epoch > old.write_epoch);
        assert_eq!(replacement.working.as_ref().unwrap().uuid, working.uuid);
        assert!(replacement.ready && replacement.admits());
        assert_eq!(replacement.ready_reason, "GuestReady");
        assert!(replacement.error.is_none());
        assert!(replacement.controller_error.is_none());
        assert_eq!(replacement.observed_generation, replacement.generation);
        assert_eq!(replacement.checkpoint.as_deref(), Some(checkpoint.as_str()));
        let record_bytes = serde_json::to_vec(&replacement).unwrap();
        let public_bytes = serde_json::to_vec(&host.get(A).unwrap()).unwrap();
        let snapshot_bytes = serde_json::to_vec(&host.get_snapshot(&kept.id).unwrap()).unwrap();
        let generation_bytes = serde_json::to_vec(&host.generation(&checkpoint).unwrap()).unwrap();
        let operation_ids = [operation_id("create", A), suspend_request, start_request];
        let operations: Vec<_> = operation_ids
            .iter()
            .map(|id| host.catalog.operation(id).unwrap().unwrap())
            .collect();
        let intents: Vec<_> = operation_ids
            .iter()
            .map(|id| host.catalog.operation_intent(id).unwrap())
            .collect();
        let mut pin_targets = sandbox_pins(&replacement);
        pin_targets.push(snapshot_key(&kept.id));
        let pins: BTreeMap<_, _> = pin_targets
            .iter()
            .map(|target| (target.clone(), host.catalog.references(target).unwrap()))
            .collect();
        assert_eq!(
            pins[&generation_key(&checkpoint)],
            vec![owner(A), snapshot_key(&kept.id)]
        );
        let marker_bytes =
            serde_json::to_vec(&h.storage.markers.lock().unwrap()[&working.id]).unwrap();
        let runtime_calls = runtime.calls();
        let storage_calls = h.storage.calls();
        let probes = runtime.probe_count();

        boundary.release();
        let error = bounded("old incarnation observation failure", pass)
            .await
            .unwrap()
            .unwrap_err();
        assert!(format!("{error:#}").contains(delayed_error));
        assert_eq!(
            serde_json::to_vec(&host.find(A).unwrap()).unwrap(),
            record_bytes,
            "old failure overwrote a healthy same-revision replacement"
        );
        assert_eq!(
            serde_json::to_vec(&host.get(A).unwrap()).unwrap(),
            public_bytes
        );
        assert_eq!(
            serde_json::to_vec(&host.get_snapshot(&kept.id).unwrap()).unwrap(),
            snapshot_bytes
        );
        assert_eq!(
            serde_json::to_vec(&host.generation(&checkpoint).unwrap()).unwrap(),
            generation_bytes
        );
        for (index, id) in operation_ids.iter().enumerate() {
            assert_eq!(
                host.catalog.operation(id).unwrap().unwrap(),
                operations[index]
            );
            assert_eq!(host.catalog.operation_intent(id).unwrap(), intents[index]);
        }
        for (target, owners) in pins {
            assert_eq!(host.catalog.references(&target).unwrap(), owners);
        }
        assert_eq!(
            serde_json::to_vec(&h.storage.markers.lock().unwrap()[&working.id]).unwrap(),
            marker_bytes
        );
        assert_eq!(
            h.storage.marker(&working, "replacement").as_deref(),
            Some("same-revision-latest-files")
        );
        assert_eq!(
            h.storage.marker(&working, "value").as_deref(),
            Some("newer-than-pinned-files")
        );
        assert_eq!(runtime.calls(), runtime_calls);
        assert_eq!(runtime.probe_count(), probes);
        assert_eq!(h.storage.calls(), storage_calls);
        assert_eq!(runtime.live(), BTreeSet::from([replacement_runtime]));
        assert!(runtime.frozen().is_empty());
        assert_eq!(runtime.launches(), launches + 1);
        assert_eq!(runtime.writer_peak(&working.id), 1);
        assert_eq!(runtime.writer_overlap_count(), 0);
    }
}

/// Unlike reservation replay, this requires the actual record publisher to
/// await working-disk metadata. A revision-only Start must fence stale work
/// just as strictly as a generation-changing Pause does.
#[tokio::test]
async fn working_disk_metadata_cannot_publish_over_a_newer_accepted_command() {
    for action in ["start", "pause"] {
        let mut h = Harness::new();
        let mut host = h.host(CATALOG_FC);
        host.create_converged(intent(A, catalog_vm()))
            .await
            .unwrap();
        let mut legacy = host.find(A).unwrap();
        let working = legacy.working.clone().unwrap();
        let runtime_id = legacy.runtime.as_ref().unwrap().id.clone();
        h.storage
            .write_marker(&working, "latest", "before-metadata-wait");
        legacy.resources.disk_bytes = 0;
        host.save(&legacy).unwrap();
        host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
        let old_request = new_uuid();
        host.lifecycle("start", A, &old_request, Some(legacy.revision))
            .await
            .unwrap();
        let old = host.find(A).unwrap();
        assert_eq!(old.generation, legacy.generation);
        assert_eq!(old.pending_operation.as_deref(), Some(old_request.as_str()));
        assert_eq!(old.fence.as_deref(), Some(old_request.as_str()));

        let boundary = FakeBoundary::new();
        *h.storage.working_disk_boundary.lock().unwrap() = Some(boundary.clone());
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        // There is deliberately no fast-path alternative to entering metadata.
        boundary.entered().await;
        assert_eq!(host.find(A).unwrap().resources.disk_bytes, 0);
        let latest_request = new_uuid();
        let mut commands = host.fork().unwrap();
        commands
            .lifecycle(action, A, &latest_request, Some(old.revision))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        assert_eq!(accepted.revision, old.revision + 1);
        assert_eq!(
            accepted.generation,
            old.generation + u64::from(action == "pause")
        );
        assert_eq!(accepted.status_version, old.status_version + 1);
        assert_eq!(
            accepted.pending_operation.as_deref(),
            Some(latest_request.as_str())
        );
        assert_eq!(accepted.fence, old.fence);
        assert_eq!(accepted.runtime.as_ref().unwrap().id, runtime_id);
        assert_eq!(accepted.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(accepted.planned_runtime, old.planned_runtime);
        assert!(!accepted.ready && !accepted.admits());
        assert_eq!(accepted.ready_reason, "Accepted");
        let accepted_json = serde_json::to_value(&accepted).unwrap();
        let accepted_operation = host.catalog.operation(&latest_request).unwrap().unwrap();
        let accepted_intent = host.catalog.operation_intent(&latest_request).unwrap();
        assert_eq!(accepted_operation.state, "pending");
        assert_eq!(accepted_operation.generation, accepted.generation);
        let superseded = host.catalog.operation(&old_request).unwrap().unwrap();
        assert_eq!(superseded.state, "failed");
        assert_eq!(superseded.error_code.as_deref(), Some("aborted"));
        assert!(superseded.error.as_ref().unwrap().contains(&latest_request));
        let runtime_calls = h.vm.calls();
        let probes = h.vm.probe_count();
        let storage_calls = h.storage.calls();

        boundary.release();
        let error = bounded("superseded working-disk metadata publisher", pass)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(code_of(&error), Code::Aborted);
        assert_eq!(
            serde_json::to_value(host.find(A).unwrap()).unwrap(),
            accepted_json,
            "stale metadata changed accepted status, fence, command or owned identities"
        );
        assert_eq!(
            host.catalog.operation(&latest_request).unwrap().unwrap(),
            accepted_operation
        );
        assert_eq!(
            host.catalog.operation_intent(&latest_request).unwrap(),
            accepted_intent
        );
        assert_eq!(
            host.catalog.operation(&old_request).unwrap().unwrap(),
            superseded
        );
        assert_eq!(h.vm.calls(), runtime_calls);
        assert_eq!(h.vm.probe_count(), probes);
        assert_eq!(h.storage.calls(), storage_calls);
        assert_eq!(h.vm.live(), BTreeSet::from([runtime_id.clone()]));
        assert!(h.vm.frozen().is_empty());
        assert_eq!(h.vm.writer_overlap_count(), 0);

        // Only a new pass may resolve capacity and settle the latest request.
        host.reconcile(A).await.unwrap();
        let converged = host.find(A).unwrap();
        assert_eq!(converged.revision, accepted.revision);
        assert_eq!(converged.generation, accepted.generation);
        assert_eq!(converged.observed_generation, accepted.generation);
        assert_eq!(converged.resources.disk_bytes, 4 << 30);
        assert!(converged.pending_operation.is_none());
        assert_eq!(converged.runtime.as_ref().unwrap().id, runtime_id);
        assert_eq!(converged.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage.marker(&working, "latest").as_deref(),
            Some("before-metadata-wait")
        );
        assert_eq!(h.vm.live(), BTreeSet::from([runtime_id.clone()]));
        if action == "start" {
            assert_eq!(converged.desired_execution, DesiredExecution::Running);
            assert_eq!(converged.state, "running");
            assert!(converged.admits());
            assert!(h.vm.frozen().is_empty());
        } else {
            assert_eq!(converged.desired_execution, DesiredExecution::Paused);
            assert_eq!(converged.state, "paused");
            assert!(!converged.admits());
            assert_eq!(h.vm.frozen(), BTreeSet::from([runtime_id]));
        }
        let completed = host.catalog.operation(&latest_request).unwrap().unwrap();
        assert_eq!(completed.state, "completed");
        assert_eq!(completed.generation, accepted_operation.generation);
        assert_eq!(
            host.catalog.operation(&old_request).unwrap().unwrap(),
            superseded
        );
        assert_eq!(h.vm.launches(), 1);
        assert_eq!(h.vm.writer_peak(&working.id), 1);
        assert_eq!(h.vm.writer_overlap_count(), 0);
    }
}

/// The suspended path first resolves immutable generation metadata. That cache
/// fill is allowed, but the enclosing record publisher must still reject a
/// newer revision-only Suspend or target-changing Start without touching it.
#[tokio::test]
async fn checkpoint_disk_metadata_cannot_publish_over_a_newer_accepted_command() {
    for action in ["suspend", "start"] {
        let mut h = Harness::new();
        let mut host = h.host(CATALOG_FC);
        host.create_converged(intent(A, catalog_vm()))
            .await
            .unwrap();
        let running = host.find(A).unwrap();
        let original_runtime = running.runtime.as_ref().unwrap().id.clone();
        h.storage.write_marker(
            running.working.as_ref().unwrap(),
            "latest",
            "sealed-before-metadata-wait",
        );
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        let mut legacy = host.find(A).unwrap();
        let working = legacy.working.clone().unwrap();
        let checkpoint = legacy.checkpoint.clone().unwrap();
        let payload = host.generation(&checkpoint).unwrap().payload;
        assert_eq!(
            legacy.prepared_generation.as_deref(),
            Some(checkpoint.as_str())
        );
        assert!(legacy.runtime.is_none());
        legacy.resources.disk_bytes = 0;
        host.save(&legacy).unwrap();
        forget_generation_disk(&host, &checkpoint);
        host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
        let old_request = new_uuid();
        host.lifecycle("suspend", A, &old_request, Some(legacy.revision))
            .await
            .unwrap();
        let old = host.find(A).unwrap();
        assert_eq!(old.generation, legacy.generation);
        assert_eq!(old.pending_operation.as_deref(), Some(old_request.as_str()));
        assert_eq!(old.fence.as_deref(), Some(old_request.as_str()));

        let boundary = FakeBoundary::new();
        *h.storage.checkpoint_disk_boundary.lock().unwrap() = Some(boundary.clone());
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await;
        assert_eq!(host.generation(&checkpoint).unwrap().disk_bytes, 0);
        assert_eq!(host.find(A).unwrap().resources.disk_bytes, 0);
        let latest_request = new_uuid();
        let mut commands = host.fork().unwrap();
        commands
            .lifecycle(action, A, &latest_request, Some(old.revision))
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        assert_eq!(accepted.revision, old.revision + 1);
        assert_eq!(
            accepted.generation,
            old.generation + u64::from(action == "start")
        );
        assert_eq!(accepted.status_version, old.status_version + 1);
        assert_eq!(
            accepted.pending_operation.as_deref(),
            Some(latest_request.as_str())
        );
        assert_eq!(accepted.fence, old.fence);
        assert!(accepted.runtime.is_none());
        assert_eq!(accepted.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(accepted.checkpoint.as_deref(), Some(checkpoint.as_str()));
        assert_eq!(accepted.prepared_generation, old.prepared_generation);
        assert_eq!(accepted.planned_runtime.is_some(), action == "start");
        assert!(!accepted.ready && !accepted.admits());
        assert_eq!(accepted.ready_reason, "Accepted");
        let accepted_json = serde_json::to_value(&accepted).unwrap();
        let accepted_operation = host.catalog.operation(&latest_request).unwrap().unwrap();
        let accepted_intent = host.catalog.operation_intent(&latest_request).unwrap();
        assert_eq!(accepted_operation.state, "pending");
        assert_eq!(accepted_operation.generation, accepted.generation);
        let superseded = host.catalog.operation(&old_request).unwrap().unwrap();
        assert_eq!(superseded.state, "failed");
        assert_eq!(superseded.error_code.as_deref(), Some("aborted"));
        assert!(superseded.error.as_ref().unwrap().contains(&latest_request));
        let runtime_calls = h.vm.calls();
        let probes = h.vm.probe_count();
        let storage_calls = h.storage.calls();

        boundary.release();
        let error = bounded("superseded checkpoint-disk metadata publisher", pass)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(code_of(&error), Code::Aborted);
        assert_eq!(
            serde_json::to_value(host.find(A).unwrap()).unwrap(),
            accepted_json,
            "stale checkpoint metadata changed accepted status, fence, command or owned identities"
        );
        assert_eq!(
            host.catalog.operation(&latest_request).unwrap().unwrap(),
            accepted_operation
        );
        assert_eq!(
            host.catalog.operation_intent(&latest_request).unwrap(),
            accepted_intent
        );
        assert_eq!(
            host.catalog.operation(&old_request).unwrap().unwrap(),
            superseded
        );
        assert_eq!(h.vm.calls(), runtime_calls);
        assert_eq!(h.vm.probe_count(), probes);
        assert_eq!(h.storage.calls(), storage_calls);
        assert!(h.vm.live().is_empty());
        assert!(h.storage.has_checkpoint(&payload.id));
        // Immutable generation metadata may be cached independently of intent.
        assert_eq!(host.generation(&checkpoint).unwrap().disk_bytes, 4 << 30);
        assert_eq!(
            host.generation(&checkpoint).unwrap().payload.uuid,
            payload.uuid
        );
        assert_eq!(h.vm.writer_overlap_count(), 0);

        host.reconcile(A).await.unwrap();
        let converged = host.find(A).unwrap();
        assert_eq!(converged.revision, accepted.revision);
        assert_eq!(converged.generation, accepted.generation);
        assert_eq!(converged.observed_generation, accepted.generation);
        assert_eq!(converged.resources.disk_bytes, 4 << 30);
        assert!(converged.pending_operation.is_none());
        assert_eq!(converged.checkpoint.as_deref(), Some(checkpoint.as_str()));
        assert_eq!(converged.working.as_ref().unwrap().uuid, working.uuid);
        assert_eq!(
            h.storage.marker(&working, "latest").as_deref(),
            Some("sealed-before-metadata-wait")
        );
        assert!(h.storage.has_checkpoint(&payload.id));
        assert!(
            !h.storage
                .calls()
                .contains(&format!("delete_checkpoint {}", payload.id))
        );
        if action == "start" {
            assert_eq!(converged.desired_execution, DesiredExecution::Running);
            assert_eq!(converged.state, "running");
            assert!(converged.admits());
            let runtime_id = converged.runtime.as_ref().unwrap().id.clone();
            assert_ne!(runtime_id, original_runtime);
            assert_eq!(h.vm.live(), BTreeSet::from([runtime_id]));
            assert_eq!(h.vm.launches(), 2);
            assert_eq!(h.vm.writer_peak(&working.id), 1);
        } else {
            assert_eq!(converged.desired_execution, DesiredExecution::Suspended);
            assert_eq!(converged.state, "suspended");
            assert_eq!(
                converged.prepared_generation.as_deref(),
                Some(checkpoint.as_str())
            );
            assert!(!converged.admits());
            assert!(converged.runtime.is_none());
            assert!(h.vm.live().is_empty());
            assert_eq!(h.vm.launches(), 1);
        }
        let completed = host.catalog.operation(&latest_request).unwrap().unwrap();
        assert_eq!(completed.state, "completed");
        assert_eq!(completed.generation, accepted_operation.generation);
        assert_eq!(
            host.catalog.operation(&old_request).unwrap().unwrap(),
            superseded
        );
        assert_eq!(h.vm.writer_overlap_count(), 0);
    }
}

/// Inject failure after the real Generation INSERT, before sandbox/pin SQL.
/// Independently opened connections must see either the prior source/selection
/// and no new generation, or the entire new memory selection. An after-complete
/// hook cannot prove this: committing the Generation first must fail this test.
#[tokio::test]
async fn sealed_generation_insert_rolls_back_with_selection_provenance_and_pins() {
    for (fail_publication, from_paused) in
        [(true, false), (true, true), (false, false), (false, true)]
    {
        let mut h = Harness::new();
        let mut host = h.host(CATALOG_FC);
        host.create_converged(intent(A, catalog_vm()))
            .await
            .unwrap();
        let first_working = host.find(A).unwrap().working.unwrap();
        h.storage
            .write_marker(&first_working, "value", "older-named-files");
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        let old_generation = host.find(A).unwrap().checkpoint.unwrap();
        let kept = host.create_snapshot(A, "atomic-kept").await.unwrap();
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let current = host.find(A).unwrap();
        assert_eq!(current.launch_source, LaunchSource::Current);
        h.guest.track_holds();
        let working = current.working.unwrap();
        h.storage
            .write_marker(&working, "value", "new-memory-capture-files");
        if from_paused {
            host.lifecycle_converged("pause", A, "", None)
                .await
                .unwrap();
            let paused = host.find(A).unwrap();
            assert_eq!(paused.state, "paused");
            assert!(paused.runtime.is_some());
            assert!(paused.guest_hold_token.is_some());
            assert_eq!(h.vm.frozen(), BTreeSet::from([paused.runtime.unwrap().id]));
        }
        let request = new_uuid();
        host.lifecycle("suspend-memory", A, &request, None)
            .await
            .unwrap();
        let accepted = host.find(A).unwrap();
        if fail_publication {
            host.catalog
                .fail_next_at(CatalogFault::PublishCheckpointAfterGeneration);
        }
        let boundary = FakeBoundary::new();
        *h.storage.checkpoint_after.lock().unwrap() = Some(boundary.clone());
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await;

        // The payload is real, but the publication transaction has not begun.
        // Capture the exact old selection/provenance/pins from another connection.
        let path = h.dir.path().join("catalog.sqlite");
        let independent = Catalog::open(&path).unwrap();
        let before: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
        assert_eq!(before.state, "recovery_required");
        assert!(before.runtime.is_none());
        let public_before = host.get(A).unwrap();
        assert_eq!(
            public_before.state.as_known(),
            Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
        );
        let status_before = public_before.status.as_option().unwrap();
        assert_eq!(
            status_before.phase.as_known(),
            Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
        );
        assert!(status_before.incarnation_id.is_empty());
        let new_generation = before.planned_checkpoint.clone().unwrap();
        assert_ne!(new_generation, old_generation);
        assert_eq!(before.checkpoint.as_deref(), Some(old_generation.as_str()));
        assert_eq!(before.launch_source, LaunchSource::Current);
        assert!(before.prepared_generation.is_none());
        assert_eq!(before.planned_checkpoint_revision, Some(accepted.revision));
        assert_eq!(before.planned_checkpoint_epoch, Some(before.write_epoch));
        assert_eq!(
            before.planned_checkpoint_working.as_deref(),
            Some(working.id.as_str())
        );
        assert_eq!(before.working.as_ref().unwrap().uuid, working.uuid);
        assert!(
            independent
                .record::<Generation>("generations", &new_generation)
                .unwrap()
                .is_none()
        );
        assert!(
            independent
                .references(&generation_key(&new_generation))
                .unwrap()
                .is_empty()
        );
        let old: Generation = independent
            .record("generations", &old_generation)
            .unwrap()
            .unwrap();
        let old_json = serde_json::to_value(&old).unwrap();
        let old_pins = independent
            .references(&generation_key(&old_generation))
            .unwrap();
        assert_eq!(old_pins, vec![owner(A), snapshot_key(&kept.id)]);
        let image_pins = independent
            .references(&format!("image:{}", before.image.digest))
            .unwrap();
        let pending = independent.operation(&request).unwrap().unwrap();
        assert_eq!(pending.state, "pending");
        assert_eq!(before.pending_operation.as_deref(), Some(request.as_str()));
        let before_json = serde_json::to_value(&before).unwrap();
        let payload = h.storage.checkpoints.lock().unwrap()[&new_generation].clone();
        assert_eq!(
            h.storage.checkpoint_markers.lock().unwrap()[&payload.id]["value"],
            "new-memory-capture-files"
        );
        let held = h.guest.held_token().expect("memory capture was not held");
        assert!(h.vm.live().is_empty());
        assert_eq!(
            h.vm.calls()
                .iter()
                .filter(|call| call.starts_with("save_memory "))
                .count(),
            1
        );
        drop(independent);

        boundary.release();
        let result = bounded("real generation publication transaction", pass)
            .await
            .unwrap();
        let independent = Catalog::open(&path).unwrap();
        let durable: SandboxRecord = independent.record("sandboxes", A).unwrap().unwrap();
        assert_eq!(durable.desired_execution, accepted.desired_execution);
        assert_eq!(durable.revision, accepted.revision);
        assert_eq!(durable.generation, accepted.generation);
        assert!(!durable.ready && !durable.admits());
        assert_eq!(
            independent
                .references(&format!("image:{}", durable.image.digest))
                .unwrap(),
            image_pins
        );
        let named: NamedSnapshot = independent.record("snapshots", &kept.id).unwrap().unwrap();
        assert!(!named.deleted);
        assert_eq!(named.generation, old_generation);
        assert_eq!(
            serde_json::to_value(
                independent
                    .record::<Generation>("generations", &old_generation)
                    .unwrap()
                    .unwrap()
            )
            .unwrap(),
            old_json
        );
        assert!(h.storage.has_checkpoint(&old.payload.id));
        assert!(h.storage.has_checkpoint(&payload.id));
        assert_eq!(
            h.storage.checkpoint_markers.lock().unwrap()[&old.payload.id]["value"],
            "older-named-files"
        );
        assert_eq!(
            h.storage.checkpoint_markers.lock().unwrap()[&payload.id]["value"],
            "new-memory-capture-files"
        );
        if fail_publication {
            assert_eq!(durable.state, "recovery_required");
            assert!(durable.runtime.is_none());
            let public_failed = host.get(A).unwrap();
            assert_eq!(
                public_failed.state.as_known(),
                Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
            );
            let status_failed = public_failed.status.as_option().unwrap();
            assert_eq!(
                status_failed.phase.as_known(),
                Some(pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED)
            );
            assert!(status_failed.incarnation_id.is_empty());
            let error = result.expect_err("injected post-INSERT transaction failure was ignored");
            let diagnostic = format!("{error:#}");
            assert!(diagnostic.contains("PublishCheckpointAfterGeneration"));
            assert_eq!(
                durable.controller_error.as_deref(),
                Some(diagnostic.as_str())
            );
            assert_eq!(durable.error.as_deref(), Some(diagnostic.as_str()));
            assert!(
                durable.status_version > before.status_version,
                "diagnostic save did not succeed after rollback"
            );
            assert!(
                independent
                    .record::<Generation>("generations", &new_generation)
                    .unwrap()
                    .is_none(),
                "Generation escaped the failed transaction before selection/pins"
            );
            assert!(
                independent
                    .references(&generation_key(&new_generation))
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                independent
                    .references(&generation_key(&old_generation))
                    .unwrap(),
                old_pins
            );
            assert_eq!(independent.operation(&request).unwrap().unwrap(), pending);
            // Diagnostic publication may change error/readiness/heartbeat fields,
            // never any uncommitted sealed-selection or ownership progress.
            let durable_json = serde_json::to_value(&durable).unwrap();
            for field in [
                "state",
                "checkpoint",
                "launch_source",
                "prepared_generation",
                "planned_checkpoint",
                "planned_checkpoint_revision",
                "planned_checkpoint_epoch",
                "planned_checkpoint_working",
                "working",
                "planned_working",
                "write_epoch",
                "runtime",
                "planned_runtime",
                "guest_hold_token",
                "fence",
                "pending_operation",
            ] {
                assert_eq!(
                    durable_json[field], before_json[field],
                    "failed transaction leaked {field} through its diagnostic save"
                );
            }
            assert_eq!(
                h.storage.marker(&working, "value").as_deref(),
                Some("new-memory-capture-files")
            );
        } else {
            result.unwrap();
            let generation: Generation = independent
                .record("generations", &new_generation)
                .unwrap()
                .unwrap();
            assert_eq!(generation.payload.uuid, payload.uuid);
            assert_eq!(generation.consistency, "memory");
            assert_eq!(generation.memory.as_ref().unwrap().hold_token, held);
            assert_eq!(durable.state, "suspended");
            assert_eq!(durable.checkpoint.as_deref(), Some(new_generation.as_str()));
            assert_eq!(
                durable.launch_source,
                LaunchSource::Checkpoint {
                    generation: new_generation.clone()
                }
            );
            assert_eq!(
                durable.prepared_generation.as_deref(),
                Some(new_generation.as_str())
            );
            assert!(durable.planned_checkpoint.is_none());
            assert!(durable.planned_checkpoint_revision.is_none());
            assert!(durable.planned_checkpoint_epoch.is_none());
            assert!(durable.planned_checkpoint_working.is_none());
            assert!(durable.pending_operation.is_none());
            assert_eq!(
                independent.operation(&request).unwrap().unwrap().state,
                "completed"
            );
            assert_eq!(
                independent
                    .references(&generation_key(&new_generation))
                    .unwrap(),
                vec![owner(A)]
            );
            assert_eq!(
                independent
                    .references(&generation_key(&old_generation))
                    .unwrap(),
                vec![snapshot_key(&kept.id)]
            );
            assert_eq!(
                h.storage
                    .marker(durable.working.as_ref().unwrap(), "value")
                    .as_deref(),
                Some("new-memory-capture-files")
            );
        }
        assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
        assert!(h.vm.live().is_empty());
        assert_eq!(h.vm.writer_overlap_count(), 0);
    }
}

/// Both requests have passed the original capacity checks before either
/// reserves anything. Pending Running, not a completed launch, owns the slot.
#[tokio::test]
async fn competing_creates_claim_the_last_baseline_exclusively() {
    let mut h = Harness::new();
    let mut host = h.host(LAST_BASELINE);
    let request = Spec {
        cpu_millis: 4000,
        memory_bytes: 2 << 30,
        cpu_request_millis: 600,
        memory_request_bytes: 600 << 20,
        ..plain()
    };
    let first_boundary = FakeBoundary::new();
    *h.images.resolve_boundary.lock().unwrap() = Some(first_boundary.clone());
    let mut first_host = host.fork().unwrap();
    let first_spec = request.clone();
    let first = tokio::spawn(async move { first_host.create(intent(A, first_spec)).await });
    first_boundary.entered().await;

    let second_boundary = FakeBoundary::new();
    *h.images.resolve_boundary.lock().unwrap() = Some(second_boundary.clone());
    let mut second_host = host.fork().unwrap();
    let second = tokio::spawn(async move { second_host.create(intent(B, request)).await });
    second_boundary.entered().await;
    assert!(host.list(&BTreeMap::new(), false).unwrap().is_empty());

    first_boundary.release();
    let accepted = bounded("first baseline claim", first)
        .await
        .unwrap()
        .unwrap();
    let winner = host.find(A).unwrap();
    assert_eq!(accepted.id, A);
    assert_eq!(winner.desired_execution, DesiredExecution::Running);
    assert!(winner.runtime.is_none());
    assert!(winner.planned_runtime.is_some());
    assert!(crate::resources::claims_baseline(&winner));
    assert!(h.runtime.live().is_empty());
    let usage = host.resource_usage(None).unwrap();
    assert_eq!(usage.cpu_request_millis, 600);
    assert_eq!(usage.memory_request_bytes, 600 << 20);

    second_boundary.release();
    let error = bounded("competing baseline claim", second)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", B)
            .unwrap()
            .is_none()
    );
    for action in ["reserve", "create"] {
        assert!(
            host.catalog
                .operation(&operation_id(action, B))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(host.resource_usage(None).unwrap().cpu_request_millis, 600);
    host.reconcile(A).await.unwrap();
    let running = host.find(A).unwrap();
    assert!(running.admits());
    assert_eq!(
        h.runtime.live(),
        BTreeSet::from([running.runtime.unwrap().id])
    );
    assert_eq!(h.runtime.launches(), 1);
    assert_eq!(h.runtime.writer_overlap_count(), 0);
}

#[tokio::test]
async fn competing_reservations_cannot_publish_the_same_live_name() {
    competing_named_publications(false).await;
}

#[tokio::test]
async fn competing_creates_cannot_publish_the_same_live_name() {
    competing_named_publications(true).await;
}

async fn competing_named_publications(create: bool) {
    let mut h = Harness::new();
    let host = h.host("{}");
    let first_boundary = FakeBoundary::new();
    *h.images.resolve_boundary.lock().unwrap() = Some(first_boundary.clone());
    let mut first_host = host.fork().unwrap();
    let first = tokio::spawn(async move {
        let mut request = intent(A, plain());
        request.name = "shared-name".into();
        if create {
            first_host.create(request).await
        } else {
            first_host.reserve(request).await
        }
    });
    first_boundary.entered().await;
    let second_boundary = FakeBoundary::new();
    *h.images.resolve_boundary.lock().unwrap() = Some(second_boundary.clone());
    let mut second_host = host.fork().unwrap();
    let second = tokio::spawn(async move {
        let mut request = intent(B, plain());
        request.name = "shared-name".into();
        if create {
            second_host.create(request).await
        } else {
            second_host.reserve(request).await
        }
    });
    second_boundary.entered().await;
    assert!(host.gates.id_of("shared-name").is_none());

    // Let the second arrival win: the first cannot trust its earlier lookup.
    second_boundary.release();
    assert_eq!(bounded("name winner", second).await.unwrap().unwrap().id, B);
    first_boundary.release();
    let error = bounded("stale name claimant", first)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&error), Code::AlreadyExists);
    assert_eq!(host.gates.id_of("shared-name").as_deref(), Some(B));
    assert_eq!(host.find("shared-name").unwrap().id, B);
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", A)
            .unwrap()
            .is_none()
    );
    for action in ["reserve", "create"] {
        assert!(
            host.catalog
                .operation(&operation_id(action, A))
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(host.find(B).unwrap().name.as_deref(), Some("shared-name"));
    assert!(h.runtime.live().is_empty());
}

/// Both snapshots have already captured different payloads and both initially
/// observed the name as free. Only the final name decision can reject the loser.
#[tokio::test]
async fn competing_snapshot_captures_publish_one_name_and_collect_only_the_loser() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    host.create_converged(intent(B, plain())).await.unwrap();
    let first_working = host.find(A).unwrap().working.unwrap();
    let second_working = host.find(B).unwrap().working.unwrap();
    h.storage.write_marker(&first_working, "owner", "first");
    h.storage.write_marker(&second_working, "owner", "second");

    let first_boundary = FakeBoundary::new();
    *h.storage.checkpoint_after.lock().unwrap() = Some(first_boundary.clone());
    let mut first_host = host.fork().unwrap();
    let first = tokio::spawn(async move { first_host.create_snapshot(A, "shared-snapshot").await });
    first_boundary.entered().await;
    let first_generation = host
        .catalog
        .record_ids("pending_generations")
        .unwrap()
        .pop()
        .unwrap();
    let second_boundary = FakeBoundary::new();
    *h.storage.checkpoint_after.lock().unwrap() = Some(second_boundary.clone());
    let mut second_host = host.fork().unwrap();
    let second =
        tokio::spawn(async move { second_host.create_snapshot(B, "shared-snapshot").await });
    second_boundary.entered().await;
    let pending = host.catalog.record_ids("pending_generations").unwrap();
    assert_eq!(pending.len(), 2);
    let second_generation = pending
        .into_iter()
        .find(|id| id != &first_generation)
        .unwrap();
    assert!(h.storage.has_checkpoint(&first_generation));
    assert!(h.storage.has_checkpoint(&second_generation));
    assert_eq!(h.runtime.frozen().len(), 2);
    assert!(host.list_snapshots().unwrap().is_empty());

    first_boundary.release();
    let winner = bounded("snapshot name winner", first)
        .await
        .unwrap()
        .unwrap();
    second_boundary.release();
    let error = bounded("snapshot name loser", second)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(code_of(&error), Code::AlreadyExists);
    let named = host.find_snapshot("shared-snapshot").unwrap();
    assert_eq!(named.id, winner.id);
    assert_eq!(named.source, A);
    assert_eq!(named.generation, first_generation);
    assert_eq!(
        host.catalog
            .references(&generation_key(&first_generation))
            .unwrap(),
        vec![snapshot_key(&winner.id)]
    );
    assert!(
        host.catalog
            .references(&generation_key(&second_generation))
            .unwrap()
            .is_empty()
    );
    assert!(h.runtime.frozen().is_empty());

    host.sweep_orphans().await.unwrap();
    assert!(h.storage.has_checkpoint(&first_generation));
    assert!(!h.storage.has_checkpoint(&second_generation));
    assert!(
        host.catalog
            .record::<Generation>("generations", &second_generation)
            .unwrap()
            .is_none()
    );
    assert_eq!(host.list_snapshots().unwrap().len(), 1);
    let clone = new_uuid();
    host.create_converged(intent(
        &clone,
        Spec {
            snapshot: "shared-snapshot".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    assert_eq!(
        h.storage
            .marker(
                host.find(&clone).unwrap().working.as_ref().unwrap(),
                "owner"
            )
            .as_deref(),
        Some("first")
    );
    assert_eq!(h.runtime.writer_overlap_count(), 0);
}

/// GC wins while reservation is awaiting metadata. A stale resolver must not
/// resurrect either the logical generation or a pin to its deleted payload.
#[tokio::test]
async fn snapshot_retirement_during_resolution_cannot_publish_a_dangling_pin() {
    let mut h = Harness::new();
    let mut host = h.host(CATALOG_FC);
    host.create_converged(intent(A, catalog_vm()))
        .await
        .unwrap();
    let snapshot = host.create_snapshot(A, "retiring-source").await.unwrap();
    let named = host.find_snapshot(&snapshot.id).unwrap();
    let generation = host.generation(&named.generation).unwrap();
    forget_generation_disk(&host, &generation.id);
    let boundary = FakeBoundary::new();
    *h.storage.checkpoint_disk_boundary.lock().unwrap() = Some(boundary.clone());
    let mut reserving_host = host.fork().unwrap();
    let reservation = tokio::spawn(async move {
        reserving_host
            .reserve(intent(B, catalog_snapshot("retiring-source")))
            .await
    });
    boundary.entered().await;
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", B)
            .unwrap()
            .is_none()
    );
    host.delete_snapshot(&snapshot.id).await.unwrap();
    assert!(!h.storage.has_checkpoint(&generation.payload.id));
    assert!(
        host.catalog
            .record::<Generation>("generations", &generation.id)
            .unwrap()
            .is_none()
    );
    boundary.release();
    assert!(
        bounded("retired-source reservation", reservation)
            .await
            .unwrap()
            .is_err()
    );
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", B)
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .references(&snapshot_key(&snapshot.id))
            .unwrap()
            .is_empty()
    );
    assert!(
        host.catalog
            .references(&generation_key(&generation.id))
            .unwrap()
            .is_empty()
    );
    assert!(
        host.catalog
            .record::<Generation>("generations", &generation.id)
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .operation(&operation_id("reserve", B))
            .unwrap()
            .is_none()
    );
    assert_eq!(h.vm.launches(), 1);
    assert_eq!(h.vm.writer_overlap_count(), 0);
}

/// A sibling snapshot is retired during source resolution. Once reservation
/// pins the surviving name, neither its deletion nor an explicit GC pass may
/// delete the payload. After the clone consumes its direct launch-source pin,
/// the snapshot chain alone must still retain that actual marker-bearing payload.
#[tokio::test]
async fn reservation_pins_surviving_source_across_concurrent_generation_gc() {
    let mut h = Harness::new();
    let mut host = h.host(CATALOG_FC);
    host.create_converged(intent(A, catalog_vm()))
        .await
        .unwrap();
    let working = host.find(A).unwrap().working.unwrap();
    h.storage
        .write_marker(&working, "source", "must-survive-gc");
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    let source = host.create_snapshot(A, "pinned-source").await.unwrap();
    let sibling = host.create_snapshot(A, "retired-sibling").await.unwrap();
    let generation_id = host.find_snapshot(&source.id).unwrap().generation;
    assert_eq!(
        host.find_snapshot(&sibling.id).unwrap().generation,
        generation_id
    );
    host.delete_converged(A).await.unwrap();
    let payload = host.generation(&generation_id).unwrap().payload;
    forget_generation_disk(&host, &generation_id);
    let boundary = FakeBoundary::new();
    *h.storage.checkpoint_disk_boundary.lock().unwrap() = Some(boundary.clone());
    let mut reserving_host = host.fork().unwrap();
    let reservation = tokio::spawn(async move {
        reserving_host
            .reserve(intent(B, catalog_snapshot("pinned-source")))
            .await
    });
    boundary.entered().await;
    host.delete_snapshot(&sibling.id).await.unwrap();
    host.gc_generation(&generation_id).await.unwrap();
    assert!(h.storage.has_checkpoint(&payload.id));
    boundary.release();
    bounded("source pin publication", reservation)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        host.find(B).unwrap().origin.as_deref(),
        Some(source.id.as_str())
    );
    assert_eq!(
        host.catalog.references(&snapshot_key(&source.id)).unwrap(),
        vec![owner(B)]
    );
    assert_eq!(
        host.find(B).unwrap().launch_source,
        LaunchSource::Checkpoint {
            generation: generation_id.clone()
        }
    );
    assert_eq!(
        host.catalog
            .references(&generation_key(&generation_id))
            .unwrap(),
        vec![owner(B), snapshot_key(&source.id)]
    );
    let error = host.delete_snapshot(&source.id).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    host.gc_generation(&generation_id).await.unwrap();
    assert!(h.storage.has_checkpoint(&payload.id));
    assert!(
        !h.storage
            .calls()
            .contains(&format!("delete_checkpoint {}", payload.id))
    );
    host.create_converged(intent(B, Spec::default()))
        .await
        .unwrap();
    let launched = host.find(B).unwrap();
    assert_eq!(launched.launch_source, LaunchSource::Current);
    assert!(launched.checkpoint.is_none());
    assert!(launched.admits());
    // First-writer admission, not a fixture pin edit, consumes direct ownership.
    // The origin's snapshot chain must now be sufficient to defeat GC by itself.
    assert_eq!(
        host.catalog.references(&snapshot_key(&source.id)).unwrap(),
        vec![owner(B)]
    );
    assert_eq!(
        host.catalog
            .references(&generation_key(&generation_id))
            .unwrap(),
        vec![snapshot_key(&source.id)]
    );
    let error = host.delete_snapshot(&source.id).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    host.gc_generation(&generation_id).await.unwrap();
    assert!(h.storage.has_checkpoint(&payload.id));
    assert!(
        !h.storage
            .calls()
            .contains(&format!("delete_checkpoint {}", payload.id))
    );
    let cloned = launched.working.unwrap();
    assert_eq!(
        h.storage.marker(&cloned, "source").as_deref(),
        Some("must-survive-gc")
    );
    assert_eq!(h.vm.writer_peak(&cloned.id), 1);
    assert_eq!(h.vm.writer_overlap_count(), 0);
}

/// Poll the second fork all the way to its keyed build wait while the first
/// builder is stopped inside prepare_base. Without the key lock it completes
/// a second build here, before the first has even sealed its checkpoint.
#[tokio::test]
async fn same_key_derived_base_is_built_once_across_host_forks() {
    let mut h = Harness::new();
    let host = h.host(CATALOG_FC);
    let boundary = FakeBoundary::new();
    *h.vm.prepare_base_boundary.lock().unwrap() = Some(boundary.clone());
    let mut first_host = host.fork().unwrap();
    let first = tokio::spawn(async move { first_host.reserve(intent(A, catalog_vm())).await });
    boundary.entered().await;
    let mut second_host = host.fork().unwrap();
    let second = second_host.reserve(intent(B, catalog_vm()));
    tokio::pin!(second);
    let polled = poll_fn(|cx| Poll::Ready(second.as_mut().poll(cx))).await;
    assert!(
        polled.is_pending(),
        "second fork built the same derived key concurrently"
    );
    assert_eq!(
        h.vm.calls()
            .iter()
            .filter(|call| call.starts_with("prepare_base "))
            .count(),
        1
    );
    assert_eq!(
        host.catalog
            .record_ids("pending_derived_bases")
            .unwrap()
            .len(),
        1
    );
    assert!(host.catalog.record_ids("derived_bases").unwrap().is_empty());
    assert_eq!(h.storage.working.lock().unwrap().len(), 1);

    boundary.release();
    bounded("first derived-base builder", first)
        .await
        .unwrap()
        .unwrap();
    bounded("second derived-base waiter", second).await.unwrap();
    assert_eq!(
        h.vm.calls()
            .iter()
            .filter(|call| call.starts_with("prepare_base "))
            .count(),
        1
    );
    let bases = host
        .catalog
        .records::<DerivedBase>("derived_bases")
        .unwrap();
    assert_eq!(bases.len(), 1);
    let base = &bases[0];
    assert_eq!(base.base_uuid, h.images.base.uuid);
    assert_eq!(base.runtime, RuntimeKind::Firecracker);
    assert!(h.storage.has_checkpoint(&base.checkpoint.id));
    assert_eq!(
        h.storage.disks.lock().unwrap()[&base.checkpoint.id],
        4 << 30
    );
    assert!(
        host.catalog
            .record_ids("pending_derived_bases")
            .unwrap()
            .is_empty()
    );
    assert!(h.storage.working.lock().unwrap().is_empty());
    assert_eq!(
        host.find(A).unwrap().image.digest,
        host.find(B).unwrap().image.digest
    );
    assert_eq!(h.vm.launches(), 0);
}

/// The allocator has no await between inventory and publication. Use two OS
/// threads and a callback at that exact boundary, not a task-start barrier or
/// a final lease count. With authority, the first waits for the second to try
/// admission; without authority, it waits until both have selected from the
/// old inventory, deterministically exposing duplicate addresses.
#[tokio::test]
async fn concurrent_full_allocations_have_distinct_leases_and_guest_addresses() {
    let mut h = Harness::new();
    let mut host = h.host(FULL_HOST);
    let first_incarnation = new_uuid();
    let second_incarnation = new_uuid();
    // (first selected, second attempted admission, second selected)
    let progress = Arc::new((
        StdMutex::new((false, false, false)),
        std::sync::Condvar::new(),
    ));
    let callback_progress = progress.clone();
    let callback_authority = host.authority.clone();
    let callback_first = first_incarnation.clone();
    let callback_second = second_incarnation.clone();
    host.network_allocation_hook = Some(Arc::new(move |incarnation, before_lock| {
        let (state, changed) = &*callback_progress;
        if incarnation == callback_second && before_lock {
            state.lock().unwrap().1 = true;
            changed.notify_all();
        } else if incarnation == callback_first && !before_lock {
            let authority_held = callback_authority.try_lock().is_err();
            let mut state = state.lock().unwrap();
            state.0 = true;
            changed.notify_all();
            let (state, _) = changed
                .wait_timeout_while(state, Duration::from_secs(30), |state| {
                    if authority_held { !state.1 } else { !state.2 }
                })
                .unwrap();
            assert!(
                if authority_held { state.1 } else { state.2 },
                "second allocation did not reach its controlled boundary"
            );
        } else if incarnation == callback_second && !before_lock {
            state.lock().unwrap().2 = true;
            changed.notify_all();
        }
    }));
    let mut first_host = host.fork().unwrap();
    let mut second_host = host.fork().unwrap();
    let first_id = first_incarnation.clone();
    let second_id = second_incarnation.clone();
    let (completed, results) = std::sync::mpsc::channel();
    let first_completed = completed.clone();
    let first = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result =
            runtime.block_on(first_host.attach_network(A, &first_id, crate::network::Link::Veth));
        first_completed.send((first_id, result)).unwrap();
    });
    {
        let (state, changed) = &*progress;
        let (state, _) = changed
            .wait_timeout_while(state.lock().unwrap(), Duration::from_secs(30), |state| {
                !state.0
            })
            .unwrap();
        assert!(state.0, "first allocation never selected its address");
    }
    let second = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result =
            runtime.block_on(second_host.attach_network(B, &second_id, crate::network::Link::Veth));
        completed.send((second_id, result)).unwrap();
    });
    let mut attached = BTreeMap::new();
    for _ in 0..2 {
        let (incarnation, result) = results
            .recv_timeout(Duration::from_secs(30))
            .expect("allocation thread stalled");
        attached.insert(incarnation, result.unwrap());
    }
    first.join().unwrap();
    second.join().unwrap();
    let first = &attached[&first_incarnation];
    let second = &attached[&second_incarnation];
    assert_ne!(
        first.address, second.address,
        "two guests received the same address"
    );
    assert_ne!(first.port, second.port);
    assert_ne!(first.mac, second.mac);
    let first_lease = host
        .catalog
        .record::<Lease>("leases", &first_incarnation)
        .unwrap()
        .unwrap();
    let second_lease = host
        .catalog
        .record::<Lease>("leases", &second_incarnation)
        .unwrap()
        .unwrap();
    assert_eq!(first_lease.sandbox, A);
    assert_eq!(second_lease.sandbox, B);
    assert_eq!(first_lease.address, first.address);
    assert_eq!(second_lease.address, second.address);
    assert_ne!(first_lease.address, second_lease.address);
    let tools = h.tools.as_ref().unwrap().tools.lock().unwrap();
    for attachment in [first, second] {
        assert!(tools.calls.iter().any(|call| call.contains(&format!(
            "neigh replace {} lladdr {}",
            attachment.address, attachment.mac
        ))));
        assert!(tools.calls.iter().any(|call| call.contains(&format!(
            "addr add {}/{} dev eth0",
            attachment.address, attachment.prefix
        ))));
        assert!(
            tools
                .ports
                .iter()
                .any(|port| port.contains(&attachment.port)
                    && port.contains(&attachment.address.to_string()))
        );
    }
}
