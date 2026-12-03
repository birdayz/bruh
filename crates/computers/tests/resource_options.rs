use bruh_computers::ConfiguredProvider;

#[test]
fn firecracker_disk_options_preserve_intent_and_existing_frozen_sizes() {
    let template: ConfiguredProvider = serde_json::from_value(serde_json::json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-host.sock", "image":"dev", "runtime":"firecracker"
    }}))
    .unwrap();
    let disk = 128 * 1024 * 1024 * 1024;
    let sized = template
        .clone()
        .with_create_disk(Some(disk), false)
        .unwrap();
    assert_eq!(
        serde_json::to_value(sized).unwrap()["sandbox_host"]["disk_bytes"],
        disk
    );
    assert!(
        serde_json::to_value(&template).unwrap()["sandbox_host"]
            .get("disk_bytes")
            .is_none()
    );
    for invalid in [0, 1024 * 1024 * 1024 - 4096, disk + 1, i64::MAX as u64 + 1] {
        assert!(
            template
                .clone()
                .with_create_disk(Some(invalid), false)
                .is_err()
        );
    }
    let mut saved = serde_json::to_value(&template).unwrap();
    saved["sandbox_host"]["reserved"] = true.into();
    saved["sandbox_host"]["effective_resources"] = serde_json::json!({
        "cpu_millis":1000,"memory_bytes":1073741824,"pids_limit":4096,
        "cpu_request_millis":1000,"memory_request_bytes":1073741824,"disk_bytes":disk
    });
    let frozen: ConfiguredProvider = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(
        frozen.clone().with_create_disk(Some(disk), true).unwrap(),
        frozen
    );
    assert_eq!(frozen.clone().with_create_disk(None, true).unwrap(), frozen);
    assert!(
        frozen
            .with_create_disk(Some(disk * 2), true)
            .unwrap_err()
            .to_string()
            .contains("cannot resize")
    );
    saved["sandbox_host"]["effective_resources"]
        .as_object_mut()
        .unwrap()
        .remove("disk_bytes");
    let unknown: ConfiguredProvider = serde_json::from_value(saved).unwrap();
    assert!(
        unknown
            .clone()
            .with_create_disk(Some(disk), true)
            .unwrap_err()
            .to_string()
            .contains("unknown")
    );
    assert_eq!(
        unknown.clone().with_create_disk(None, true).unwrap(),
        unknown
    );
}

#[test]
fn disk_options_fail_closed_on_other_providers_and_gvisor_without_io() {
    for config in [
        serde_json::json!({"docker":{"context":"offline","image":"dev"}}),
        serde_json::json!({"substrate":{"api_url":"https://offline.invalid","gateway_url":"https://offline.invalid",
            "atespace":"bruh","template":"base","api_token_file":"/missing/api","sandbox_token_file":"/missing/exec"}}),
        serde_json::json!({"sandbox_host":{"endpoint":"unix:///tmp/offline-host.sock","image":"dev"}}),
    ] {
        let provider: ConfiguredProvider = serde_json::from_value(config).unwrap();
        for existing in [false, true] {
            assert!(
                provider
                    .clone()
                    .with_create_disk(Some(137438953472), existing)
                    .unwrap_err()
                    .to_string()
                    .contains("only supported by sandbox_host firecracker")
            );
        }
    }
}

#[tokio::test]
async fn sandbox_host_requests_and_caps_merge_atomically_without_mutating_templates() {
    let provider: ConfiguredProvider = serde_json::from_value(serde_json::json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-host.sock", "image":"dev",
        "cpu_millis":2000, "memory_bytes":1073741824,
        "cpu_request_millis":1000, "memory_request_bytes":536870912
    }}))
    .unwrap();
    let before = provider.clone();
    let sized = provider
        .clone()
        .with_create_resources_and_requests(
            "test",
            Some(500),
            None,
            Some(250),
            Some(268435456),
            false,
        )
        .await
        .unwrap();
    let sized = serde_json::to_value(sized).unwrap();
    assert_eq!(sized["sandbox_host"]["cpu_millis"], 500);
    assert_eq!(sized["sandbox_host"]["cpu_request_millis"], 250);
    assert_eq!(sized["sandbox_host"]["memory_bytes"], 1073741824);
    assert_eq!(sized["sandbox_host"]["memory_request_bytes"], 268435456);
    assert_eq!(provider, before);
    for (cpu, memory) in [
        (Some(0), None),
        (None, Some(0)),
        (Some(2001), None),
        (None, Some(1073741825)),
    ] {
        assert!(
            provider
                .clone()
                .with_create_resources_and_requests("test", None, None, cpu, memory, false)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn saved_sandbox_host_retries_compare_effective_resources_not_omitted_defaults() {
    let provider: ConfiguredProvider = serde_json::from_value(serde_json::json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-host.sock", "image":"dev", "reserved":true,
        "effective_resources":{"cpu_millis":4000,"memory_bytes":4294967296u64,"pids_limit":4096,
            "cpu_request_millis":500,"memory_request_bytes":1073741824}
    }}))
    .unwrap();
    provider.validate("test").unwrap();
    assert_eq!(
        provider
            .clone()
            .with_create_resources_and_requests(
                "test",
                Some(4000),
                Some(4294967296),
                Some(500),
                Some(1073741824),
                true
            )
            .await
            .unwrap(),
        provider
    );
    assert_eq!(
        provider
            .clone()
            .with_create_resources_and_requests("test", None, None, None, None, true)
            .await
            .unwrap(),
        provider
    );
    for (cpu, memory, cpu_request, memory_request) in [
        (Some(2000), None, None, None),
        (None, Some(2147483648), None, None),
        (None, None, Some(1000), None),
        (None, None, None, Some(2147483648)),
    ] {
        assert!(
            provider
                .clone()
                .with_create_resources_and_requests(
                    "test",
                    cpu,
                    memory,
                    cpu_request,
                    memory_request,
                    true
                )
                .await
                .is_err()
        );
    }
    assert!(
        provider
            .clone()
            .with_create_resources_and_requests("test", None, None, None, None, false)
            .await
            .is_err(),
        "templates cannot use effective metadata as requested resources"
    );
    let saved = serde_json::to_value(provider).unwrap();
    assert!(
        saved["sandbox_host"].get("cpu_request_millis").is_none(),
        "retry must preserve omitted intent"
    );
}

#[tokio::test]
async fn explicit_resource_requests_fail_closed_on_other_providers_without_io() {
    for config in [
        serde_json::json!({"docker":{"context":"offline","image":"dev"}}),
        serde_json::json!({"substrate":{"api_url":"https://offline.invalid","gateway_url":"https://offline.invalid",
            "atespace":"bruh","template":"base","api_token_file":"/missing/api","sandbox_token_file":"/missing/exec"}}),
    ] {
        let provider: ConfiguredProvider = serde_json::from_value(config).unwrap();
        for existing in [false, true] {
            for (cpu, memory) in [(Some(500), None), (None, Some(268435456))] {
                let error = provider
                    .clone()
                    .with_create_resources_and_requests("test", None, None, cpu, memory, existing)
                    .await
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("resource requests are only supported by sandbox_host")
                );
            }
        }
    }
}

#[tokio::test]
async fn saved_substrate_size_retries_do_no_io_and_cannot_resize() {
    let provider: ConfiguredProvider = serde_json::from_value(serde_json::json!({"substrate":{
        "api_url":"https://offline.invalid", "gateway_url":"https://offline.invalid",
        "atespace":"bruh", "template":"sized", "api_token_file":"/missing/api",
        "sandbox_token_file":"/missing/exec", "sizing":{
            "base_template":"base", "cpu_millis":1000,"memory_bytes":1073741824
        }
    }}))
    .unwrap();
    assert_eq!(
        provider
            .clone()
            .with_create_resources("test", None, None, true)
            .await
            .unwrap(),
        provider
    );
    assert_eq!(
        provider
            .clone()
            .with_create_resources("test", Some(1000), Some(1073741824), true)
            .await
            .unwrap(),
        provider
    );
    assert!(
        provider
            .clone()
            .with_create_resources("test", Some(2000), None, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("cannot resize")
    );
    assert!(
        provider
            .with_create_resources("test", None, Some(2147483648), true)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn docker_create_overrides_keep_unspecified_defaults_and_validate() {
    let provider: ConfiguredProvider = serde_json::from_value(serde_json::json!({"docker":{
        "context":"offline", "cpu_millis":2000,"memory_bytes":1073741824
    }}))
    .unwrap();
    let sized = provider
        .clone()
        .with_create_resources("test", Some(500), None, false)
        .await
        .unwrap();
    assert_eq!(sized.docker().unwrap().cpu_millis, Some(500));
    assert_eq!(sized.docker().unwrap().memory_bytes, Some(1073741824));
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

#[tokio::test]
async fn gce_create_options_are_gce_only_and_frozen() {
    let gce: ConfiguredProvider = serde_json::from_value(serde_json::json!({"gce":{
        "project":"proj", "zone":"us-central1-a", "image":"projects/proj/global/images/family/bruh",
        "ssh_private_key_file":"/private/id_ed25519"
    }}))
    .unwrap();
    let gib = 1024 * 1024 * 1024u64;
    let sized = gce
        .clone()
        .with_create_spot(Some(true), false)
        .unwrap()
        .with_create_disk(Some(64 * gib), false)
        .unwrap()
        .with_create_resources("test", Some(4000), Some(8 * gib), false)
        .await
        .unwrap();
    let value = serde_json::to_value(&sized).unwrap()["gce"].clone();
    assert_eq!(value["spot"], true);
    assert_eq!(value["disk_bytes"], 64 * gib);
    assert_eq!(value["cpu_millis"], 4000);
    assert_eq!(sized.clone().with_create_spot(None, true).unwrap(), sized);
    assert_eq!(
        sized.clone().with_create_spot(Some(true), true).unwrap(),
        sized
    );
    assert!(sized.clone().with_create_spot(Some(false), true).is_err());
    assert_eq!(
        sized
            .clone()
            .with_create_disk(Some(64 * gib), true)
            .unwrap(),
        sized
    );
    assert!(
        sized
            .clone()
            .with_create_disk(Some(128 * gib), true)
            .is_err()
    );
    assert!(
        sized
            .clone()
            .with_create_resources("test", Some(2000), None, true)
            .await
            .is_err()
    );
    assert!(
        gce.clone()
            .with_create_options(
                "test",
                Some(bruh_compute_docker::Filesystem::default()),
                None
            )
            .is_err()
    );
    assert!(
        gce.clone()
            .with_create_resources_and_requests("test", None, None, Some(500), None, false)
            .await
            .is_err()
    );
    assert!(gce.clone().with_create_spot(Some(true), false).is_ok());
    let docker: ConfiguredProvider =
        serde_json::from_value(serde_json::json!({"docker":{"context":"c"}})).unwrap();
    assert!(docker.clone().with_create_spot(Some(false), false).is_err());
    let capped = gce
        .clone()
        .with_create_max_run_duration(Some(300), false)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&capped).unwrap()["gce"]["max_run_duration_secs"],
        300
    );
    assert_eq!(
        capped
            .clone()
            .with_create_max_run_duration(Some(300), true)
            .unwrap(),
        capped
    );
    assert!(
        capped
            .clone()
            .with_create_max_run_duration(Some(600), true)
            .is_err()
    );
    assert!(
        gce.clone()
            .with_create_max_run_duration(Some(10), false)
            .is_err()
    );
    assert!(
        docker
            .with_create_max_run_duration(Some(300), false)
            .is_err()
    );
}
