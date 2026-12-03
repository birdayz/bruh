//! Exact Hold ownership across superseded work. Token tracking is explicitly
//! enabled only in these single-sandbox tests: the shared guest fake otherwise
//! serves many independent sandbox/incarnation transports.
use super::*;

const BOTH: &str = r#"{"firecracker":{}}"#;

#[tokio::test]
async fn successful_pause_hold_superseded_by_start_releases_only_the_durable_owned_token() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = if kind == FIRECRACKER {
            h.vm.clone()
        } else {
            h.runtime.clone()
        };
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        h.guest.track_holds();
        let incarnation = host.find(A).unwrap().runtime.unwrap().id;
        let pause = new_uuid();
        host.lifecycle("pause", A, &pause, None).await.unwrap();
        let boundary = h.guest.pause_next_hold();
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await; // Hold applied, response not returned.
        let held = h.guest.held_token().expect("fake did not apply the Hold");
        assert_eq!(held, pause);
        assert!(
            runtime.frozen().is_empty(),
            "VMM paused before Hold response"
        );
        assert!(runtime.live().contains(&incarnation));
        let start = new_uuid();
        host.lifecycle("start", A, &start, None).await.unwrap();
        boundary.release();
        assert!(
            bounded("reconciliation task", pass).await.unwrap().is_err(),
            "superseded Pause continued into VMM pause"
        );
        let superseded = host.find(A).unwrap();
        assert_eq!(superseded.desired_execution, DesiredExecution::Running);
        assert_eq!(superseded.guest_hold_token.as_deref(), Some(held.as_str()));
        assert!(!superseded.admits());
        assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
        assert!(h.guest.releases().is_empty());
        host.reconcile(A).await.unwrap();
        let after = host.find(A).unwrap();
        assert!(after.admits());
        assert_eq!(after.runtime.unwrap().id, incarnation);
        assert!(after.guest_hold_token.is_none());
        assert!(h.guest.held_token().is_none());
        assert_eq!(h.guest.releases(), [held]);
        assert_eq!(runtime.launches(), 1);
        assert!(runtime.frozen().is_empty());
        assert_eq!(
            host.catalog.operation(&pause).unwrap().unwrap().state,
            "failed"
        );
        assert_eq!(
            host.catalog.operation(&start).unwrap().unwrap().state,
            "completed"
        );
    }
}

#[tokio::test]
async fn foreign_hold_is_never_released_or_mistaken_for_proof_of_runtime_death() {
    for kind in [GVISOR, FIRECRACKER] {
        for action in ["start", "suspend"] {
            let mut h = Harness::new();
            let mut host = h.host(BOTH);
            let runtime = if kind == FIRECRACKER {
                h.vm.clone()
            } else {
                h.runtime.clone()
            };
            host.create_converged(intent(A, on(kind, plain())))
                .await
                .unwrap();
            h.guest.track_holds();
            let before = host.find(A).unwrap();
            let incarnation = before.runtime.unwrap().id;
            let foreign = new_uuid();
            h.guest.set_held_token(&foreign);
            let calls = runtime.calls();
            let storage = h.storage.calls();
            let request = new_uuid();
            host.lifecycle(action, A, &request, None).await.unwrap();
            assert!(host.reconcile(A).await.is_err());
            let after = host.find(A).unwrap();
            assert!(!after.admits());
            assert_eq!(after.runtime.unwrap().id, incarnation);
            assert!(
                after.guest_hold_token.is_none(),
                "claimed ownership of a foreign Hold"
            );
            assert_eq!(h.guest.held_token().as_deref(), Some(foreign.as_str()));
            assert!(
                h.guest.releases().is_empty(),
                "attempted to release someone else's token"
            );
            assert_eq!(
                runtime.calls(),
                calls,
                "foreign Hold caused runtime replacement/stop"
            );
            assert_eq!(
                h.storage.calls(),
                storage,
                "foreign Hold caused checkpoint fallback"
            );
            assert_eq!(
                host.catalog.operation(&request).unwrap().unwrap().state,
                "pending"
            );
        }
    }
}

#[tokio::test]
async fn resume_superseded_by_pause_preserves_held_guest_until_a_later_start() {
    for kind in [GVISOR, FIRECRACKER] {
        let mut h = Harness::new();
        let mut host = h.host(BOTH);
        let runtime = if kind == FIRECRACKER {
            h.vm.clone()
        } else {
            h.runtime.clone()
        };
        host.create_converged(intent(A, on(kind, plain())))
            .await
            .unwrap();
        h.guest.track_holds();
        host.lifecycle_converged("pause", A, "", None)
            .await
            .unwrap();
        let held = h.guest.held_token().expect("paused guest not held");
        let incarnation = host.find(A).unwrap().runtime.unwrap().id;
        let start = new_uuid();
        host.lifecycle("start", A, &start, None).await.unwrap();
        let boundary = FakeBoundary::new();
        *runtime.resume_boundary.lock().unwrap() = Some(boundary.clone());
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        boundary.entered().await; // Runtime thawed; guest is still held.
        assert!(runtime.frozen().is_empty());
        let pause = new_uuid();
        host.lifecycle("pause", A, &pause, None).await.unwrap();
        boundary.release();
        assert!(bounded("reconciliation task", pass).await.unwrap().is_err());
        assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
        assert!(
            h.guest.releases().is_empty(),
            "old resume opened the newer paused target"
        );
        host.reconcile(A).await.unwrap();
        let after = host.find(A).unwrap();
        assert_eq!(after.desired_execution, DesiredExecution::Paused);
        assert_eq!(after.state, "paused");
        assert!(!after.admits());
        assert_eq!(after.guest_hold_token.as_deref(), Some(held.as_str()));
        assert!(runtime.frozen().contains(&incarnation));
        assert!(h.guest.releases().is_empty());
        host.lifecycle_converged("start", A, "", None)
            .await
            .unwrap();
        assert!(host.find(A).unwrap().admits());
        assert_eq!(h.guest.releases(), [held]);
        assert!(h.guest.held_token().is_none());
        assert_eq!(runtime.launches(), 1);
    }
}

#[tokio::test]
async fn paused_memory_suspend_preserves_original_owned_hold_not_a_new_admission_fence() {
    let mut h = Harness::new();
    let mut host = h.host(BOTH);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    h.guest.track_holds();
    let pause = new_uuid();
    host.lifecycle_converged("pause", A, &pause, None)
        .await
        .unwrap();
    let held = h.guest.held_token().unwrap();
    assert_eq!(held, pause);
    let paused = host.find(A).unwrap();
    let old_incarnation = paused.runtime.as_ref().unwrap().id.clone();
    assert_eq!(paused.guest_hold_token.as_deref(), Some(held.as_str()));
    let holds = h.guest.holds.load(Ordering::SeqCst);
    let request = new_uuid();
    host.lifecycle("suspend-memory", A, &request, None)
        .await
        .unwrap();
    // An admission fence is independent of the guest's already-owned Pause
    // token. Exercise the valid distinct-fence shape rather than let equal
    // default values make the saved-token assertion vacuous.
    let mut accepted = host.find(A).unwrap();
    accepted.fence = Some(request.clone());
    host.save(&accepted).unwrap();
    assert_ne!(
        accepted.fence.as_deref(),
        accepted.guest_hold_token.as_deref()
    );
    host.reconcile(A).await.unwrap();
    let suspended = host.find(A).unwrap();
    assert_eq!(suspended.state, "suspended");
    let saved = host
        .generation(suspended.checkpoint.as_deref().unwrap())
        .unwrap()
        .memory
        .unwrap();
    assert_eq!(saved.hold_token, held);
    assert_eq!(
        h.guest.holds.load(Ordering::SeqCst),
        holds,
        "paused memory capture took another Hold"
    );
    assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
    assert!(
        h.vm.calls()
            .contains(&format!("save_memory {old_incarnation}"))
    );
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "completed"
    );
    host.lifecycle_converged("start", A, "", None)
        .await
        .unwrap();
    let running = host.find(A).unwrap();
    assert!(running.admits());
    let restored = running.runtime.as_ref().unwrap().id.clone();
    assert_ne!(restored, old_incarnation);
    assert!(h.vm.calls().contains(&format!("restore {restored}")));
    assert_eq!(h.guest.releases(), [held]);
    assert!(h.guest.held_token().is_none());
    assert_eq!(h.vm.writer_overlap_count(), 0);
}

#[tokio::test]
async fn paused_memory_suspend_without_durable_hold_ownership_remains_precisely_fenced() {
    let mut h = Harness::new();
    let mut host = h.host(BOTH);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    h.guest.track_holds();
    host.lifecycle_converged("pause", A, "", None)
        .await
        .unwrap();
    let held = h.guest.held_token().unwrap();
    let mut unknown = host.find(A).unwrap();
    unknown.guest_hold_token = None;
    unknown.fence = None;
    host.save(&unknown).unwrap();
    let calls = h.vm.calls();
    let storage = h.storage.calls();
    let holds = h.guest.holds.load(Ordering::SeqCst);
    let request = new_uuid();
    host.lifecycle("suspend-memory", A, &request, None)
        .await
        .unwrap();
    let error = host.reconcile(A).await.unwrap_err();
    assert_eq!(code_of(&error), Code::FailedPrecondition);
    let pending = host.find(A).unwrap();
    assert_eq!(pending.desired_execution, DesiredExecution::Suspended);
    assert!(pending.suspend_memory);
    assert_eq!(pending.ready_reason, "GuestHoldUnknown");
    assert!(!pending.admits());
    assert!(pending.checkpoint.is_none());
    assert_eq!(
        pending.runtime.as_ref().unwrap().id,
        unknown.runtime.as_ref().unwrap().id
    );
    let public = host.get(A).unwrap();
    let ready = public
        .status
        .conditions
        .iter()
        .find(|condition| condition.r#type == "Ready")
        .unwrap();
    assert_eq!(ready.reason, "GuestHoldUnknown");
    assert_eq!(
        ready.status.as_known(),
        Some(pb::ConditionStatus::CONDITION_STATUS_FALSE)
    );
    assert_eq!(
        host.catalog.operation(&request).unwrap().unwrap().state,
        "pending"
    );
    assert_eq!(
        h.vm.calls(),
        calls,
        "unknown ownership saved, resumed, or destroyed runtime memory"
    );
    assert_eq!(
        h.storage.calls(),
        storage,
        "unknown ownership captured a checkpoint"
    );
    assert_eq!(h.guest.holds.load(Ordering::SeqCst), holds);
    assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
    assert!(h.guest.releases().is_empty());
}

#[tokio::test]
async fn superseded_warm_restore_retains_saved_hold_identity_for_the_latest_start() {
    let mut h = Harness::new();
    let mut host = h.host(BOTH);
    host.create_converged(intent(A, on(FIRECRACKER, plain())))
        .await
        .unwrap();
    h.guest.track_holds();
    host.lifecycle_converged("suspend-memory", A, "", None)
        .await
        .unwrap();
    let held = h.guest.held_token().expect("saved guest not held");
    let suspended = host.find(A).unwrap();
    let saved = host
        .generation(suspended.checkpoint.as_deref().unwrap())
        .unwrap()
        .memory
        .unwrap();
    assert_eq!(saved.hold_token, held);
    let first = new_uuid();
    host.lifecycle("start", A, &first, None).await.unwrap();
    let boundary = FakeBoundary::new();
    *h.vm.launch_boundary.lock().unwrap() = Some(boundary.clone());
    let mut worker = host.fork().unwrap();
    let pass = tokio::spawn(async move { worker.reconcile(A).await });
    boundary.entered().await;
    let latest = new_uuid();
    host.lifecycle("start", A, &latest, None).await.unwrap();
    boundary.release();
    assert!(bounded("reconciliation task", pass).await.unwrap().is_err());
    let restored = host.find(A).unwrap();
    let incarnation = restored.runtime.as_ref().unwrap().id.clone();
    assert_eq!(restored.guest_hold_token.as_deref(), Some(held.as_str()));
    assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
    assert!(
        h.guest.releases().is_empty(),
        "stale restore released before the newest command verified it"
    );
    host.reconcile(A).await.unwrap();
    let after = host.find(A).unwrap();
    assert!(after.admits());
    assert_eq!(after.runtime.unwrap().id, incarnation);
    assert_eq!(h.guest.releases(), [held]);
    assert!(h.guest.held_token().is_none());
    assert_eq!(h.vm.live().len(), 1);
    assert_eq!(
        h.vm.launches(),
        2,
        "a superseded restore launched a second replacement"
    );
    assert_eq!(
        host.catalog.operation(&first).unwrap().unwrap().state,
        "failed"
    );
    assert_eq!(
        host.catalog.operation(&latest).unwrap().unwrap().state,
        "completed"
    );
}
