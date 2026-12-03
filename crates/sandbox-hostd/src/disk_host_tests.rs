//! Per-sandbox disk selection against fake metadata; no root or disk images.
use super::*;

const FC: &str = r#"{"firecracker":{"disk_bytes":4294967296}}"#;
fn sized(bytes: u64) -> Spec {
    Spec {
        runtime: FIRECRACKER,
        disk_bytes: bytes,
        ..plain()
    }
}
fn from_snapshot(name: &str, bytes: u64) -> Spec {
    Spec {
        runtime: FIRECRACKER,
        snapshot: name.into(),
        disk_bytes: bytes,
        ..Default::default()
    }
}

#[tokio::test]
async fn disk_requests_validate_before_reservation_and_require_firecracker() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    assert!(host.get_host(false).await.unwrap().capabilities.disk_size);
    for bytes in [1, (1 << 30) - 1, (1 << 30) + 1, i64::MAX as u64, 1 << 63] {
        let error = host
            .create_converged(intent(A, sized(bytes)))
            .await
            .unwrap_err();
        assert_eq!(code_of(&error), Code::InvalidArgument);
        assert!(
            host.catalog
                .record::<SandboxRecord>("sandboxes", A)
                .unwrap()
                .is_none()
        );
    }
    let error = host
        .reserve(intent(
            A,
            Spec {
                disk_bytes: 1 << 30,
                ..plain()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert!(h.images.resolved().is_empty());
    drop(host);
    let mut host = h.host("{}");
    assert!(!host.get_host(false).await.unwrap().capabilities.disk_size);
    assert_eq!(
        host.create_converged(intent(A, plain()))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        0
    );
}

#[tokio::test]
async fn reservation_freezes_default_and_bases_are_capacity_specific() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    let reserved = host.reserve(intent(A, sized(0))).await.unwrap();
    assert_eq!(reserved.spec.resources.disk_bytes, 0);
    assert_eq!(reserved.effective_resources.disk_bytes, 4 << 30);
    host.config.firecracker.as_mut().unwrap().disk_bytes = 16 << 30;
    assert_eq!(
        host.reserve(intent(A, sized(0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        4 << 30
    );
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
    host.create_converged(intent(B, sized(1 << 30)))
        .await
        .unwrap();
    let c = new_uuid();
    host.create_converged(intent(&c, sized(0))).await.unwrap();
    for (id, expected) in [(A, 4 << 30), (B, 1 << 30), (&c, 16 << 30)] {
        let record = host.find(id).unwrap();
        assert_eq!(record.resources.disk_bytes, expected);
        assert_eq!(
            h.storage.disks.lock().unwrap()[&record.working.unwrap().id],
            expected
        );
    }
    let bases = host
        .catalog
        .records::<DerivedBase>("derived_bases")
        .unwrap();
    assert_eq!(bases.len(), 3);
    let mut sizes: Vec<_> = bases
        .iter()
        .map(|base| h.storage.disks.lock().unwrap()[&base.checkpoint.id])
        .collect();
    sizes.sort_unstable();
    assert_eq!(sizes, [1 << 30, 4 << 30, 16 << 30]);
    let error = host.reserve(intent(A, sized(8 << 30))).await.unwrap_err();
    assert_eq!(code_of(&error), Code::AlreadyExists);
}

#[tokio::test]
async fn filesystem_clones_inherit_or_grow_but_never_shrink() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    host.create_snapshot(A, "disk-source").await.unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 32 << 30;
    assert_eq!(
        host.create_converged(intent(B, from_snapshot("disk-source", 0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
    let c = new_uuid();
    assert_eq!(
        host.create_converged(intent(&c, from_snapshot("disk-source", 8 << 30)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        8 << 30
    );
    let d = new_uuid();
    let error = host
        .reserve(intent(&d, from_snapshot("disk-source", 1 << 30)))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", &d)
            .unwrap()
            .is_none()
    );
    host.lifecycle_converged("suspend", &c, "", None)
        .await
        .unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    host.lifecycle_converged("start", &c, "", None)
        .await
        .unwrap();
    let record = host.find(&c).unwrap();
    assert_eq!(
        h.storage.disks.lock().unwrap()[&record.working.unwrap().id],
        8 << 30
    );
}

#[tokio::test]
async fn memory_clones_and_restore_preserve_exact_capacity() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    host.create_snapshot(A, "memory-disk").await.unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    for bytes in [1 << 30, 4 << 30] {
        let id = new_uuid();
        let error = host
            .reserve(intent(&id, from_snapshot("memory-disk", bytes)))
            .await
            .unwrap_err();
        assert_eq!(code_of(&error), Code::FailedPrecondition);
        assert!(
            host.catalog
                .record::<SandboxRecord>("sandboxes", &id)
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        host.create_converged(intent(B, from_snapshot("memory-disk", 0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
    let exact = new_uuid();
    assert_eq!(
        host.create_converged(intent(&exact, from_snapshot("memory-disk", 2 << 30)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let record = host.find(A).unwrap();
    assert_eq!(record.resources.disk_bytes, 2 << 30);
    assert_eq!(
        h.storage.disks.lock().unwrap()[&record.working.unwrap().id],
        2 << 30
    );
}

#[tokio::test]
async fn legacy_memory_metadata_comes_from_disk_not_changed_host_default() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    host.create_snapshot(A, "legacy-memory-disk").await.unwrap();
    let mut record = host.find(A).unwrap();
    record.resources.disk_bytes = 0;
    record.spec.disk_bytes = 0;
    host.save(&record).unwrap();
    let checkpoint = record.checkpoint.unwrap();
    let mut generation = host.generation(&checkpoint).unwrap();
    generation.disk_bytes = 0;
    generation.memory.as_mut().unwrap().resources.disk_bytes = 0;
    host.catalog
        .put_record("generations", &checkpoint, &generation)
        .unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    assert_eq!(
        host.create_converged(intent(B, from_snapshot("legacy-memory-disk", 0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    assert_eq!(host.get(A).unwrap().effective_resources.disk_bytes, 2 << 30);
    assert_eq!(
        host.generation(&checkpoint)
            .unwrap()
            .memory
            .unwrap()
            .resources
            .disk_bytes,
        2 << 30
    );
}

#[tokio::test]
async fn legacy_filesystem_generation_and_resident_record_use_actual_metadata() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    let mut record = host.find(A).unwrap();
    record.resources.disk_bytes = 0;
    record.spec.disk_bytes = 0;
    host.save(&record).unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    host.create_snapshot(A, "legacy-fs-disk").await.unwrap();
    let snapshot = host.find_snapshot("legacy-fs-disk").unwrap();
    let mut generation = host.generation(&snapshot.generation).unwrap();
    assert_eq!(generation.disk_bytes, 2 << 30);
    generation.disk_bytes = 0;
    host.catalog
        .put_record("generations", &snapshot.generation, &generation)
        .unwrap();
    assert_eq!(
        host.create_converged(intent(B, from_snapshot("legacy-fs-disk", 0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap();
    assert_eq!(host.get(A).unwrap().effective_resources.disk_bytes, 2 << 30);
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    assert_eq!(host.get(A).unwrap().effective_resources.disk_bytes, 2 << 30);
}

#[tokio::test]
async fn inherited_unaligned_legacy_capacity_is_preserved_but_new_requests_are_rejected() {
    let legacy = (1 << 30) + 1;
    for memory in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host(FC);
        host.create_converged(intent(A, sized(2 << 30)))
            .await
            .unwrap();
        let mut record = host.find(A).unwrap();
        record.resources.disk_bytes = 0;
        record.spec.disk_bytes = 0;
        h.storage
            .disks
            .lock()
            .unwrap()
            .insert(record.working.as_ref().unwrap().id.clone(), legacy);
        host.save(&record).unwrap();
        let action = if memory { "suspend-memory" } else { "suspend" };
        host.lifecycle_converged(action, A, "", None).await.unwrap();
        host.create_snapshot(A, "unaligned-legacy").await.unwrap();
        let mut record = host.find(A).unwrap();
        record.resources.disk_bytes = 0;
        host.save(&record).unwrap();
        let checkpoint = record.checkpoint.clone().unwrap();
        let mut generation = host.generation(&checkpoint).unwrap();
        generation.disk_bytes = 0;
        if let Some(saved) = &mut generation.memory {
            saved.resources.disk_bytes = 0;
        }
        host.catalog
            .put_record("generations", &checkpoint, &generation)
            .unwrap();
        host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
        assert_eq!(
            host.create_converged(intent(B, from_snapshot("unaligned-legacy", 0)))
                .await
                .unwrap()
                .effective_resources
                .disk_bytes,
            legacy
        );
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        let record = host.find(A).unwrap();
        assert_eq!(record.resources.disk_bytes, legacy);
        assert_eq!(
            h.storage.disks.lock().unwrap()[&record.working.unwrap().id],
            legacy
        );
        let id = new_uuid();
        assert_eq!(
            code_of(
                &host
                    .reserve(intent(&id, from_snapshot("unaligned-legacy", legacy)))
                    .await
                    .unwrap_err()
            ),
            Code::InvalidArgument
        );
        if !memory {
            assert_eq!(
                host.create_converged(intent(&id, from_snapshot("unaligned-legacy", 2 << 30)))
                    .await
                    .unwrap()
                    .effective_resources
                    .disk_bytes,
                2 << 30
            );
        }
    }
}

#[tokio::test]
async fn missing_legacy_disk_never_falls_back_to_host_default() {
    for suspended in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host(FC);
        host.create_converged(intent(A, sized(2 << 30)))
            .await
            .unwrap();
        if suspended {
            host.lifecycle_converged("suspend-memory", A, "", None)
                .await
                .unwrap();
        }
        let mut record = host.find(A).unwrap();
        record.resources.disk_bytes = 0;
        record.spec.disk_bytes = 0;
        host.save(&record).unwrap();
        let disk_id = if suspended {
            let id = record.checkpoint.clone().unwrap();
            let mut generation = host.generation(&id).unwrap();
            generation.disk_bytes = 0;
            generation.memory.as_mut().unwrap().resources.disk_bytes = 0;
            host.catalog
                .put_record("generations", &id, &generation)
                .unwrap();
            id
        } else {
            record.working.as_ref().unwrap().id.clone()
        };
        h.storage.disks.lock().unwrap().remove(&disk_id);
        host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
        let before = host.find(A).unwrap();
        let calls = h.vm.calls();
        let storage = h.storage.calls();
        let request = new_uuid();
        let action = if suspended { "start" } else { "pause" };
        host.lifecycle(action, A, &request, None).await.unwrap();
        assert!(host.reconcile(A).await.is_err());
        let after = host.find(A).unwrap();
        assert_eq!(
            after.desired_execution,
            if suspended {
                DesiredExecution::Running
            } else {
                DesiredExecution::Paused
            }
        );
        assert!(!after.admits());
        assert_eq!(
            after.resources.disk_bytes, 0,
            "used the changed host default"
        );
        assert_eq!(after.spec.disk_bytes, 0);
        assert_eq!(after.checkpoint, before.checkpoint);
        assert_eq!(
            after.runtime.as_ref().map(|r| &r.id),
            before.runtime.as_ref().map(|r| &r.id)
        );
        assert_eq!(
            h.vm.calls(),
            calls,
            "missing metadata caused a runtime mutation"
        );
        assert_eq!(
            h.storage.calls(),
            storage,
            "missing metadata caused a storage mutation"
        );
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "pending"
        );
    }
}

#[tokio::test]
async fn conflicting_legacy_memory_capacity_fails_without_rewriting_metadata() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    let mut record = host.find(A).unwrap();
    record.resources.disk_bytes = 0;
    host.save(&record).unwrap();
    let checkpoint = record.checkpoint.unwrap();
    let mut generation = host.generation(&checkpoint).unwrap();
    generation.disk_bytes = 0;
    generation.memory.as_mut().unwrap().resources.disk_bytes = 4 << 30;
    host.catalog
        .put_record("generations", &checkpoint, &generation)
        .unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    let request = new_uuid();
    let error = host
        .lifecycle_converged("start", A, &request, None)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("disagrees"));
    assert_eq!(host.find(A).unwrap().resources.disk_bytes, 0);
    let unchanged = host.generation(&checkpoint).unwrap();
    assert_eq!(unchanged.disk_bytes, 0);
    assert_eq!(unchanged.memory.unwrap().resources.disk_bytes, 4 << 30);
    let pending = host.find(A).unwrap();
    assert_eq!(pending.desired_execution, DesiredExecution::Running);
    assert!(!pending.admits());
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "pending"
    );
}

#[tokio::test]
async fn legacy_reserved_snapshot_inherits_actual_capacity() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, sized(2 << 30)))
        .await
        .unwrap();
    host.create_snapshot(A, "old-reservation").await.unwrap();
    host.reserve(intent(B, from_snapshot("old-reservation", 0)))
        .await
        .unwrap();
    let mut record = host.find(B).unwrap();
    record.resources.disk_bytes = 0;
    host.save(&record).unwrap();
    let snapshot = host.find_snapshot("old-reservation").unwrap();
    let mut generation = host.generation(&snapshot.generation).unwrap();
    generation.disk_bytes = 0;
    host.catalog
        .put_record("generations", &snapshot.generation, &generation)
        .unwrap();
    host.config.firecracker.as_mut().unwrap().disk_bytes = 64 << 30;
    assert_eq!(
        host.create_converged(intent(B, Spec::default()))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        2 << 30
    );
}

#[tokio::test]
async fn gvisor_snapshot_conversion_selects_fresh_firecracker_capacity() {
    let mut h = Harness::new();
    let mut host = h.host(FC);
    host.create_converged(intent(A, plain())).await.unwrap();
    host.create_snapshot(A, "directory-snapshot").await.unwrap();
    assert_eq!(
        host.create_converged(intent(B, from_snapshot("directory-snapshot", 0)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        4 << 30
    );
    let id = new_uuid();
    assert_eq!(
        host.create_converged(intent(&id, from_snapshot("directory-snapshot", 1 << 30)))
            .await
            .unwrap()
            .effective_resources
            .disk_bytes,
        1 << 30
    );
}

#[test]
fn omitted_disk_keeps_legacy_intent_shape() {
    let spec = plain();
    let json = serde_json::to_value(&spec).unwrap();
    assert!(json.get("disk_bytes").is_none());
    assert_eq!(serde_json::from_value::<Spec>(json).unwrap().disk_bytes, 0);
    let config: HostConfig = serde_json::from_str("{}").unwrap();
    let resources = config.defaults();
    let json = serde_json::to_value(resources).unwrap();
    assert!(json.get("disk_bytes").is_none());
    assert_eq!(
        serde_json::from_value::<Resources>(json)
            .unwrap()
            .disk_bytes,
        0
    );
}
