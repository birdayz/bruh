use bruh_computers::{ConfiguredProvider, Sandbox};
use serde_json::{Value, json};

fn sandbox_host() -> Value {
    json!({"endpoint":"unix:///tmp/offline-sandbox-host.sock", "image":"example.invalid/bruh:dev"})
}

#[test]
fn sandbox_host_configuration_and_frozen_records_round_trip_without_other_backends() {
    let provider: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":sandbox_host()})).unwrap();
    provider.validate("test").unwrap();
    let encoded = serde_json::to_value(&provider).unwrap();
    assert!(encoded.get("docker").is_none());
    assert!(encoded.get("substrate").is_none());
    assert_eq!(encoded["sandbox_host"]["platform"], "linux/amd64");
    assert_eq!(encoded["sandbox_host"]["pids_limit"], 4096);
    let record: Sandbox = serde_json::from_value(json!({
        "provider":"test", "request_id":"request", "sandbox_host":sandbox_host(),
    }))
    .unwrap();
    assert_eq!(record.config, provider);
    let encoded = serde_json::to_value(&record).unwrap();
    assert!(encoded.get("config").is_none());
    assert_eq!(serde_json::from_value::<Sandbox>(encoded).unwrap(), record);
    record.validate().unwrap();
    for backend in [
        json!({"sandbox_host":sandbox_host(), "docker":{"context":"offline"}}),
        json!({"sandbox_host":sandbox_host(), "substrate":{}}),
        json!({"sandbox_host":sandbox_host(), "ssh":{"host":"laptop","user":"alex"}}),
        json!({"sandbox_host":sandbox_host(), "typo":true}),
        json!({"sandbox_host":{"endpoint":"unix:///tmp/offline.sock", "image":"base", "filesystem":{"type":"btrfs"}}}),
        // RFC 0025 shapes are not migrated: the old key, and the reservation
        // that the sandbox ID replaces.
        json!({"runsc":sandbox_host()}),
        json!({"sandbox_host":{"endpoint":"unix:///tmp/offline.sock", "image":"base", "reservation":"00000000-0000-4000-8000-000000000004"}}),
    ] {
        assert!(serde_json::from_value::<ConfiguredProvider>(backend.clone()).is_err());
        let mut record = backend;
        record["provider"] = json!("test");
        record["request_id"] = json!("request");
        assert!(serde_json::from_value::<Sandbox>(record).is_err());
    }
}

#[tokio::test]
async fn runsc_resources_are_frozen_and_docker_storage_never_leaks_into_sandbox_host() {
    let mut config = sandbox_host();
    config["cpu_millis"] = json!(1000);
    config["memory_bytes"] = json!(536870912);
    let provider: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":config})).unwrap();
    assert!(provider.docker().is_err());
    let filesystem = serde_json::from_value(json!({"type":"image"})).unwrap();
    assert!(
        provider
            .clone()
            .with_create_options("test", Some(filesystem), None)
            .is_err()
    );
    let sized = provider
        .clone()
        .with_create_resources("test", Some(2000), None, false)
        .await
        .unwrap();
    let sized = serde_json::to_value(&sized).unwrap();
    assert_eq!(sized["sandbox_host"]["cpu_millis"], 2000);
    assert_eq!(sized["sandbox_host"]["memory_bytes"], 536870912);
    for (cpu, memory) in [(None, None), (Some(1000), Some(536870912))] {
        assert_eq!(
            provider
                .clone()
                .with_create_resources("test", cpu, memory, true)
                .await
                .unwrap(),
            provider
        );
    }
    assert!(
        provider
            .clone()
            .with_create_resources("test", Some(2000), None, true)
            .await
            .is_err()
    );
    assert!(
        provider
            .clone()
            .with_create_resources("test", None, Some(1073741824), true)
            .await
            .is_err()
    );
    assert!(
        provider
            .clone()
            .with_create_resources("test", Some(0), None, false)
            .await
            .is_err()
    );
    assert!(
        provider
            .with_create_resources("test", None, Some(0), false)
            .await
            .is_err()
    );
}

#[test]
fn checkpoint_scope_is_never_shared_with_docker_or_another_sandbox_host() {
    let provider: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":sandbox_host()})).unwrap();
    let mut pinned = sandbox_host();
    pinned["host_id"] = json!("00000000-0000-4000-8000-000000000001");
    let pinned: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":pinned})).unwrap();
    assert!(provider.same_snapshot_scope(&pinned));
    let mut other = sandbox_host();
    other["host_id"] = json!("00000000-0000-4000-8000-000000000002");
    let other: ConfiguredProvider = serde_json::from_value(json!({"sandbox_host":other})).unwrap();
    assert!(!pinned.same_snapshot_scope(&other));
    let mut remote = sandbox_host();
    remote["endpoint"] = json!("unix:///tmp/another-sandbox-host.sock");
    let remote: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":remote})).unwrap();
    assert!(!provider.same_snapshot_scope(&remote));
    let docker: ConfiguredProvider =
        serde_json::from_value(json!({"docker":{"context":"offline"}})).unwrap();
    assert!(!provider.same_snapshot_scope(&docker));
    let capabilities = provider.build("test").unwrap().lifecycle_capabilities();
    assert!(capabilities.pause && capabilities.start && capabilities.suspend_filesystem);
    assert!(
        capabilities.operations && capabilities.inspect_snapshot && capabilities.inspect_lifecycle
    );
    assert!(!capabilities.suspend_memory);
    assert!(!capabilities.archive && !capabilities.evict && !capabilities.hydrate);
}

#[tokio::test]
async fn network_is_part_of_the_frozen_spec_and_omitted_when_none() {
    let plain: ConfiguredProvider =
        serde_json::from_value(json!({"sandbox_host":sandbox_host()})).unwrap();
    assert!(
        serde_json::to_value(&plain).unwrap()["sandbox_host"]
            .get("network")
            .is_none()
    );
    let mut full = sandbox_host();
    full["network"] = json!("full");
    let full: ConfiguredProvider = serde_json::from_value(json!({"sandbox_host":full})).unwrap();
    full.validate("test").unwrap();
    assert_ne!(full, plain);
    let record: Sandbox = serde_json::from_value(json!({
        "provider":"test", "request_id":"request", "sandbox_host":serde_json::to_value(&full).unwrap()["sandbox_host"],
    }))
    .unwrap();
    assert_eq!(
        serde_json::to_value(&record).unwrap()["sandbox_host"]["network"],
        "full"
    );
    // Create options (snapshot, resources) never drop or change it.
    let cloned = full
        .clone()
        .with_create_options(
            "test",
            None,
            Some("00000000-0000-4000-8000-000000000001".into()),
        )
        .unwrap()
        .with_create_resources("test", Some(2000), None, false)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&cloned).unwrap()["sandbox_host"]["network"],
        "full"
    );
    let mut bad = sandbox_host();
    bad["network"] = json!("bridge");
    assert!(serde_json::from_value::<ConfiguredProvider>(json!({"sandbox_host":bad})).is_err());
}
