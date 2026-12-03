use super::*;
use serde_json::json;

#[test]
fn omitted_settings_preserve_ambient_defaults() {
    let settings: Settings = serde_json::from_str("{}").unwrap();
    assert!(settings.base_url.is_none());
    assert!(settings.api_key.is_none());
    assert!(settings.model.is_none());

    let ambient = KimiCode::new();
    for provider in [
        KimiCode::from_settings(settings).unwrap(),
        KimiCode::from_settings(Settings::default()).unwrap(),
        KimiCode::default(),
    ] {
        assert_eq!(provider.base_url, ambient.base_url);
        assert_eq!(provider.api_key, ambient.api_key);
        assert_eq!(provider.default_model(), ambient.default_model());
    }

    let provider = KimiCode::from_settings(Settings {
        model: Some("instance-model".into()),
        ..Settings::default()
    })
    .unwrap();
    assert_eq!(provider.base_url, ambient.base_url);
    assert_eq!(provider.api_key, ambient.api_key);
    assert_eq!(provider.default_model(), "instance-model");
}

#[test]
fn settings_reject_unknown_fields_and_non_string_values() {
    for value in [
        json!({ "api_kee": "synthetic-key" }),
        json!({ "base_url": 42 }),
        json!({ "api_key": false }),
        json!({ "model": ["k3"] }),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

#[test]
fn settings_reject_blank_explicit_values() {
    for field in ["base_url", "api_key", "model"] {
        for blank in ["", " ", "\n\t", "\u{2003}"] {
            let settings = serde_json::from_value(json!({ (field): blank })).unwrap();
            let error = KimiCode::from_settings(settings)
                .err()
                .expect("blank settings must fail");
            assert!(error.to_string().contains(field));
        }
    }
}

#[test]
fn settings_reject_invalid_or_non_http_base_urls() {
    for base_url in [
        "not a URL",
        "/coding/v1",
        "ftp://example.test/v1",
        "file:///coding/v1",
        "data:text/plain,hello",
        "https://",
        "http://[::1",
        "https://example.test:invalid/v1",
        "https://exa mple.test/v1",
    ] {
        let error = KimiCode::from_settings(Settings {
            base_url: Some(base_url.into()),
            ..Settings::default()
        })
        .err()
        .expect("invalid base URL must fail");
        assert!(error.to_string().contains("base_url"));
    }
}

#[test]
fn explicit_settings_keep_instances_independent_without_network() {
    let first = KimiCode::from_settings(Settings {
        base_url: Some("http://127.0.0.1:8101/coding/v1///".into()),
        api_key: Some("first-synthetic-key".into()),
        model: Some("first-model".into()),
    })
    .unwrap();
    let second = KimiCode::from_settings(
        serde_json::from_value(json!({
            "base_url": "https://second.example.test/coding/v1/",
            "api_key": "second-synthetic-key",
            "model": "second-model"
        }))
        .unwrap(),
    )
    .unwrap();

    for (provider, base_url, api_key, model) in [
        (
            &first,
            "http://127.0.0.1:8101/coding/v1",
            "first-synthetic-key",
            "first-model",
        ),
        (
            &second,
            "https://second.example.test/coding/v1",
            "second-synthetic-key",
            "second-model",
        ),
    ] {
        assert_eq!(provider.base_url, base_url);
        assert_eq!(provider.api_key.as_deref(), Some(api_key));
        assert_eq!(provider.default_model(), model);
        assert!(provider.ready().is_ok());
        let request = provider
            .authorized(provider.http.get(format!("{base_url}/models")))
            .build()
            .unwrap();
        assert_eq!(request.url().as_str(), format!("{base_url}/models"));
        assert_eq!(
            request.headers()["authorization"],
            format!("Bearer {api_key}")
        );
        assert_eq!(
            request.headers()["user-agent"],
            concat!("bruh/", env!("CARGO_PKG_VERSION"))
        );
    }

    *first.models.try_lock().unwrap() = Some(Vec::new());
    assert!(second.models.try_lock().unwrap().is_none());
}
