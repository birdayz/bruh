use bruh_computers::{ConfiguredProvider, Sandbox};
use serde_json::{Value, json};

fn substrate() -> Value {
    json!({"api_url":"https://api.example.test", "gateway_url":"https://actors.example.test",
        "atespace":"bruh", "template":"dev", "api_token_file":"/private/api",
        "sandbox_token_file":"/private/execution", "timeout_secs":300})
}
#[test]
fn saved_records_preserve_legacy_shape_and_require_exactly_one_backend() {
    for backend in [
        json!({"docker":{"context":"fixture"}}),
        json!({"substrate":substrate()}),
    ] {
        let provider: ConfiguredProvider = serde_json::from_value(backend.clone()).unwrap();
        provider.validate("test").unwrap();
        let mut record = backend.clone();
        record["provider"] = json!("test");
        record["request_id"] = json!("request");
        let saved: Sandbox = serde_json::from_value(record).unwrap();
        assert_eq!(saved.config, provider);
        let encoded = serde_json::to_value(&saved).unwrap();
        assert!(encoded.get("config").is_none());
        assert_eq!(serde_json::from_value::<Sandbox>(encoded).unwrap(), saved);
    }
    for backend in [
        json!({}),
        json!({"docker":{"context":"fixture"},"substrate":substrate()}),
        json!({"docker":{"context":"fixture"},"typo":true}),
    ] {
        assert!(serde_json::from_value::<ConfiguredProvider>(backend.clone()).is_err());
        let mut record = backend;
        record["provider"] = json!("test");
        record["request_id"] = json!("request");
        assert!(serde_json::from_value::<Sandbox>(record).is_err());
    }
}
#[test]
fn backend_specific_operations_do_not_fall_back_to_docker() {
    let provider: ConfiguredProvider =
        serde_json::from_value(json!({"substrate":substrate()})).unwrap();
    assert!(provider.docker().is_err());
    let filesystem = serde_json::from_value(json!({"type":"image"})).unwrap();
    assert!(
        provider
            .with_create_options("test", Some(filesystem), None)
            .is_err()
    );
}
