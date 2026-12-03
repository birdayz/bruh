//! Public guest diagnostics and post-Hold readiness must depend on actual
//! classification/release probes, not merely on a generic failed operation.
use super::*;

const BOTH: &str = r#"{"firecracker":{}}"#;

#[tokio::test]
async fn pause_and_suspend_distinguish_busy_foreign_hold_transport_and_failed_classification() {
    for kind in [GVISOR, FIRECRACKER] {
        for action in ["pause", "suspend"] {
            for scenario in [
                "active-calls",
                "foreign-holder",
                "hold-transport",
                "classification-failed",
            ] {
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
                let before = host.find(A).unwrap();
                let incarnation = before.runtime.unwrap().id;
                let working = before.working.unwrap();
                h.storage.write_marker(&working, "diagnostic", scenario);
                let (reason, message) = match scenario {
                    "active-calls" => {
                        h.guest.busy.store(true, Ordering::SeqCst);
                        ("GuestBusy", "guest calls are active")
                    }
                    "foreign-holder" => {
                        h.guest.track_holds();
                        h.guest.set_held_token(&new_uuid());
                        ("GuestBusy", "held by another operation")
                    }
                    "hold-transport" => {
                        h.guest.hold_unavailable.store(true, Ordering::SeqCst);
                        ("GuestUnresponsive", "fake Hold transport failed")
                    }
                    "classification-failed" => {
                        h.guest.unresponsive.store(true, Ordering::SeqCst);
                        ("GuestUnresponsive", "guest state is unknown")
                    }
                    _ => unreachable!(),
                };
                let probes = h.guest.probes.load(Ordering::SeqCst);
                let calls = runtime.calls();
                let storage = h.storage.calls();
                let request = new_uuid();
                host.lifecycle(action, A, &request, None).await.unwrap();
                let error = host.reconcile(A).await.unwrap_err();
                assert!(
                    format!("{error:#}").contains(message),
                    "{action}/{scenario}: {error:#}"
                );
                assert!(
                    h.guest.probes.load(Ordering::SeqCst) > probes,
                    "ambiguous Hold error was classified without GetGuest: {action}/{scenario}"
                );
                let after = host.find(A).unwrap();
                assert_eq!(after.ready_reason, reason, "{action}/{scenario}");
                assert!(!after.admits());
                assert_eq!(after.runtime.as_ref().unwrap().id, incarnation);
                assert_eq!(after.working.as_ref().unwrap().uuid, working.uuid);
                let public = host.get(A).unwrap();
                let ready = public
                    .status
                    .conditions
                    .iter()
                    .find(|c| c.r#type == "Ready")
                    .unwrap();
                assert_eq!(ready.reason, reason, "{action}/{scenario}");
                assert!(ready.message.contains(message), "{ready:?}");
                assert_eq!(
                    ready.status.as_known(),
                    Some(pb::ConditionStatus::CONDITION_STATUS_FALSE)
                );
                assert_eq!(
                    host.catalog.operation(&request).unwrap().unwrap().state,
                    "pending"
                );
                assert_eq!(
                    runtime.calls(),
                    calls,
                    "classification destroyed a possibly live runtime"
                );
                assert_eq!(h.storage.calls(), storage);
                assert_eq!(
                    h.storage.marker(&working, "diagnostic").as_deref(),
                    Some(scenario)
                );
                assert!(
                    h.guest.releases().is_empty(),
                    "classification released an unowned Hold"
                );
            }
        }
    }
}

#[tokio::test]
async fn owned_release_failure_and_failed_fresh_probe_never_publish_ready() {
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
        let held = h.guest.held_token().unwrap();
        let request = new_uuid();
        host.lifecycle("start", A, &request, None).await.unwrap();
        h.guest.fail_release.store(true, Ordering::SeqCst);
        assert!(host.reconcile(A).await.is_err());
        assert_eq!(h.guest.held_token().as_deref(), Some(held.as_str()));
        assert!(!host.find(A).unwrap().admits());
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "pending"
        );
        h.guest.fail_release.store(false, Ordering::SeqCst);
        let release = h.guest.pause_next_release();
        let mut worker = host.fork().unwrap();
        let pass = tokio::spawn(async move { worker.reconcile(A).await });
        release.entered().await; // Exact release succeeded, response still held.
        assert!(h.guest.held_token().is_none());
        assert!(!host.find(A).unwrap().admits());
        let verify = h.guest.pause_next_probe();
        release.release();
        verify.entered().await; // A NEW unheld readiness probe is now in flight.
        let pending = host.find(A).unwrap();
        assert!(!pending.admits());
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "pending"
        );
        h.guest.unresponsive.store(true, Ordering::SeqCst);
        verify.release();
        assert!(
            bounded("post-release readiness failure", pass)
                .await
                .unwrap()
                .is_err()
        );
        assert!(!host.find(A).unwrap().admits());
        let public = host.get(A).unwrap();
        let ready = public
            .status
            .conditions
            .iter()
            .find(|c| c.r#type == "Ready")
            .unwrap();
        assert_ne!(
            ready.status.as_known(),
            Some(pb::ConditionStatus::CONDITION_STATUS_TRUE)
        );
        assert_eq!(
            host.catalog.operation(&request).unwrap().unwrap().state,
            "pending"
        );
        h.guest.unresponsive.store(false, Ordering::SeqCst);
        host.reconcile(A).await.unwrap();
        assert!(host.find(A).unwrap().admits());
        assert_eq!(h.guest.releases(), [held.clone(), held]);
        assert!(h.guest.held_token().is_none());
        assert_eq!(runtime.launches(), 1);
        assert_eq!(runtime.writer_overlap_count(), 0);
    }
}
