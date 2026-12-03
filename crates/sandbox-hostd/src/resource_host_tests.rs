//! Request admission over fake runtimes/storage: never inspect host RAM.
use super::*;

const POOL: &str =
    r#"{"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#;
fn burst(cpu: u32, memory: u64) -> Spec {
    Spec {
        cpu_millis: 4000,
        memory_bytes: 4 << 30,
        cpu_request_millis: cpu,
        memory_request_bytes: memory,
        ..plain()
    }
}

#[tokio::test]
async fn memory_limits_past_the_throttle_point_are_refused_without_intent() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"resource_pool":{"cpu_millis":4000,"memory_bytes":1073741824}}"#);
    let half = Spec {
        cpu_millis: 1000,
        memory_bytes: 512 << 20,
        cpu_request_millis: 500,
        memory_request_bytes: 256 << 20,
        ..plain()
    };
    host.create_converged(intent(A, half.clone()))
        .await
        .unwrap();
    // Requests (512 MiB) fit the budget; limits (1 GiB) pass memory.high.
    let error = host
        .create_converged(intent(B, half.clone()))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    assert!(error.to_string().contains("throttle point"));
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", B)
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .operation(&operation_id("reserve", B))
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .operation(&operation_id("create", B))
            .unwrap()
            .is_none()
    );
    // A suspended sandbox releases its limit; starting it again is refused
    // while the other one holds the room.
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    host.create_converged(intent(B, half)).await.unwrap();
    let error = host
        .lifecycle_converged("start", A, "", None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
}

#[tokio::test]
async fn overbooked_limits_fit_requests_and_paused_counts_until_suspended() {
    let mut h = Harness::new();
    let mut host = h.host(POOL);
    let a = host
        .create_converged(intent(A, burst(500, 512 << 20)))
        .await
        .unwrap();
    assert_eq!(a.effective_resources.cpu_millis, 4000);
    assert_eq!(a.effective_resources.cpu_request_millis, 500);
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap();
    host.create_converged(intent(B, burst(500, 512 << 20)))
        .await
        .unwrap();
    let info = host.get_host(false).await.unwrap();
    assert!(info.capabilities.resource_requests);
    assert_eq!(info.resource_pool.cpu_request_millis, 1000);
    assert_eq!(info.resource_pool.cpu_limit_millis, 8000);
    assert_eq!(info.resource_pool.memory_limit_bytes, 8 << 30);
    let id = new_uuid();
    let error = host
        .create_converged(intent(&id, burst(1, 1)))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", &id)
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .operation(&operation_id("reserve", &id))
            .unwrap()
            .is_none()
    );
    assert!(
        host.catalog
            .operation(&operation_id("create", &id))
            .unwrap()
            .is_none()
    );
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    host.create_converged(intent(&id, burst(500, 512 << 20)))
        .await
        .unwrap();
    let request = new_uuid();
    let before = host.get(A).unwrap();
    let error = host
        .lifecycle_converged("start", A, &request, None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    assert_eq!(host.get(A).unwrap(), before);
    assert!(host.catalog.operation(&request).unwrap().is_none());
    host.lifecycle_converged("suspend", B, "", None)
        .await
        .unwrap();
    // Same request ID remains usable after capacity returns.
    host.lifecycle_converged("start", A, &request, None)
        .await
        .unwrap();
    assert_eq!(
        host.get_host(false)
            .await
            .unwrap()
            .resource_pool
            .cpu_request_millis,
        1000
    );
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap(); // self is not charged twice
}

#[tokio::test]
async fn pressure_refusal_and_reserved_retry_leave_no_lifecycle_intent() {
    let mut h = Harness::new();
    let mut host = h.host(POOL);
    host.available_memory_bytes = (1 << 30) - 1;
    host.reserve(intent(A, burst(500, 256 << 20)))
        .await
        .unwrap();
    assert_eq!(
        host.get_host(false)
            .await
            .unwrap()
            .resource_pool
            .cpu_request_millis,
        0
    );
    let before = host.get(A).unwrap();
    let error = host
        .create_converged(intent(A, Spec::default()))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    assert_eq!(host.get(A).unwrap(), before);
    assert!(
        host.catalog
            .operation(&operation_id("create", A))
            .unwrap()
            .is_none()
    );
    host.available_memory_bytes = 1 << 30;
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
    host.available_memory_bytes = 0;
    // Exact successful retries do not do new admission.
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
}

#[tokio::test]
async fn requests_fail_closed_without_pool_and_validate_after_defaults() {
    let mut h = Harness::new();
    let mut host = h.host("{}");
    assert!(
        !host
            .get_host(false)
            .await
            .unwrap()
            .capabilities
            .resource_requests
    );
    assert!(
        host.get_host(false)
            .await
            .unwrap()
            .resource_pool
            .as_option()
            .is_none()
    );
    let error = host
        .reserve(intent(A, burst(500, 256 << 20)))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    drop(host);
    let mut host = h.host(POOL);
    for spec in [
        Spec {
            cpu_request_millis: 1001,
            ..plain()
        },
        Spec {
            memory_request_bytes: (2 << 30) + 1,
            ..plain()
        },
        Spec {
            cpu_millis: 1000,
            cpu_request_millis: 1001,
            ..plain()
        },
        Spec {
            memory_bytes: 128 << 20,
            memory_request_bytes: (128 << 20) + 1,
            ..plain()
        },
    ] {
        let error = host.reserve(intent(A, spec)).await.unwrap_err();
        assert_eq!(code_of(&error), Code::InvalidArgument);
    }
    host.reserve(intent(A, burst(500, 256 << 20)))
        .await
        .unwrap();
    let error = host
        .reserve(intent(A, burst(501, 256 << 20)))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::AlreadyExists);
}

#[tokio::test]
async fn requests_are_frozen_and_old_zero_records_use_limits() {
    let mut h = Harness::new();
    let mut host = h.host(POOL);
    let spec = Spec {
        cpu_millis: 1000,
        memory_bytes: 512 << 20,
        ..plain()
    };
    host.reserve(intent(A, spec.clone())).await.unwrap();
    let mut record = host.find(A).unwrap();
    record.resources.cpu_request_millis = 0;
    record.resources.memory_request_bytes = 0; // simulate legacy record
    host.save(&record).unwrap();
    host.config.default_cpu_millis = 4000;
    host.config.default_memory_bytes = 4 << 30;
    let again = host.reserve(intent(A, spec)).await.unwrap();
    assert_eq!(again.spec.resources.cpu_request_millis, 0);
    assert_eq!(again.effective_resources.cpu_request_millis, 1000);
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
    assert_eq!(
        host.get_host(false)
            .await
            .unwrap()
            .resource_pool
            .cpu_request_millis,
        1000
    );
}

#[tokio::test]
async fn balloon_floor_is_charged_and_rejected_before_reservation() {
    let mut h = Harness::new();
    let mut host = h.host(
        r#"{"firecracker":{"balloon":true},"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#,
    );
    let small = Spec {
        runtime: FIRECRACKER,
        ..burst(500, (128 << 20) - 1)
    };
    let error = host.create_converged(intent(A, small)).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert!(format!("{error:#}").contains("128 MiB"));
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", A)
            .unwrap()
            .is_none()
    );
    for kind in ["reserve", "create"] {
        assert!(
            host.catalog
                .operation(&operation_id(kind, A))
                .unwrap()
                .is_none()
        );
    }
    host.create_converged(intent(
        A,
        Spec {
            runtime: FIRECRACKER,
            ..burst(500, 128 << 20)
        },
    ))
    .await
    .unwrap();
    assert_eq!(
        host.get_host(false)
            .await
            .unwrap()
            .resource_pool
            .memory_request_bytes,
        256 << 20
    );
    // gVisor has no hidden balloon floor, even on a balloon-enabled host.
    host.create_converged(intent(B, burst(500, 1)))
        .await
        .unwrap();
}

#[tokio::test]
async fn enabling_balloon_rechecks_frozen_requests_before_create_and_start() {
    let mut h = Harness::new();
    let mut host = h.host(
        r#"{"firecracker":{},"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#,
    );
    let small = Spec {
        runtime: FIRECRACKER,
        ..burst(500, (128 << 20) - 1)
    };
    host.reserve(intent(A, small.clone())).await.unwrap();
    host.create_converged(intent(B, small)).await.unwrap();
    host.lifecycle_converged("suspend", B, "", None)
        .await
        .unwrap();
    host.config.firecracker.as_mut().unwrap().balloon = true;
    let before_a = host.get(A).unwrap();
    let before_b = host.get(B).unwrap();
    let error = host
        .create_converged(intent(A, Spec::default()))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert_eq!(host.get(A).unwrap(), before_a);
    assert!(
        host.catalog
            .operation(&operation_id("create", A))
            .unwrap()
            .is_none()
    );
    let request = new_uuid();
    let error = host
        .lifecycle_converged("start", B, &request, None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert_eq!(host.get(B).unwrap(), before_b);
    assert!(host.catalog.operation(&request).unwrap().is_none());
    host.config.firecracker.as_mut().unwrap().balloon = false;
    host.create_converged(intent(A, Spec::default()))
        .await
        .unwrap();
    host.lifecycle_converged("start", B, &request, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn uncertain_incarnation_counts_and_firecracker_overhead_is_reserved() {
    let mut h = Harness::new();
    let mut host = h.host(
        r#"{"firecracker":{},"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#,
    );
    h.vm.fail_launch.store(true, Ordering::SeqCst);
    let spec = Spec {
        runtime: FIRECRACKER,
        ..burst(500, 512 << 20)
    };
    host.create_converged(intent(A, spec)).await.unwrap_err();
    let pending = host.find(A).unwrap();
    assert_eq!(pending.desired_execution, DesiredExecution::Running);
    assert!(!pending.admits());
    let info = host.get_host(false).await.unwrap();
    assert_eq!(info.resource_pool.memory_request_bytes, 640 << 20);
    assert_eq!(
        info.resource_pool.memory_limit_bytes,
        (4 << 30) + (128 << 20)
    );
    let error = host
        .create_converged(intent(B, burst(500, 512 << 20)))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::ResourceExhausted);
    host.lifecycle_converged("suspend", A, "", None)
        .await
        .unwrap();
    host.create_converged(intent(B, burst(500, 512 << 20)))
        .await
        .unwrap();
}

#[tokio::test]
async fn recovery_preserves_legacy_running_baseline_until_explicit_suspension() {
    for fail_teardown in [false, true] {
        let mut h = Harness::new();
        let mut host = h.host(POOL);
        host.create_converged(intent(
            A,
            Spec {
                cpu_millis: 1000,
                memory_bytes: 512 << 20,
                ..plain()
            },
        ))
        .await
        .unwrap();
        let mut record = host.find(A).unwrap();
        let incarnation = record.planned_runtime.clone().unwrap();
        // A pre-request record still owns its full hard-limit baseline.
        record.resources.cpu_request_millis = 0;
        record.resources.memory_request_bytes = 0;
        host.save(&record).unwrap();
        drop(host);

        h.runtime.fail_delete.store(fail_teardown, Ordering::SeqCst);
        let mut host = h.host(POOL);
        host.recover().await.unwrap();
        assert!(h.runtime.calls().contains(&format!("delete {incarnation}")));
        let recovered = host.find(A).unwrap();
        assert_eq!(recovered.state, "recovery_required");
        if fail_teardown {
            assert!(recovered.runtime.is_some());
            assert_eq!(
                recovered.planned_runtime.as_deref(),
                Some(incarnation.as_str())
            );
            let info = host.get_host(false).await.unwrap();
            assert_eq!(info.resource_pool.cpu_request_millis, 1000);
            assert_eq!(info.resource_pool.memory_request_bytes, 512 << 20);
            assert!(host.create_converged(intent(B, burst(1, 1))).await.is_err());
            // Recovery can be retried without accepting new lifecycle intent.
            h.runtime.fail_delete.store(false, Ordering::SeqCst);
            host.recover().await.unwrap();
        }
        let recovered = host.find(A).unwrap();
        assert!(recovered.runtime.is_none());
        assert!(recovered.planned_runtime.is_none());
        // Teardown does not relinquish an accepted Running reservation: a
        // replacement must not race another sandbox into the same baseline.
        assert_eq!(recovered.desired_execution, DesiredExecution::Running);
        let info = host.get_host(false).await.unwrap();
        assert_eq!(info.resource_pool.cpu_request_millis, 1000);
        assert_eq!(info.resource_pool.memory_request_bytes, 512 << 20);
        assert_eq!(info.resource_pool.cpu_limit_millis, 1000);
        assert_eq!(info.resource_pool.memory_limit_bytes, 512 << 20);
        assert!(host.create_converged(intent(B, burst(1, 1))).await.is_err());
        host.reconcile(A).await.unwrap();
        assert_eq!(state(&host, A), "running");
        host.lifecycle_converged("suspend", A, "", None)
            .await
            .unwrap();
        let info = host.get_host(false).await.unwrap();
        assert_eq!(info.resource_pool.cpu_request_millis, 0);
        assert_eq!(info.resource_pool.memory_request_bytes, 0);
        host.create_converged(intent(B, burst(1000, 512 << 20)))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn legacy_balloon_requests_preserve_resident_and_selected_memory_only() {
    let mut h = Harness::new();
    let mut host = h.host(
        r#"{"firecracker":{},"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#,
    );
    let small = Spec {
        runtime: FIRECRACKER,
        ..burst(250, 64 << 20)
    };
    host.create_converged(intent(A, small.clone()))
        .await
        .unwrap();
    host.create_snapshot(A, "legacy-filesystem").await.unwrap();
    // A filesystem-origin clone can later select a memory checkpoint: ancestry
    // must not make that actual memory restore look like a cold boot.
    host.create_converged(intent(
        B,
        Spec {
            image: String::new(),
            snapshot: "legacy-filesystem".into(),
            ..small.clone()
        },
    ))
    .await
    .unwrap();
    host.lifecycle_converged("suspend-memory", B, "", None)
        .await
        .unwrap();
    host.create_snapshot(B, "legacy-memory").await.unwrap();
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap();
    let resources_a = host.find(A).unwrap().resources;
    let resources_b = host.find(B).unwrap().resources;
    host.config.firecracker.as_mut().unwrap().balloon = true;
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    host.lifecycle_converged("start", B, "", None)
        .await
        .unwrap();
    assert_eq!(host.find(A).unwrap().resources, resources_a);
    assert_eq!(host.find(B).unwrap().resources, resources_b);
    assert_eq!(
        host.get(B)
            .unwrap()
            .effective_resources
            .memory_request_bytes,
        64 << 20
    );

    let clone_id = new_uuid();
    // Explicit reservation and create both select this saved-memory generation.
    host.reserve(intent(
        &clone_id,
        Spec {
            runtime: FIRECRACKER,
            snapshot: "legacy-memory".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    host.create_converged(intent(&clone_id, Spec::default()))
        .await
        .unwrap();
    assert_eq!(host.find(&clone_id).unwrap().resources, resources_b);
    let cold_id = new_uuid();
    let error = host
        .create_converged(intent(
            &cold_id,
            Spec {
                image: String::new(),
                snapshot: "legacy-filesystem".into(),
                ..small
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert!(
        host.catalog
            .record::<SandboxRecord>("sandboxes", &cold_id)
            .unwrap()
            .is_none()
    );

    // Conversely, a memory-origin clone later suspended to filesystem must not
    // bypass the cold-boot floor using its old origin's saved memory.
    host.lifecycle_converged("suspend", &clone_id, "", None)
        .await
        .unwrap();
    let before = host.get(&clone_id).unwrap();
    let request = new_uuid();
    let error = host
        .lifecycle_converged("start", &clone_id, &request, None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    assert_eq!(host.get(&clone_id).unwrap(), before);
    assert!(host.catalog.operation(&request).unwrap().is_none());
}

#[tokio::test]
async fn memory_clones_inherit_requests_and_refuse_different_baselines() {
    let mut h = Harness::new();
    let mut host = h.host(
        r#"{"firecracker":{},"resource_pool":{"cpu_millis":1000,"memory_bytes":1073741824,"memory_overbooking":true}}"#,
    );
    host.create_converged(intent(
        A,
        Spec {
            runtime: FIRECRACKER,
            ..burst(500, 512 << 20)
        },
    ))
    .await
    .unwrap();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    host.create_snapshot(A, "warm-requests").await.unwrap();
    let clone = Spec {
        runtime: FIRECRACKER,
        snapshot: "warm-requests".into(),
        ..Default::default()
    };
    let error = host
        .reserve(intent(
            B,
            Spec {
                cpu_request_millis: 501,
                ..clone.clone()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    let error = host
        .reserve(intent(
            B,
            Spec {
                memory_request_bytes: (512 << 20) + 1,
                ..clone.clone()
            },
        ))
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    let pool = host.config.resource_pool.take();
    let error = host.reserve(intent(B, clone.clone())).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    let error = host
        .lifecycle_converged("start", A, "", None)
        .await
        .unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    host.config.resource_pool = pool;
    let copied = host.create_converged(intent(B, clone)).await.unwrap();
    assert_eq!(copied.effective_resources.cpu_request_millis, 500);
    assert_eq!(copied.effective_resources.memory_request_bytes, 512 << 20);
}

#[tokio::test]
async fn top_reports_pool_and_sandboxes_without_contacting_guests() {
    let mut h = Harness::new();
    let mut host = h.host(r#"{"resource_pool":{"cpu_millis":4000,"memory_bytes":1073741824}}"#);
    host.create_converged(intent(
        A,
        Spec {
            cpu_millis: 1000,
            memory_bytes: 512 << 20,
            ..plain()
        },
    ))
    .await
    .unwrap();
    let all = host.top("").unwrap();
    assert!(all.monotonic_ns > 0);
    let pool = all.pool.unwrap();
    assert_eq!(pool.cpu_millis, 4000);
    assert_eq!(pool.memory_bytes, 1 << 30);
    assert_eq!(pool.memory_high_bytes, ((1u64 << 30) / 10 * 9) & !4095);
    assert_eq!(all.sandboxes.len(), 1);
    assert_eq!(all.sandboxes[0].sandbox.as_option().unwrap().id, A);

    let one = host.top(A).unwrap();
    assert_eq!(one.sandboxes.len(), 1);
    assert!(host.top(B).is_err());
}
