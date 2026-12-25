use super::*;

#[test]
fn settings_defaults_preserve_the_existing_constructor() {
    let settings: Settings = serde_json::from_str("{}").unwrap();
    assert!(settings.api_key.is_none());
    let provider = Anthropic::from_settings(settings).unwrap();
    let ambient = Anthropic::new();
    assert_eq!(provider.api_key, ambient.api_key);
    assert_eq!(provider.endpoint, ambient.endpoint);
    assert_eq!(provider.catalog_cache, default_catalog_cache());
    assert_eq!(provider.default_model, DEFAULT_MODEL);
}

#[test]
fn settings_reject_blank_values_bad_urls_and_unknown_fields() {
    for field in ["api_key", "base_url", "model"] {
        let settings: Settings = serde_json::from_value(serde_json::json!({ field: " " })).unwrap();
        assert!(Anthropic::from_settings(settings).is_err(), "{field}");
    }
    for url in ["api.anthropic.com", "ftp://api.anthropic.com", "/v1"] {
        let settings = Settings {
            base_url: Some(url.into()),
            ..Settings::default()
        };
        assert!(Anthropic::from_settings(settings).is_err(), "{url}");
    }
    for value in [
        serde_json::json!({"unknown": true}),
        serde_json::json!({"api_key": 5}),
        serde_json::json!({"auth_path": "/tmp/credentials.json"}),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

#[test]
fn explicit_settings_isolate_keys_and_persisted_catalogs() {
    let build = |value| Anthropic::from_settings(serde_json::from_value(value).unwrap()).unwrap();
    let first = build(serde_json::json!({"api_key": "first-fixture-key"}));
    let second = build(serde_json::json!({
        "api_key": "second-fixture-key",
        "base_url": "https://gateway.example/",
        "model": "claude-opus-4-7",
    }));
    for provider in [&first, &second] {
        assert!(provider.catalog_cache.is_none());
    }
    assert!(!Arc::ptr_eq(&first.models, &second.models));
    assert_eq!(first.key().unwrap(), "first-fixture-key");
    assert_eq!(second.key().unwrap(), "second-fixture-key");
    assert_eq!(second.endpoint, "https://gateway.example/v1/messages");
    assert_eq!(second.default_model, "claude-opus-4-7");
}

#[test]
fn a_missing_key_says_where_to_put_one() {
    let mut provider = Anthropic::new();
    provider.api_key = None;
    let error = provider.ready().unwrap_err().to_string();
    assert!(error.contains("ANTHROPIC_API_KEY"), "{error}");
}

#[test]
fn cache_ttl_is_five_minutes_or_one_hour() {
    assert_eq!(Anthropic::new().cache_ttl, None);
    let settings: Settings = serde_json::from_str(r#"{"cache_ttl":"1h"}"#).unwrap();
    assert_eq!(
        Anthropic::from_settings(settings).unwrap().cache_ttl,
        Some(CacheTtl::OneHour)
    );
    let settings: Settings = serde_json::from_str(r#"{"cache_ttl":"5m"}"#).unwrap();
    assert_eq!(settings.cache_ttl, Some(CacheTtl::FiveMinutes));
    assert!(serde_json::from_str::<Settings>(r#"{"cache_ttl":"2h"}"#).is_err());
}
