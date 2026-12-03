use bruh_computers::ConfiguredProvider;
use bruh_config::{
    load_sandboxes, reserve_sandbox, reserve_sandbox_with_spec_and_id, save_computer_provider,
};
use serde_json::json;

fn docker(context: &str) -> ConfiguredProvider {
    serde_json::from_value(json!({"docker":{"context":context}})).unwrap()
}

#[test]
fn caller_journaled_identity_is_saved_and_must_match_every_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let definition = docker("offline");
    save_computer_provider(&path, "test", &definition).unwrap();
    let request_id = "00000000-0000-4000-8000-000000000001";
    let record = reserve_sandbox_with_spec_and_id(
        &path,
        "dev",
        "test",
        Some(definition.clone()),
        request_id,
    )
    .unwrap();
    assert_eq!(record.request_id, request_id);
    assert_eq!(load_sandboxes(&path).unwrap().get("dev"), Some(&record));
    assert_eq!(
        reserve_sandbox_with_spec_and_id(
            &path,
            "dev",
            "test",
            Some(definition.clone()),
            request_id
        )
        .unwrap(),
        record
    );
    assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), record);
    for (provider, spec, id) in [
        (
            "test",
            definition.clone(),
            "00000000-0000-4000-8000-000000000002",
        ),
        ("test", docker("different"), request_id),
        ("other", definition, request_id),
    ] {
        assert!(reserve_sandbox_with_spec_and_id(&path, "dev", provider, Some(spec), id).is_err());
        assert_eq!(load_sandboxes(&path).unwrap().get("dev"), Some(&record));
    }
}

#[test]
fn prepared_sandbox_host_origin_is_saved_exactly_and_survives_template_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let provider: ConfiguredProvider = serde_json::from_value(json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-sandbox-host.sock", "image":"example.invalid/bruh:dev",
    }}))
    .unwrap();
    save_computer_provider(&path, "test", &provider).unwrap();
    let spec: ConfiguredProvider = serde_json::from_value(json!({"sandbox_host":{
        "endpoint":"unix:///tmp/offline-sandbox-host.sock", "image":format!("example.invalid/bruh@sha256:{}", "a".repeat(64)),
        "host_id":"00000000-0000-4000-8000-000000000003",
        "cpu_millis":2000, "memory_bytes":1073741824,
    }})).unwrap();
    let id = "00000000-0000-4000-8000-000000000005";
    let saved =
        reserve_sandbox_with_spec_and_id(&path, "dev", "test", Some(spec.clone()), id).unwrap();
    assert_eq!(saved.config, spec);
    assert!(reserve_sandbox_with_spec_and_id(&path, "dev", "test", Some(provider), id).is_err());
    // A template change must not repoint a frozen record to another host or tag.
    let yaml = std::fs::read_to_string(&path).unwrap();
    let changed = yaml.replace("example.invalid/bruh:dev", "example.invalid/bruh:new");
    assert_ne!(changed, yaml);
    std::fs::write(&path, changed).unwrap();
    assert_eq!(reserve_sandbox(&path, "dev", "test").unwrap(), saved);
}

#[test]
fn invalid_requested_ids_never_write_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    for id in ["", "../escape", "has space", &"a".repeat(65)] {
        assert!(
            reserve_sandbox_with_spec_and_id(&path, "dev", "test", Some(docker("offline")), id)
                .is_err()
        );
        assert!(!path.exists());
        assert!(!bruh_config::sandboxes_path(&path).exists());
    }
}

#[test]
fn concurrent_reservations_cannot_replace_the_winning_journaled_identity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    let mut workers = vec![];
    for id in ["first", "second"] {
        let path = path.clone();
        workers.push(std::thread::spawn(move || {
            reserve_sandbox_with_spec_and_id(&path, "dev", "test", Some(docker("offline")), id)
        }));
    }
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let winner = results.into_iter().find_map(Result::ok).unwrap();
    assert_eq!(load_sandboxes(&path).unwrap().get("dev"), Some(&winner));
}
