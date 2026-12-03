//! Migration and in-flight observation regressions for the controller seam.
//! All rows are in a temporary SQLite catalog; all backends remain in memory.
use super::*;

/// Encode the pre-controller format, not a modern Rust value with controller
/// defaults explicitly populated. Reopening exercises the serialized boundary.
fn put_legacy_record(host: &Host, record: &SandboxRecord) {
    let mut value = serde_json::to_value(record).unwrap();
    let object = value.as_object_mut().unwrap();
    for key in [
        "desired_execution",
        "generation",
        "observed_generation",
        "status_version",
        "suspend_memory",
        "controller_error",
        "ready",
        "ready_reason",
        "ready_transition_time",
        "guest_hold_token",
        "execution_started",
        "launch_source",
        "write_epoch",
        "planned_checkpoint_revision",
        "planned_checkpoint_epoch",
        "planned_checkpoint_working",
        "observed_at",
    ] {
        object.remove(key);
    }
    let serialized = serde_json::to_string(&value).unwrap();
    let decoded: SandboxRecord = serde_json::from_str(&serialized).unwrap();
    assert_eq!(decoded.desired_execution, DesiredExecution::Unspecified);
    assert_eq!(decoded.generation, 0);
    host.catalog
        .put_record(
            "sandboxes",
            &record.id,
            &serde_json::from_str::<Value>(&serialized).unwrap(),
        )
        .unwrap();
}

/// An upgrade from the controller format before launch provenance existed.
/// Keep all command/write epochs; only the newly added field is absent on disk.
fn put_record_without_launch_source(host: &Host, record: &SandboxRecord) {
    let mut encoded = serde_json::to_value(record).unwrap();
    assert!(
        encoded
            .as_object_mut()
            .unwrap()
            .remove("launch_source")
            .is_some()
    );
    let serialized = serde_json::to_string(&encoded).unwrap();
    let decoded: SandboxRecord = serde_json::from_str(&serialized).unwrap();
    assert_eq!(
        decoded.launch_source,
        crate::records::LaunchSource::Unspecified
    );
    assert_eq!(decoded.generation, record.generation);
    assert_eq!(decoded.revision, record.revision);
    assert_eq!(decoded.write_epoch, record.write_epoch);
    assert_eq!(decoded.observed_generation, record.observed_generation);
    assert_eq!(decoded.status_version, record.status_version);
    host.catalog
        .put_record(
            "sandboxes",
            &record.id,
            &serde_json::from_str::<Value>(&serialized).unwrap(),
        )
        .unwrap();
}

#[tokio::test]
async fn serialized_legacy_records_and_original_operation_shapes_migrate_and_replay() {
    for shape in [
        "lifecycle-start",
        "lifecycle-suspend",
        "delete",
        "create-minimal",
        "create-config",
    ] {
        let mut h = Harness::new();
        let mut host = h.host("{}");
        let creating = shape.starts_with("create-");
        if creating {
            host.reserve(intent(A, plain())).await.unwrap();
        } else {
            host.create_converged(intent(A, plain())).await.unwrap();
        }
        let mut record = host.find(A).unwrap();
        let (action, op, original_intent) = match shape {
            "lifecycle-start" | "lifecycle-suspend" => {
                let action = if shape == "lifecycle-start" {
                    "start"
                } else {
                    "suspend"
                };
                (
                    action,
                    new_uuid(),
                    json!({"action": action, "target": A, "expected_revision": 40}),
                )
            }
            "delete" => (
                "delete",
                operation_id("delete", A),
                json!({"action": "delete", "target": A}),
            ),
            "create-minimal" => (
                "create",
                operation_id("create", A),
                json!({"action": "create", "target": A}),
            ),
            "create-config" => (
                "create",
                operation_id("create", A),
                // The original Intent::json shape includes requested config.
                json!({"action": "create", "target": A, "name": "", "labels": {}, "spec": plain()}),
            ),
            _ => unreachable!(),
        };
        if creating {
            let working = h.storage.add_working(&new_uuid());
            record.planned_working = Some(working.id.clone());
            record.working = Some(working);
            record.planned_runtime = Some(new_uuid());
            record.state = "creating".into();
        } else {
            record.state = "recovery_required".into();
        }
        let working = record.working.clone().unwrap();
        h.storage
            .write_marker(&working, "legacy", "newer-than-checkpoint");
        record.revision = 41;
        record.pending_operation = Some(op.clone());
        record.fence = Some(op.clone());
        host.catalog.begin_operation(&op, &original_intent).unwrap();
        let legacy_operation = host.catalog.operation(&op).unwrap().unwrap();
        assert_eq!(
            legacy_operation.generation, 0,
            "fixture accidentally used modern intent"
        );
        put_legacy_record(&host, &record);
        drop(host);

        let mut host = h.host("{}");
        host.recover().await.unwrap();
        let migrated = host.find(A).unwrap();
        let target = match action {
            "create" | "start" => DesiredExecution::Running,
            "suspend" => DesiredExecution::Suspended,
            "delete" => DesiredExecution::Deleted,
            _ => unreachable!(),
        };
        assert_eq!(migrated.desired_execution, target, "{shape}");
        assert_eq!(
            migrated.generation, 41,
            "migration invented a new desired command"
        );
        assert_eq!(migrated.revision, 41);
        assert_eq!(
            h.storage.marker(&working, "legacy").as_deref(),
            Some("newer-than-checkpoint")
        );
        // Replaying the accepted old shape must precede current CAS: the
        // original expected revision (40) is deliberately no longer current.
        match action {
            "create" => {
                host.create(intent(A, plain())).await.unwrap();
            }
            "delete" => {
                host.delete(A).await.unwrap();
            }
            _ => {
                host.lifecycle(action, A, &op, Some(40)).await.unwrap();
            }
        }
        assert_eq!(
            host.find(A).unwrap().revision,
            41,
            "{shape} replay accepted a fresh command"
        );
        host.reconcile(A).await.unwrap();
        let completed = host.catalog.operation(&op).unwrap().unwrap();
        assert_eq!(completed.state, "completed", "{shape}");
        assert_eq!(completed.action, action);
        assert_eq!(completed.target, A);
        match action {
            "create" => {
                host.create(intent(A, plain())).await.unwrap();
            }
            "delete" => {
                host.delete(A).await.unwrap();
            }
            _ => {
                host.lifecycle(action, A, &op, Some(40)).await.unwrap();
            }
        }
        assert_eq!(
            host.catalog.operation(&op).unwrap().unwrap(),
            completed,
            "{shape} rewrote terminal history"
        );
        assert_eq!(host.find(A).unwrap().generation, 41);
        if action == "start" || action == "create" {
            let current = host.find(A).unwrap();
            assert!(current.admits());
            assert_eq!(current.working.as_ref().unwrap().uuid, working.uuid);
            assert_eq!(
                h.storage
                    .marker(current.working.as_ref().unwrap(), "legacy")
                    .as_deref(),
                Some("newer-than-checkpoint")
            );
        }
    }
}

#[tokio::test]
async fn missing_launch_source_migration_never_recreates_lost_current_files_from_history() {
    for kind in [GVISOR, FIRECRACKER] {
        for origin in [false, true] {
            for returned_runtime in [false, true] {
                let mut h = Harness::new();
                let mut host = h.host(r#"{"firecracker":{}}"#);
                let runtime = if kind == FIRECRACKER {
                    h.vm.clone()
                } else {
                    h.runtime.clone()
                };
                host.create_converged(intent(A, on(kind, plain())))
                    .await
                    .unwrap();
                let original = host.find(A).unwrap().working.unwrap();
                h.storage
                    .write_marker(&original, "migration", "historical-data");
                host.lifecycle_converged("suspend", A, "", None)
                    .await
                    .unwrap();
                let snapshot = host.create_snapshot(A, "migration-history").await.unwrap();
                let historical_id = host.find_snapshot(&snapshot.id).unwrap().generation;
                let historical = host.generation(&historical_id).unwrap();
                let target = if origin {
                    host.create_converged(intent(
                        B,
                        Spec {
                            snapshot: snapshot.id.clone(),
                            runtime: kind,
                            ..Default::default()
                        },
                    ))
                    .await
                    .unwrap();
                    B
                } else {
                    host.lifecycle_converged("start", A, "", None)
                        .await
                        .unwrap();
                    A
                };
                let current = host.find(target).unwrap().working.unwrap();
                h.storage
                    .write_marker(&current, "migration", "newer-current-data-now-lost");
                let request = new_uuid();
                host.lifecycle("start", target, &request, None)
                    .await
                    .unwrap();
                let mut legacy = host.find(target).unwrap();
                assert!(legacy.execution_started);
                assert!(legacy.runtime.is_some() && legacy.planned_runtime.is_some());
                // Old progress can name a possibly-used writer without having
                // returned its handle. Neither that uncertainty nor an observed
                // error phase grants permission to use historical source data.
                if !returned_runtime {
                    legacy.runtime = None;
                }
                legacy.state = if returned_runtime {
                    "unknown"
                } else {
                    "creating"
                }
                .into();
                legacy.working = None;
                legacy.planned_working = Some(current.id.clone());
                legacy.prepared_generation = None;
                h.storage.delete_working(&current).await.unwrap();
                put_record_without_launch_source(&host, &legacy);
                let accepted = host.catalog.operation(&request).unwrap().unwrap();
                let launches = runtime.launches();
                let mutations = |calls: Vec<String>| {
                    calls
                        .into_iter()
                        .filter(|call| !call.starts_with("reopen_working "))
                        .collect::<Vec<_>>()
                };
                let storage = mutations(h.storage.calls());
                for _ in 0..3 {
                    drop(host);
                    host = h.host(r#"{"firecracker":{}}"#);
                    host.recover().await.unwrap();
                    let migrated = host.find(target).unwrap();
                    assert_eq!(
                        migrated.launch_source,
                        crate::records::LaunchSource::Current
                    );
                    assert_eq!(migrated.generation, legacy.generation);
                    assert_eq!(migrated.revision, legacy.revision);
                    assert_eq!(migrated.write_epoch, legacy.write_epoch);
                    assert_eq!(migrated.observed_generation, legacy.observed_generation);
                    assert!(migrated.status_version >= legacy.status_version);
                    assert!(migrated.execution_started);
                    let error = host.reconcile(target).await.unwrap_err();
                    assert_eq!(code_of(&error), Code::FailedPrecondition, "{error:#}");
                    assert!(format!("{error:#}").contains("current working set is missing"));
                    let blocked = host.find(target).unwrap();
                    assert_eq!(blocked.launch_source, crate::records::LaunchSource::Current);
                    assert_eq!(blocked.generation, legacy.generation);
                    assert_eq!(blocked.revision, legacy.revision);
                    assert_eq!(blocked.write_epoch, legacy.write_epoch);
                    assert!(!blocked.admits());
                    assert_eq!(host.catalog.operation(&request).unwrap().unwrap(), accepted);
                    assert_eq!(
                        runtime.launches(),
                        launches,
                        "migration recreated an uncertain used sandbox"
                    );
                    assert_eq!(
                        mutations(h.storage.calls()),
                        storage,
                        "migration cloned historical files or an empty base"
                    );
                    assert!(h.storage.has_checkpoint(&historical.payload.id));
                    assert_eq!(
                        h.storage.checkpoint_markers.lock().unwrap()[&historical.payload.id]["migration"],
                        "historical-data"
                    );
                    assert!(!h.storage.working.lock().unwrap().contains_key(&current.id));
                }
                assert_eq!(runtime.writer_overlap_count(), 0);
            }
        }
    }
}

#[tokio::test]
async fn missing_launch_source_migration_preserves_legitimate_initial_and_sealed_provenance() {
    for kind in [GVISOR, FIRECRACKER] {
        for source in ["image", "origin", "filesystem", "memory"] {
            if source == "memory" && kind != FIRECRACKER {
                continue;
            }
            let mut h = Harness::new();
            let mut host = h.host(r#"{"firecracker":{}}"#);
            let runtime = if kind == FIRECRACKER {
                h.vm.clone()
            } else {
                h.runtime.clone()
            };
            let (target, expected) = if source == "image" {
                host.create(intent(A, on(kind, plain()))).await.unwrap();
                (A, crate::records::LaunchSource::Image)
            } else {
                host.create_converged(intent(A, on(kind, plain())))
                    .await
                    .unwrap();
                let working = host.find(A).unwrap().working.unwrap();
                h.storage
                    .write_marker(&working, "migration", "legitimate-sealed-files");
                host.lifecycle_converged(
                    if source == "memory" {
                        "suspend-memory"
                    } else {
                        "suspend"
                    },
                    A,
                    "",
                    None,
                )
                .await
                .unwrap();
                let generation = host.find(A).unwrap().checkpoint.unwrap();
                if source == "origin" {
                    let snapshot = host.create_snapshot(A, "migration-origin").await.unwrap();
                    host.create(intent(
                        B,
                        Spec {
                            snapshot: snapshot.id,
                            runtime: kind,
                            ..Default::default()
                        },
                    ))
                    .await
                    .unwrap();
                    (B, crate::records::LaunchSource::Checkpoint { generation })
                } else {
                    (A, crate::records::LaunchSource::Checkpoint { generation })
                }
            };
            let before = host.find(target).unwrap();
            let pending = before
                .pending_operation
                .as_deref()
                .map(|id| host.catalog.operation(id).unwrap().unwrap());
            put_record_without_launch_source(&host, &before);
            for _ in 0..2 {
                drop(host);
                host = h.host(r#"{"firecracker":{}}"#);
                host.recover().await.unwrap();
                let migrated = host.find(target).unwrap();
                assert_eq!(migrated.launch_source, expected, "{kind}/{source}");
                assert_eq!(migrated.generation, before.generation);
                assert_eq!(migrated.revision, before.revision);
                assert_eq!(migrated.write_epoch, before.write_epoch);
                assert_eq!(migrated.observed_generation, before.observed_generation);
                assert!(migrated.status_version >= before.status_version);
                assert_eq!(migrated.execution_started, before.execution_started);
                if let Some(operation) = &pending {
                    assert_eq!(
                        host.catalog.operation(&operation.id).unwrap().as_ref(),
                        Some(operation)
                    );
                }
            }
            if source == "filesystem" || source == "memory" {
                host.lifecycle("start", target, "", None).await.unwrap();
            }
            host.reconcile(target).await.unwrap();
            let running = host.find(target).unwrap();
            assert!(running.admits());
            assert_eq!(running.launch_source, crate::records::LaunchSource::Current);
            assert!(running.write_epoch > before.write_epoch);
            if source != "image" {
                assert_eq!(
                    h.storage
                        .marker(running.working.as_ref().unwrap(), "migration")
                        .as_deref(),
                    Some("legitimate-sealed-files")
                );
            }
            if source == "memory" {
                assert!(
                    runtime
                        .calls()
                        .contains(&format!("restore {}", running.runtime.as_ref().unwrap().id))
                );
            }
            assert_eq!(runtime.writer_overlap_count(), 0);
        }
    }
}

#[tokio::test]
async fn healthy_resync_keeps_status_and_admission_stable_while_guest_probe_is_in_flight() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(r#"{"firecracker":{}}"#);
        let runtime = if kind == FIRECRACKER {
            h.vm.clone()
        } else {
            h.runtime.clone()
        };
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        let before = host.find(A).unwrap();
        assert!(before.admits());
        let incarnation = before.runtime.as_ref().unwrap().id.clone();
        let boundary = h.guest.pause_next_probe();
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await;
        let probing = host.find(A).unwrap();
        assert!(
            probing.admits(),
            "a routine liveness probe closed healthy admission"
        );
        assert_eq!(
            probing.status_version, before.status_version,
            "published a transient unready status"
        );
        assert_eq!(probing.generation, before.generation);
        assert_eq!(probing.revision, before.revision);
        assert_eq!(probing.runtime.unwrap().id, incarnation);
        boundary.release();
        bounded("reconciliation task", pass).await.unwrap().unwrap();
        let after = host.find(A).unwrap();
        assert!(after.admits());
        assert_eq!(after.status_version, before.status_version);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.revision, before.revision);
        assert_eq!(runtime.launches(), 1);
    }
}

#[tokio::test]
async fn delayed_healthy_probe_cannot_complete_a_new_same_target_start_verification() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    host.create_converged(intent(A, plain())).await.unwrap();
    let before = host.find(A).unwrap();
    let boundary = h.guest.pause_next_probe();
    let mut worker = host.fork().unwrap();
    let pass = tokio::spawn(async move { worker.reconcile(A).await });
    boundary.entered().await;
    let request = new_uuid();
    host.lifecycle("start", A, &request, Some(before.revision))
        .await
        .unwrap();
    let accepted = host.find(A).unwrap();
    assert_eq!(accepted.generation, before.generation);
    assert_eq!(accepted.revision, before.revision + 1);
    boundary.release();
    assert!(
        bounded("reconciliation task", pass).await.unwrap().is_err(),
        "old probe crossed the command revision fence"
    );
    let stale = host.find(A).unwrap();
    assert_eq!(stale.revision, accepted.revision);
    assert!(
        !stale.admits(),
        "a pre-command guest probe admitted newer verification"
    );
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "pending"
    );
    host.reconcile(A).await.unwrap();
    assert!(host.find(A).unwrap().admits());
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "completed"
    );
}

#[tokio::test]
async fn accepted_memory_suspension_with_a_dead_runtime_is_unsatisfied_not_a_filesystem_success() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let before = host.find(A).unwrap();
    let working = before.working.unwrap();
    h.storage.write_marker(&working, "memory", "retain-files");
    let request = new_uuid();
    host.lifecycle("suspend-memory", A, &request, None)
        .await
        .unwrap();
    h.vm.disappear(&before.runtime.unwrap().id);
    let holds = h.guest.holds.load(Ordering::SeqCst);
    for _ in 0..2 {
        assert!(host.reconcile(A).await.is_err());
    }
    let after = host.find(A).unwrap();
    assert_eq!(after.desired_execution, DesiredExecution::Suspended);
    assert!(
        after.suspend_memory,
        "silently downgraded requested suspend mode"
    );
    assert_eq!(after.state, "unsatisfied");
    assert!(!after.admits());
    assert!(after.controller_error.is_some());
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "pending"
    );
    assert_eq!(
        h.guest.holds.load(Ordering::SeqCst),
        holds,
        "held a dead guest"
    );
    assert_eq!(
        h.storage.marker(&working, "memory").as_deref(),
        Some("retain-files")
    );
    assert!(
        after.checkpoint.is_none(),
        "published filesystem checkpoint as MEMORY success"
    );
    assert_eq!(h.vm.launches(), 1, "booted a replacement to fake lost RAM");
}

#[tokio::test]
async fn interrupted_memory_save_after_runtime_stop_keeps_explicit_memory_failure_and_working_files()
 {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"firecracker":{}}"#);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    let before = host.find(A).unwrap();
    let old = before.runtime.unwrap().id;
    let working = before.working.unwrap();
    h.storage
        .write_marker(&working, "memory", "saved-before-teardown-fault");
    let request = new_uuid();
    host.lifecycle("suspend-memory", A, &request, None)
        .await
        .unwrap();
    h.vm.fail_delete.store(true, Ordering::SeqCst);
    assert!(host.reconcile(A).await.is_err());
    assert!(h.vm.calls().contains(&format!("save_memory {old}")));
    assert!(
        !h.vm.live().contains(&old),
        "fake memory save did not model the stopped VMM"
    );
    h.vm.fail_delete.store(false, Ordering::SeqCst);
    assert!(host.reconcile(A).await.is_err());
    let after = host.find(A).unwrap();
    assert!(after.suspend_memory);
    assert_eq!(after.desired_execution, DesiredExecution::Suspended);
    assert_eq!(after.state, "unsatisfied");
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "pending"
    );
    assert_eq!(
        h.storage.marker(&working, "memory").as_deref(),
        Some("saved-before-teardown-fault")
    );
    assert!(
        after.checkpoint.is_none(),
        "lost saved-memory progress became a filesystem success"
    );
}

#[tokio::test]
async fn delete_keeps_its_name_and_pending_operation_until_checkpoint_finalizer_succeeds() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(r#"{"firecracker":{}}"#);
        let name = "reusable";
        let named = |id: &str, runtime| {
            let mut value = intent(id, on(runtime, plain()));
            value.name = name.into();
            value
        };
        host.create_converged(named(A, kind)).await.unwrap();
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        let checkpoint = host.find(A).unwrap().checkpoint.unwrap();
        assert!(h.storage.has_checkpoint(&checkpoint));
        h.storage
            .fail_delete_checkpoint
            .store(true, Ordering::SeqCst);
        host.delete(A).await.unwrap();
        let op = operation_id("delete", A);
        assert!(host.reconcile(A).await.is_err());
        let pending = host.find(A).unwrap();
        assert_eq!(pending.desired_execution, DesiredExecution::Deleted);
        assert_eq!(
            pending.state, "deleting",
            "published deleted before all finalizers finished"
        );
        assert!(pending.live());
        assert!(pending.runtime.is_none() && pending.working.is_none());
        assert_eq!(
            pending.planned_checkpoint.as_deref(),
            Some(checkpoint.as_str())
        );
        assert!(h.storage.working.lock().unwrap().is_empty());
        assert!(h.storage.has_checkpoint(&checkpoint));
        assert_eq!(
            host.catalog.operation(&op).unwrap().unwrap().state,
            "pending"
        );
        assert_eq!(host.gates.id_of(name).as_deref(), Some(A));
        assert_eq!(
            code_of(&host.reserve(named(B, GVISOR)).await.unwrap_err()),
            Code::AlreadyExists
        );
        h.storage
            .fail_delete_checkpoint
            .store(false, Ordering::SeqCst);
        host.reconcile(A).await.unwrap();
        let deleted = host.find(A).unwrap();
        assert_eq!(deleted.state, "deleted");
        assert!(!deleted.live());
        assert!(deleted.planned_checkpoint.is_none());
        assert!(!h.storage.has_checkpoint(&checkpoint));
        assert_eq!(
            host.catalog.operation(&op).unwrap().unwrap().state,
            "completed"
        );
        assert!(host.gates.id_of(name).is_none());
        host.reserve(named(B, GVISOR)).await.unwrap();
        assert_eq!(host.gates.id_of(name).as_deref(), Some(B));
        // A stale queued key or repeated Delete cannot resurrect the tombstone
        // as a live name owner, even transiently during another finalizer pass.
        host.delete(A).await.unwrap();
        host.reconcile(A).await.unwrap();
        assert_eq!(host.gates.id_of(name).as_deref(), Some(B));
        assert_eq!(host.find(A).unwrap().state, "deleted");
        assert_eq!(
            host.catalog.operation(&op).unwrap().unwrap().state,
            "completed"
        );
    }
}

#[tokio::test]
async fn fake_checkpoints_copy_markers_instead_of_aliasing_live_working_content() {
    let storage = FakeStorage::default();
    let working = storage.add_working(A);
    storage.write_marker(&working, "value", "checkpoint");
    let checkpoint = storage.checkpoint(&working, B).await.unwrap();
    storage.write_marker(&working, "value", "new-write");
    let cloned = storage
        .clone_checkpoint(&checkpoint, &new_uuid())
        .await
        .unwrap();
    assert_eq!(
        storage.marker(&working, "value").as_deref(),
        Some("new-write")
    );
    assert_eq!(
        storage.marker(&cloned, "value").as_deref(),
        Some("checkpoint")
    );
    storage.write_marker(&cloned, "value", "clone-write");
    assert_eq!(
        storage.marker(&working, "value").as_deref(),
        Some("new-write")
    );
    let wrong_identity = WorkingSet {
        id: working.id.clone(),
        uuid: new_uuid(),
    };
    assert!(storage.reopen_working(&wrong_identity).await.is_err());
}
