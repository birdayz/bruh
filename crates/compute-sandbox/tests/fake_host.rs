//! The provider against an in-memory host serving the real generated services
//! over HTTP/2 on a pipe. Offline: no socket, root, runtime or registry.
#![allow(refining_impl_trait)]
use bruh_compute::{MutationContext, Provider};
use bruh_compute_sandbox::{PROVIDER_LABEL, SandboxHost, testing::*};
use bruh_core::computer::ExecRequest;
use bruh_sandbox_api::pb;
use serde_json::json;
use std::{path::Path, sync::atomic::Ordering, time::Duration};

#[tokio::test]
async fn prepare_freezes_the_pinned_reservation_and_create_uses_only_its_id() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    // Unprepared configurations never provision implicitly.
    assert!(host.create(ID).await.is_err());
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert_eq!(frozen.image, pinned());
    assert_eq!(frozen.host_id.as_deref(), Some(HOST));
    {
        let state = fake.state.lock().unwrap();
        let spec = state.reserved_spec.as_ref().unwrap();
        assert_eq!(spec.image, "example.invalid/bruh:dev");
        assert_eq!(spec.network, pb::NetworkMode::NETWORK_MODE_NONE);
        assert_eq!(state.sandboxes[ID].labels[PROVIDER_LABEL], "test");
        assert_eq!(state.sandboxes[ID].name, "dev");
    }
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    let instance = host.create(ID).await.unwrap();
    assert_eq!(
        (instance.id.as_str(), instance.state.as_str()),
        (ID, "running")
    );
    assert_eq!(instance.filesystem["base_image"], pinned());
    let create = fake.state.lock().unwrap().create_requests[0].clone();
    assert_eq!(create.sandbox_id, ID);
    assert!(create.spec.is_unset() && create.labels.is_empty() && create.name.is_empty());

    let listed = host.list().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(host.inspect(OP).await.unwrap().is_none());
    let lifecycle = host.inspect_lifecycle(ID).await.unwrap().unwrap();
    assert_eq!(lifecycle["execution"], "running");
    assert_eq!(lifecycle["revision"], 2);

    host.delete(ID).await.unwrap();
    host.delete(ID).await.unwrap(); // not_found is already deleted
    assert!(host.inspect(ID).await.unwrap().is_none());
}

#[tokio::test]
async fn prepare_requires_a_name_and_never_adopts_or_renames_a_taken_name() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("provider".into(), requested(), channel(fake.clone())).unwrap();
    assert!(
        host.prepare(ID, "")
            .await
            .unwrap_err()
            .to_string()
            .contains("name is required")
    );
    assert!(fake.state.lock().unwrap().host_checks.is_empty());
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert_eq!(host.prepare(ID, "dev").await.unwrap(), frozen);
    assert!(host.prepare(ID, "renamed").await.is_err());
    assert!(host.prepare(OP, "dev").await.is_err());
    assert_eq!(fake.state.lock().unwrap().sandboxes.len(), 1);
    assert_eq!(fake.state.lock().unwrap().sandboxes[ID].name, "dev");
    // A name omitted by an old or faulty host must not be silently accepted.
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .name
        .clear();
    assert!(host.prepare(ID, "dev").await.is_err());
    // Existing saved reservations still provision by UUID without renaming.
    let saved =
        SandboxHost::with_channel("provider".into(), frozen, channel(fake.clone())).unwrap();
    saved.create(ID).await.unwrap();
    assert!(fake.state.lock().unwrap().sandboxes[ID].name.is_empty());
}

#[tokio::test]
async fn runtime_selection_is_offered_reserved_frozen_and_observed() {
    use bruh_compute_sandbox::Runtime;
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![
        pb::Runtime::RUNTIME_GVISOR,
        pb::Runtime::RUNTIME_FIRECRACKER,
    ];
    let mut config = requested();
    config.runtime = Runtime::Firecracker;
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    assert_eq!(
        host.offered_runtimes().await.unwrap(),
        ["gvisor", "firecracker"]
    );
    assert_eq!(fake.state.lock().unwrap().host_checks, [false]);
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert_eq!(frozen.runtime, Runtime::Firecracker);
    assert_eq!(
        serde_json::to_value(&frozen).unwrap()["runtime"],
        "firecracker"
    );
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .reserved_spec
            .as_ref()
            .unwrap()
            .runtime,
        pb::Runtime::RUNTIME_FIRECRACKER
    );
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    let instance = host.create(ID).await.unwrap();
    assert_eq!(instance.filesystem["runtime"], "firecracker");
    assert_eq!(
        host.inspect_lifecycle(ID).await.unwrap().unwrap()["runtime"],
        "firecracker"
    );
    let snapshot = host.snapshot(ID, "base").await.unwrap();
    assert_eq!(
        host.inspect_snapshot(&snapshot.id).await.unwrap().unwrap()["runtime"],
        "firecracker"
    );
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .runtime = pb::Runtime::RUNTIME_GVISOR.into();
    let error = host.create(ID).await.unwrap_err();
    assert!(format!("{error:#}").contains("runtime"));
    assert_eq!(
        fake.state.lock().unwrap().create_requests.len(),
        1,
        "mismatch refused before provisioning"
    );
}

#[tokio::test]
async fn unavailable_or_missing_runtime_offers_never_fall_back_or_reserve() {
    use bruh_compute_sandbox::Runtime;
    for (selected, offered) in [
        (Runtime::Firecracker, vec![pb::Runtime::RUNTIME_GVISOR]),
        (Runtime::Gvisor, vec![pb::Runtime::RUNTIME_FIRECRACKER]),
        (Runtime::Gvisor, vec![]),
    ] {
        let fake = fake();
        fake.state.lock().unwrap().runtimes = offered;
        let mut config = requested();
        config.runtime = selected;
        let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
        let error = host.prepare(ID, "dev").await.unwrap_err();
        assert!(format!("{error:#}").contains("no fallback"), "{error:#}");
        assert!(fake.state.lock().unwrap().sandboxes.is_empty());
        assert!(host.check().await.is_err());
    }
}

#[tokio::test]
async fn existing_reservation_cannot_silently_change_the_requested_runtime() {
    use bruh_compute_sandbox::Runtime;
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![
        pb::Runtime::RUNTIME_GVISOR,
        pb::Runtime::RUNTIME_FIRECRACKER,
    ];
    let first =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    first.prepare(ID, "dev").await.unwrap();
    let mut changed = requested();
    changed.runtime = Runtime::Firecracker;
    let changed = SandboxHost::with_channel("test".into(), changed, channel(fake.clone())).unwrap();
    let error = changed.prepare(ID, "dev").await.unwrap_err();
    assert!(
        format!("{error:#}").contains("host reserved runtime gvisor"),
        "{error:#}"
    );
}

#[tokio::test]
async fn unspecified_runtime_cannot_honor_an_explicit_gvisor_reservation() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .runtime = pb::Runtime::RUNTIME_UNSPECIFIED.into();
    assert!(host.prepare(ID, "dev").await.is_err());
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    assert!(host.create(ID).await.is_err());
    assert!(fake.state.lock().unwrap().create_requests.is_empty());
}

#[test]
fn disk_size_requires_firecracker_and_bounded_block_alignment() {
    let mut config = requested();
    config.disk_bytes = Some(128 * 1024 * 1024 * 1024);
    assert!(
        config
            .validate()
            .unwrap_err()
            .to_string()
            .contains("firecracker")
    );
    config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    config.validate().unwrap();
    for disk in [
        0,
        1024 * 1024 * 1024 - 4096,
        1024 * 1024 * 1024 + 1,
        i64::MAX as u64 + 1,
    ] {
        config.disk_bytes = Some(disk);
        assert!(config.validate().is_err(), "{disk}");
    }
    config.disk_bytes = Some((i64::MAX as u64 / 4096) * 4096);
    config.validate().unwrap();
}

#[tokio::test]
async fn disk_sizes_are_passively_gated_frozen_and_never_promote_observed_defaults() {
    for explicit in [None, Some(128 * 1024 * 1024 * 1024)] {
        let fake = fake();
        {
            let mut state = fake.state.lock().unwrap();
            state.runtimes = vec![pb::Runtime::RUNTIME_FIRECRACKER];
            state.disk_size = true;
        }
        let mut config = requested();
        config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
        config.disk_bytes = explicit;
        let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
        assert!(host.offers().await.unwrap().disk_size);
        assert_eq!(fake.state.lock().unwrap().host_checks, [false]);
        let frozen = host.prepare(ID, "dev").await.unwrap();
        let disk = explicit.unwrap_or(64 * 1024 * 1024 * 1024);
        assert_eq!(frozen.disk_bytes, explicit);
        assert_eq!(frozen.effective_resources.unwrap().disk_bytes, Some(disk));
        assert_eq!(
            serde_json::from_value::<bruh_compute_sandbox::Config>(
                serde_json::to_value(&frozen).unwrap()
            )
            .unwrap(),
            frozen
        );
        assert_eq!(
            fake.state
                .lock()
                .unwrap()
                .reserved_spec
                .as_ref()
                .unwrap()
                .resources
                .disk_bytes,
            explicit.unwrap_or(0)
        );
        let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
        assert_eq!(
            host.create(ID).await.unwrap().filesystem["effective_resources"]["disk_bytes"],
            disk
        );
        assert!(
            fake.state.lock().unwrap().create_requests[0]
                .spec
                .is_unset()
        );
        fake.state.lock().unwrap().disk_size = false;
        assert!(host.inspect(ID).await.unwrap().is_some());
        if explicit.is_some() {
            assert!(
                host.create(ID)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("disk_size")
            );
        } else {
            host.create(ID).await.unwrap();
        }
        host.delete(ID).await.unwrap();
    }
}

#[tokio::test]
async fn explicit_disk_refuses_unsupported_hosts_and_missing_or_changed_metadata() {
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![pb::Runtime::RUNTIME_FIRECRACKER];
    let mut config = requested();
    config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    config.disk_bytes = Some(128 * 1024 * 1024 * 1024);
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    assert!(
        host.prepare(ID, "dev")
            .await
            .unwrap_err()
            .to_string()
            .contains("disk_size")
    );
    assert!(fake.state.lock().unwrap().sandboxes.is_empty());
    fake.state.lock().unwrap().disk_size = true;
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let prepared = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    for disk in [0, 1, 64 * 1024 * 1024 * 1024] {
        fake.state
            .lock()
            .unwrap()
            .sandboxes
            .get_mut(ID)
            .unwrap()
            .effective_resources
            .get_or_insert_default()
            .disk_bytes = disk;
        assert!(host.prepare(ID, "dev").await.is_err(), "{disk}");
        assert!(prepared.create(ID).await.is_err(), "{disk}");
    }
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .effective_resources = buffa::MessageField::none();
    assert!(host.prepare(ID, "dev").await.is_err());
    assert!(fake.state.lock().unwrap().create_requests.is_empty());
}

#[tokio::test]
async fn inherited_legacy_disk_capacity_is_observed_exactly_without_new_request_alignment() {
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![pb::Runtime::RUNTIME_FIRECRACKER];
    let mut config = requested();
    config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    host.prepare(ID, "dev").await.unwrap();
    let legacy_disk = 64 * 1024 * 1024 * 1024 + 512;
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .effective_resources
        .get_or_insert_default()
        .disk_bytes = legacy_disk;
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert_eq!(
        frozen.effective_resources.unwrap().disk_bytes,
        Some(legacy_disk)
    );
    assert!(
        frozen.disk_bytes.is_none(),
        "observation must not become aligned creation intent"
    );
    frozen.validate().unwrap();
    let saved = serde_json::to_value(&frozen).unwrap();
    assert_eq!(saved["effective_resources"]["disk_bytes"], legacy_disk);
    assert_eq!(
        serde_json::from_value::<bruh_compute_sandbox::Config>(saved).unwrap(),
        frozen
    );
    let prepared =
        SandboxHost::with_channel("test".into(), frozen.clone(), channel(fake.clone())).unwrap();
    assert_eq!(
        prepared.create(ID).await.unwrap().filesystem["effective_resources"]["disk_bytes"],
        legacy_disk
    );
    assert!(
        fake.state.lock().unwrap().create_requests[0]
            .spec
            .is_unset()
    );
    let mut explicit = frozen;
    explicit.disk_bytes = Some(legacy_disk);
    assert!(
        explicit
            .validate()
            .unwrap_err()
            .to_string()
            .contains("multiple of 4096")
    );
    for invalid in [1024 * 1024 * 1024 - 1, i64::MAX as u64 + 1] {
        fake.state
            .lock()
            .unwrap()
            .sandboxes
            .get_mut(ID)
            .unwrap()
            .effective_resources
            .get_or_insert_default()
            .disk_bytes = invalid;
        assert!(
            host.prepare(ID, "dev").await.is_err(),
            "invalid observed capacity {invalid}"
        );
    }
}

#[tokio::test]
async fn reservations_saved_before_disk_reporting_survive_a_host_upgrade() {
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![pb::Runtime::RUNTIME_FIRECRACKER];
    let mut config = requested();
    config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert!(frozen.effective_resources.unwrap().disk_bytes.is_none());
    SandboxHost::with_channel("test".into(), frozen.clone(), channel(fake.clone()))
        .unwrap()
        .create(ID)
        .await
        .unwrap();
    // The host is upgraded and now reports the existing disk's capacity.
    let legacy_disk = 32 * 1024 * 1024 * 1024;
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .effective_resources
        .get_or_insert_default()
        .disk_bytes = legacy_disk;
    let saved =
        SandboxHost::with_channel("test".into(), frozen.clone(), channel(fake.clone())).unwrap();
    let observed = saved.inspect_lifecycle(ID).await.unwrap().unwrap();
    assert_eq!(observed["effective_resources"]["disk_bytes"], legacy_disk);
    assert_eq!(
        saved
            .prepare(ID, "dev")
            .await
            .unwrap()
            .effective_resources
            .unwrap()
            .disk_bytes,
        Some(legacy_disk)
    );
    // A recorded capacity still has to match.
    let mut recorded = frozen;
    recorded.effective_resources.as_mut().unwrap().disk_bytes = Some(64 * 1024 * 1024 * 1024);
    let recorded = SandboxHost::with_channel("test".into(), recorded, channel(fake)).unwrap();
    assert!(
        recorded
            .inspect_lifecycle(ID)
            .await
            .unwrap_err()
            .to_string()
            .contains("conflict with the saved reservation")
    );
}

#[tokio::test]
async fn old_host_disk_metadata_stays_unknown_without_inventing_a_default() {
    let fake = fake();
    fake.state.lock().unwrap().runtimes = vec![pb::Runtime::RUNTIME_FIRECRACKER];
    let mut config = requested();
    config.runtime = bruh_compute_sandbox::Runtime::Firecracker;
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert!(frozen.disk_bytes.is_none());
    assert!(frozen.effective_resources.unwrap().disk_bytes.is_none());
    assert!(
        serde_json::to_value(&frozen).unwrap()["effective_resources"]
            .get("disk_bytes")
            .is_none()
    );
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake)).unwrap();
    host.create(ID).await.unwrap();
}

#[tokio::test]
async fn resource_requests_are_passively_gated_frozen_and_observed() {
    let fake = fake();
    fake.state.lock().unwrap().resource_requests = true;
    let mut config = requested();
    config.cpu_millis = Some(4000);
    config.memory_bytes = Some(4 * 1024 * 1024 * 1024);
    config.cpu_request_millis = Some(500);
    config.memory_request_bytes = Some(512 * 1024 * 1024);
    let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
    let offers = host.offers().await.unwrap();
    assert!(offers.resource_requests);
    assert_eq!(offers.resource_pool.unwrap()["cpu_millis"], 4000);
    assert_eq!(fake.state.lock().unwrap().host_checks, [false]);
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let effective = frozen.effective_resources.unwrap();
    assert_eq!(
        (effective.cpu_millis, effective.cpu_request_millis),
        (4000, 500)
    );
    assert_eq!(effective.memory_request_bytes, 512 * 1024 * 1024);
    assert_eq!(
        serde_json::from_value::<bruh_compute_sandbox::Config>(
            serde_json::to_value(&frozen).unwrap()
        )
        .unwrap(),
        frozen
    );
    let spec = fake.state.lock().unwrap().reserved_spec.clone().unwrap();
    assert_eq!(spec.resources.cpu_request_millis, 500);
    assert_eq!(spec.resources.memory_request_bytes, 512 * 1024 * 1024);
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    let instance = host.create(ID).await.unwrap();
    assert_eq!(
        instance.filesystem["effective_resources"]["cpu_request_millis"],
        500
    );
    assert_eq!(
        host.inspect_lifecycle(ID).await.unwrap().unwrap()["effective_resources"]["cpu_millis"],
        4000
    );
    fake.state.lock().unwrap().resource_requests = false;
    assert!(
        host.inspect(ID).await.unwrap().is_some(),
        "pool retirement must not block passive inspection"
    );
    assert!(
        host.create(ID)
            .await
            .unwrap_err()
            .to_string()
            .contains("resource_requests")
    );
    assert_eq!(fake.state.lock().unwrap().create_requests.len(), 1);
    host.delete(ID).await.unwrap(); // Capability retirement must not strand deletion.
}

#[tokio::test]
async fn explicit_resource_requests_refuse_unsupported_hosts_before_reservation() {
    for (cpu, memory) in [(Some(500), None), (None, Some(256 * 1024 * 1024))] {
        let fake = fake();
        let mut config = requested();
        config.cpu_request_millis = cpu;
        config.memory_request_bytes = memory;
        let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
        assert!(
            host.prepare(ID, "dev")
                .await
                .unwrap_err()
                .to_string()
                .contains("resource_requests")
        );
        assert!(fake.state.lock().unwrap().sandboxes.is_empty());
        assert_eq!(fake.state.lock().unwrap().host_checks, [false]);
    }
}

#[tokio::test]
async fn effective_resource_metadata_must_be_complete_bounded_and_match_explicit_intent() {
    for mutation in 0..5 {
        let fake = fake();
        fake.state.lock().unwrap().resource_requests = true;
        let mut config = requested();
        config.cpu_millis = Some(4000);
        config.cpu_request_millis = Some(500);
        let host = SandboxHost::with_channel("test".into(), config, channel(fake.clone())).unwrap();
        host.prepare(ID, "dev").await.unwrap();
        {
            let mut state = fake.state.lock().unwrap();
            let sandbox = state.sandboxes.get_mut(ID).unwrap();
            match mutation {
                0 => sandbox.effective_resources = buffa::MessageField::none(),
                1 => {
                    sandbox
                        .effective_resources
                        .get_or_insert_default()
                        .cpu_request_millis = 0
                }
                2 => {
                    sandbox
                        .effective_resources
                        .get_or_insert_default()
                        .cpu_request_millis = 4001
                }
                3 => {
                    sandbox
                        .effective_resources
                        .get_or_insert_default()
                        .cpu_request_millis = 1000
                }
                4 => {
                    sandbox
                        .effective_resources
                        .get_or_insert_default()
                        .cpu_millis = 2000
                }
                _ => unreachable!(),
            }
        }
        assert!(
            host.prepare(ID, "dev").await.is_err(),
            "mutation {mutation}"
        );
    }
}

#[tokio::test]
async fn implicit_requests_keep_their_intent_and_legacy_effective_metadata_stays_unknown() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let effective = frozen.effective_resources.unwrap();
    assert_eq!(effective.cpu_request_millis, effective.cpu_millis);
    assert_eq!(effective.memory_request_bytes, effective.memory_bytes);
    assert!(frozen.cpu_request_millis.is_none());
    assert!(frozen.memory_request_bytes.is_none());
    let prepared = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    prepared.create(ID).await.unwrap(); // No pool required for omitted baseline intent.
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .effective_resources = buffa::MessageField::none();
    let legacy = host.prepare(ID, "dev").await.unwrap();
    assert!(legacy.effective_resources.is_none());
    assert!(host.inspect(ID).await.unwrap().unwrap().filesystem["effective_resources"].is_null());
}

#[tokio::test]
async fn a_saved_record_never_acts_on_another_host() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    fake.state.lock().unwrap().host_id = "00000000-0000-4000-8000-0000000000bb".into();
    let context = MutationContext {
        operation_id: OP.into(),
        expected_revision: Some(1),
    };
    assert!(host.create(ID).await.is_err());
    assert!(host.pause(ID, &context).await.is_err());
    assert!(host.delete(ID).await.is_err());
    // Observations carrying another host's identity are refused too.
    let other = fake.state.lock().unwrap().host_id.clone();
    fake.state
        .lock()
        .unwrap()
        .sandboxes
        .get_mut(ID)
        .unwrap()
        .host_id = other;
    assert!(host.inspect(ID).await.is_err());
    assert!(host.list().await.is_err());
    let state = fake.state.lock().unwrap();
    assert!(state.create_requests.is_empty() && state.operations.is_empty());
    assert!(state.sandboxes.contains_key(ID));
}

#[tokio::test]
async fn lifecycle_mutations_report_recorded_dispositions_as_data() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    host.create(ID).await.unwrap();
    // An explicit stale-revision refusal remains an error, even when the host
    // records it. Lookup separately exposes that historical failed disposition.
    let stale = MutationContext {
        operation_id: OP.into(),
        expected_revision: Some(1),
    };
    let error = host.pause(ID, &stale).await.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<connectrpc::ConnectError>()
            .unwrap()
            .code,
        connectrpc::ErrorCode::Aborted
    );
    let failed = host.operation(OP).await.unwrap().unwrap();
    assert_eq!((failed.id.as_str(), failed.state.as_str()), (OP, "failed"));
    assert!(failed.error.unwrap().starts_with("aborted: "));
    let other = "00000000-0000-4000-8000-000000000003";
    let paused = host
        .pause(
            ID,
            &MutationContext {
                operation_id: other.into(),
                expected_revision: Some(2),
            },
        )
        .await
        .unwrap();
    assert_eq!(paused.state, "converged");
    assert_eq!(paused.result.as_ref().unwrap()["execution"], "paused");
    let lookup = host.operation(other).await.unwrap().unwrap();
    assert_eq!(lookup.result.unwrap()["revision"], 3);
    assert!(
        host.operation("00000000-0000-4000-8000-000000000009")
            .await
            .unwrap()
            .is_none()
    );
    // Unrecorded errors stay errors; the CLI then looks the ID up itself.
    let error = host
        .start(
            ID,
            &MutationContext {
                operation_id: "00000000-0000-4000-8000-000000000004".into(),
                expected_revision: Some(3),
            },
        )
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("guest has not drained"));
    // A recorded failure of another action under the same ID is not this one's.
    assert!(host.start(ID, &stale).await.is_err());
    // Connecting requires a running sandbox.
    assert!(host.connect(ID).await.is_err());
}

#[tokio::test]
async fn computer_calls_go_through_the_routed_guest_proxy() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    host.create(ID).await.unwrap();
    let computer = host.connect(ID).await.unwrap();
    let exec = |command: &str| ExecRequest {
        command: command.into(),
        cwd: "/workspace".into(),
        timeout: Duration::from_secs(5),
    };
    let out = computer.exec(exec("mixed")).await.unwrap();
    assert_eq!(out.output, b"one two three");
    assert_eq!((out.exit_code, out.truncated), (3, false));
    let big = computer.exec(exec("big")).await.unwrap();
    assert_eq!(big.output.len(), 60_000);
    assert!(big.truncated);
    let Err(error) = computer.exec(exec("slow")).await else {
        panic!("a timed-out command succeeded")
    };
    assert!(format!("{error:#}").contains("timed out"));
    // Dropping the call cancels it at the server.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), computer.exec(exec("hang")))
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fake.cancelled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("dropped exec was not cancelled");

    let payload: Vec<u8> = (0..600_000u32).map(|n| n as u8).collect();
    computer
        .write(Path::new("/workspace/f"), &payload)
        .await
        .unwrap();
    assert_eq!(
        computer.read(Path::new("/workspace/f")).await.unwrap(),
        payload
    );
    computer
        .write(Path::new("/workspace/empty"), b"")
        .await
        .unwrap();
    assert_eq!(
        computer.read(Path::new("/workspace/empty")).await.unwrap(),
        b""
    );
    assert!(
        computer
            .read(Path::new("/workspace/missing"))
            .await
            .is_err()
    );
    assert!(computer.read(Path::new("relative")).await.is_err());
    computer
        .create_dir_all(Path::new("/workspace/a/b"))
        .await
        .unwrap();
    let state = fake.state.lock().unwrap();
    assert_eq!(state.directories, [("/workspace/a/b".to_owned(), true)]);
    assert!(!state.guest_headers.is_empty());
    assert!(
        state.guest_headers.iter().all(|h| h == ID),
        "{:?}",
        state.guest_headers
    );
}

#[tokio::test]
async fn network_full_is_reserved_frozen_and_checked_against_the_host() {
    let fake = fake();
    let mut full = requested();
    full.network = bruh_compute_sandbox::Network::Full;
    let host =
        SandboxHost::with_channel("test".into(), full.clone(), channel(fake.clone())).unwrap();
    // This host does not offer it: provider checks refuse to save the template.
    let error = host.check().await.unwrap_err();
    assert!(format!("{error:#}").contains("network full"));
    let plain =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    assert_eq!(
        plain.check().await.unwrap()["capabilities"]["network_modes"],
        json!(["none"])
    );

    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert_eq!(frozen.network, bruh_compute_sandbox::Network::Full);
    assert_eq!(
        fake.state
            .lock()
            .unwrap()
            .reserved_spec
            .as_ref()
            .unwrap()
            .network,
        pb::NetworkMode::NETWORK_MODE_FULL
    );
    // A retry asking for another network never saves one the reservation lacks.
    assert!(plain.prepare(ID, "dev").await.is_err());
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    assert_eq!(host.create(ID).await.unwrap().filesystem["network"], "full");
}

#[tokio::test]
async fn docker_is_reserved_frozen_and_checked_against_the_host() {
    let fake = fake();
    fake.state.lock().unwrap().full = true;
    let mut docker = requested();
    docker.network = bruh_compute_sandbox::Network::Full;
    docker.docker = true;
    docker.docker_storage_bytes = Some(4 << 30);
    let host =
        SandboxHost::with_channel("test".into(), docker.clone(), channel(fake.clone())).unwrap();
    let error = host.check().await.unwrap_err();
    assert!(format!("{error:#}").contains("Docker"), "{error:#}");
    fake.state.lock().unwrap().docker = true;
    let check = host.check().await.unwrap();
    assert_eq!(check["capabilities"]["docker"], true);
    assert_eq!(check["capabilities"]["live_snapshots"], true);

    let frozen = host.prepare(ID, "dev").await.unwrap();
    assert!(frozen.docker);
    assert_eq!(frozen.docker_storage_bytes, Some(4 << 30));
    {
        let state = fake.state.lock().unwrap();
        let spec = state.reserved_spec.as_ref().unwrap();
        assert!(spec.docker.enabled);
        assert_eq!(spec.docker.storage_bytes, 4 << 30);
    }
    // A retry asking for other engine settings never saves them.
    let mut plain = docker.clone();
    plain.docker = false;
    plain.docker_storage_bytes = None;
    let plain = SandboxHost::with_channel("test".into(), plain, channel(fake.clone())).unwrap();
    assert!(plain.prepare(ID, "dev").await.is_err());
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    assert_eq!(host.create(ID).await.unwrap().filesystem["docker"], true);
    // Live snapshots: an active computer stays connected through capture.
    assert!(host.capabilities().snapshot_connected);
}

#[tokio::test]
async fn running_sandboxes_are_snapshotted_live_and_snapshots_map_back() {
    let fake = fake();
    let host = running(&fake, requested()).await;
    // Connected and running: the capture needs no suspend or disconnect.
    let computer = host.connect(ID).await.unwrap();
    let snapshot = host.snapshot(ID, "live-base").await.unwrap();
    assert_eq!(
        (snapshot.name.as_str(), snapshot.source_request_id.as_str()),
        ("live-base", ID)
    );
    assert_eq!(
        host.snapshot(ID, "live-base").await.unwrap(),
        snapshot,
        "repeat returns the original"
    );
    assert_eq!(host.inspect(ID).await.unwrap().unwrap().state, "running");
    let error = host
        .snapshot("00000000-0000-4000-8000-000000000009", "x")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("not_found"), "{error:#}");
    assert_eq!(
        host.list_snapshots().await.unwrap(),
        std::slice::from_ref(&snapshot)
    );
    let inspected = host.inspect_snapshot(&snapshot.id).await.unwrap().unwrap();
    assert_eq!(inspected["snapshot"]["id"], snapshot.id);
    assert_eq!(inspected["residency"], "local");
    assert!(
        inspected["generation"]
            .as_str()
            .is_some_and(|g| !g.is_empty())
    );
    // A referenced snapshot is kept; an unreferenced one goes, idempotently.
    fake.state
        .lock()
        .unwrap()
        .snapshots
        .get_mut(&snapshot.id)
        .unwrap()
        .referenced_by = vec![ID.into()];
    assert!(host.delete_snapshot(&snapshot.id).await.is_err());
    fake.state
        .lock()
        .unwrap()
        .snapshots
        .get_mut(&snapshot.id)
        .unwrap()
        .referenced_by
        .clear();
    host.delete_snapshot(&snapshot.id).await.unwrap();
    host.delete_snapshot(&snapshot.id).await.unwrap();
    assert!(host.inspect_snapshot(&snapshot.id).await.unwrap().is_none());
    drop(computer);
}

#[tokio::test]
async fn a_configured_host_id_is_not_a_reservation() {
    let fake = fake();
    let mut template = requested();
    template.host_id = Some(HOST.into());
    // Creating from a snapshot with a host-pinned template is allowed...
    let origin = "00000000-0000-4000-8000-000000000007".to_owned();
    let host = SandboxHost::new("test".into(), template.clone())
        .unwrap()
        .with_snapshot(Some(origin.clone()))
        .unwrap();
    assert_eq!(host.config.snapshot.as_deref(), Some(origin.as_str()));
    // ...but such a template is never created without a reservation.
    let unprepared =
        SandboxHost::with_channel("test".into(), template, channel(fake.clone())).unwrap();
    assert!(unprepared.create(ID).await.is_err());
    assert!(fake.state.lock().unwrap().create_requests.is_empty());
    // prepare marks the frozen record; its origin cannot change afterwards.
    let frozen = unprepared.prepare(ID, "dev").await.unwrap();
    assert!(frozen.reserved && frozen.is_prepared());
    assert!(
        SandboxHost::new("test".into(), frozen)
            .unwrap()
            .with_snapshot(Some(origin))
            .is_err()
    );
}

#[tokio::test]
async fn records_frozen_before_the_reserved_marker_are_reservations() {
    let origin = "00000000-0000-4000-8000-000000000007";
    // As the host pinned images then: by registry digest, or a local image by
    // its engine ID.
    let local = format!("docker-daemon:sha256:{}", "b".repeat(64));
    for image in [pinned(), local] {
        let fake = fake();
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone()))
            .unwrap()
            .prepare(ID, "dev")
            .await
            .unwrap();
        // A saved record from before the marker: no `reserved` key.
        let legacy: bruh_compute_sandbox::Config = serde_json::from_value(json!({
            "endpoint": "unix:///tmp/offline-sandbox-host.sock",
            "image": image,
            "host_id": HOST,
        }))
        .unwrap();
        assert!(!legacy.reserved && legacy.is_prepared(), "{image}");
        // Its origin is frozen like a marked reservation's...
        let host = SandboxHost::new("test".into(), legacy.clone()).unwrap();
        assert!(host.clone().with_snapshot(Some(origin.into())).is_err());
        assert_eq!(host.with_snapshot(None).unwrap().config, legacy);
        // ...and a create retry goes straight to the host.
        let host = SandboxHost::with_channel("test".into(), legacy, channel(fake.clone())).unwrap();
        host.create(ID).await.unwrap();
        let state = fake.state.lock().unwrap();
        assert_eq!(state.create_requests.len(), 1, "{image}");
        assert_eq!(state.create_requests[0].sandbox_id, ID);
    }
}

#[tokio::test]
async fn accepted_intent_is_not_completed_or_ready_and_connect_never_starts() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    host.create(ID).await.unwrap();
    fake.state.lock().unwrap().pause_outcome =
        Some(pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED);
    let accepted = host
        .pause(
            ID,
            &MutationContext {
                operation_id: OP.into(),
                expected_revision: Some(2),
            },
        )
        .await
        .unwrap();
    assert_eq!(accepted.state, "accepted");
    let mutations = fake.state.lock().unwrap().lifecycle_requests.clone();
    let lifecycle = host.inspect_lifecycle(ID).await.unwrap().unwrap();
    assert_eq!(lifecycle["desired_execution"], "paused");
    assert_eq!(lifecycle["execution"], "running");
    assert_eq!(lifecycle["generation"], 3);
    assert_eq!(lifecycle["observed_generation"], 2);
    assert_eq!(lifecycle["ready"], "unknown");
    assert_eq!(host.inspect(ID).await.unwrap().unwrap().state, "not_ready");
    let before = fake.state.lock().unwrap().sandboxes[ID].clone();
    assert!(host.guest(ID).await.is_err());
    assert!(host.connect(ID).await.is_err());
    assert_eq!(fake.state.lock().unwrap().sandboxes[ID], before);
    assert_eq!(fake.state.lock().unwrap().create_requests.len(), 1);
    assert_eq!(fake.state.lock().unwrap().lifecycle_requests, mutations);
    assert!(!mutations.iter().any(|(action, _)| action == "start"));
}

#[tokio::test]
async fn successful_transport_cannot_substitute_another_targets_operation() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    host.create(ID).await.unwrap();
    fake.state.lock().unwrap().pause_operation_target = Some("another-sandbox".into());
    let error = host
        .pause(
            ID,
            &MutationContext {
                operation_id: OP.into(),
                expected_revision: Some(2),
            },
        )
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("different lifecycle operation identity")
    );
}

#[tokio::test]
async fn missing_status_or_stale_incarnation_never_enables_legacy_running() {
    let fake = fake();
    let host =
        SandboxHost::with_channel("test".into(), requested(), channel(fake.clone())).unwrap();
    let frozen = host.prepare(ID, "dev").await.unwrap();
    let host = SandboxHost::with_channel("test".into(), frozen, channel(fake.clone())).unwrap();
    host.create(ID).await.unwrap();
    let mutations = fake.state.lock().unwrap().lifecycle_requests.clone();
    {
        let mut state = fake.state.lock().unwrap();
        state
            .sandboxes
            .get_mut(ID)
            .unwrap()
            .status
            .get_or_insert_default()
            .incarnation_id = "old-incarnation".into();
    }
    assert_eq!(host.inspect(ID).await.unwrap().unwrap().state, "not_ready");
    assert!(host.connect(ID).await.is_err());
    {
        let mut state = fake.state.lock().unwrap();
        state.sandboxes.get_mut(ID).unwrap().status = Default::default();
    }
    assert_eq!(
        host.inspect_lifecycle(ID).await.unwrap().unwrap()["ready"],
        "unknown"
    );
    assert!(host.connect(ID).await.is_err());
    assert_eq!(fake.state.lock().unwrap().lifecycle_requests, mutations);
    assert!(!mutations.iter().any(|(action, _)| action == "start"));
}
