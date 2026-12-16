use super::*;
use serde_json::json;

#[test]
fn omitted_settings_preserve_ambient_defaults() {
    let settings: Settings = serde_json::from_str("{}").unwrap();
    assert!(settings.base_url.is_none());
    assert!(settings.api_key.is_none());
    assert!(settings.model.is_none());
    assert!(settings.context_window.is_none());
    assert!(settings.max_request_bytes.is_none());

    let ambient = OpenAiCompat::new();
    for provider in [
        OpenAiCompat::from_settings(settings).unwrap(),
        OpenAiCompat::from_settings(Settings::default()).unwrap(),
        OpenAiCompat::default(),
    ] {
        assert_eq!(provider.base_url, ambient.base_url);
        assert_eq!(provider.api_key, ambient.api_key);
        assert_eq!(provider.default_model(), ambient.default_model());
    }

    let provider = OpenAiCompat::from_settings(Settings {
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
        json!({ "model": ["qwen"] }),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
}

#[test]
fn settings_reject_blank_explicit_values() {
    for field in ["base_url", "api_key", "model"] {
        for blank in ["", " ", "\n\t", "\u{2003}"] {
            let settings = serde_json::from_value(json!({ (field): blank })).unwrap();
            let error = OpenAiCompat::from_settings(settings)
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
        "/v1",
        "ftp://example.test/v1",
        "file:///v1",
        "data:text/plain,hello",
        "https://",
        "http://[::1",
        "https://example.test:invalid/v1",
        "https://exa mple.test/v1",
    ] {
        let error = OpenAiCompat::from_settings(Settings {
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
    let first = OpenAiCompat::from_settings(Settings {
        base_url: Some("http://127.0.0.1:8101/v1///".into()),
        api_key: Some("first-synthetic-key".into()),
        model: Some("first-model".into()),
        ..Settings::default()
    })
    .unwrap();
    let second = OpenAiCompat::from_settings(
        serde_json::from_value(json!({
            "base_url": "https://second.example.test/v1/",
            "api_key": "second-synthetic-key",
            "model": "second-model"
        }))
        .unwrap(),
    )
    .unwrap();

    for (provider, base_url, api_key, model) in [
        (
            &first,
            "http://127.0.0.1:8101/v1",
            "first-synthetic-key",
            "first-model",
        ),
        (
            &second,
            "https://second.example.test/v1",
            "second-synthetic-key",
            "second-model",
        ),
    ] {
        assert_eq!(provider.base_url, base_url);
        assert_eq!(provider.api_key.as_deref(), Some(api_key));
        assert_eq!(provider.default_model(), model);
        let request = provider
            .authorized(provider.http.get(format!("{base_url}/models")))
            .build()
            .unwrap();
        assert_eq!(request.url().as_str(), format!("{base_url}/models"));
        assert_eq!(
            request.headers()["authorization"],
            format!("Bearer {api_key}")
        );
    }

    *first.models.try_lock().unwrap() = Some(vec![ModelEntry {
        id: "first-cached-model".into(),
        context_window: None,
    }]);
    assert!(second.models.try_lock().unwrap().is_none());
}

fn headers(pairs: &[(&str, &str)]) -> Settings {
    Settings {
        extra_headers: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Settings::default()
    }
}

async fn sent_headers(
    provider: OpenAiCompat,
    conversation_id: Option<&str>,
) -> std::collections::HashMap<String, String> {
    let (origin, seen) = bruh_core::headers::capture_request_headers();
    let mut provider = provider.with_base_url(format!("{origin}/v1"));
    provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
    let (tx, _rx) = bruh_core::event::channel();
    let _ = provider
        .stream(
            Request {
                conversation_id,
                model: "qwen",
                effort: None,
                system: "s",
                items: &[bruh_core::Item::user("hi")],
                tools: &[],
                output: Default::default(),
            },
            &tx,
        )
        .await;
    seen.try_iter().last().unwrap()
}

#[tokio::test]
async fn extra_headers_carry_the_conversation_id_and_are_omitted_without_one() {
    let build = || {
        OpenAiCompat::from_settings(headers(&[
            ("X-Claude-Code-Session-Id", "{conversation_id}"),
            ("X-Team", "core"),
        ]))
        .unwrap()
    };
    let sent = sent_headers(build(), Some("session-1")).await;
    assert_eq!(sent["x-claude-code-session-id"], "session-1");
    assert_eq!(sent["x-team"], "core");
    let sent = sent_headers(build(), None).await;
    assert!(!sent.contains_key("x-claude-code-session-id"));
    assert_eq!(sent["x-team"], "core");
}

#[tokio::test]
async fn extra_headers_stay_off_the_models_request() {
    let (origin, seen) = bruh_core::headers::capture_request_headers();
    let mut provider = OpenAiCompat::from_settings(headers(&[("X-Team", "core")]))
        .unwrap()
        .with_base_url(format!("{origin}/v1"));
    provider.http = reqwest::Client::builder().no_proxy().build().unwrap();
    provider.models().await;
    let sent = seen.try_iter().last().expect("GET /models was sent");
    assert!(!sent.contains_key("x-team"), "{sent:?}");
}

#[test]
fn extra_headers_reject_unknown_variables_and_reserved_names() {
    for pairs in [
        &[("X-A", "{session}")][..],
        &[("Authorization", "Bearer x")][..],
        &[("bad name", "v")][..],
    ] {
        let error = OpenAiCompat::from_settings(headers(pairs))
            .err()
            .expect("must fail");
        assert!(format!("{error:#}").contains("extra_headers"), "{error:#}");
    }
}

fn efforts(value: serde_json::Value) -> Settings {
    serde_json::from_value(json!({ "efforts": value })).unwrap()
}

#[tokio::test]
async fn configured_efforts_are_offered_for_every_model() {
    let provider = OpenAiCompat::from_settings(efforts(json!({
        "levels": ["low", "medium", "high", "xhigh", "max"],
        "default": "high",
    })))
    .unwrap();
    for model in ["us.amazon.ergo-1.0", "anything-else"] {
        let options = provider.effort_options(model).await;
        assert_eq!(options.levels, ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(options.default.as_deref(), Some("high"));
    }
    assert!(!provider.efforts_from_catalog());

    let no_default =
        OpenAiCompat::from_settings(efforts(json!({ "levels": ["low", "high"] }))).unwrap();
    let options = no_default.effort_options("m").await;
    assert_eq!(options.levels, ["low", "high"]);
    assert_eq!(options.default, None);
}

#[tokio::test]
async fn unset_efforts_offer_none() {
    let provider = OpenAiCompat::from_settings(Settings::default()).unwrap();
    assert_eq!(provider.effort_options("m").await, EffortOptions::default());
}

#[tokio::test]
async fn a_failed_catalog_is_not_why_a_configured_model_has_no_effort() {
    use bruh_core::provider::EffortRefusal;
    let provider = OpenAiCompat::from_settings(Settings::default()).unwrap();
    *provider.catalog_error.lock().unwrap() = Some("401 Unauthorized".into());
    let options = provider.effort_options("m").await;
    assert_eq!(
        EffortRefusal::explain(&provider, "m", &options).await,
        EffortRefusal::NotOffered { have: Vec::new() }
    );
}

#[test]
fn invalid_efforts_are_rejected_at_startup() {
    for value in [
        json!({ "levels": [] }),
        json!({ "levels": ["low", " "] }),
        json!({ "levels": [""] }),
        json!({ "levels": ["low", "low"] }),
        json!({ "levels": ["low", "high"], "default": "max" }),
    ] {
        let error = OpenAiCompat::from_settings(efforts(value.clone()))
            .err()
            .unwrap_or_else(|| panic!("{value} must fail"));
        assert!(error.to_string().contains("efforts"), "{error:#}");
    }
    for value in [
        json!({ "levels": "low" }),
        json!({ "default": "low" }),
        json!({ "levels": ["low"], "extra": 1 }),
        json!(["low"]),
    ] {
        assert!(
            serde_json::from_value::<Settings>(json!({ "efforts": value })).is_err(),
            "{value}"
        );
    }
}

#[test]
fn invalid_limits_are_rejected_at_startup() {
    for field in ["context_window", "max_request_bytes"] {
        let settings: Settings = serde_json::from_value(json!({ (field): 0 })).unwrap();
        let error = OpenAiCompat::from_settings(settings)
            .err()
            .unwrap_or_else(|| panic!("{field}=0 must fail"));
        assert!(error.to_string().contains(field), "{error:#}");

        for bad in [json!(-1), json!("1024"), json!(false), json!(1.5)] {
            assert!(
                serde_json::from_value::<Settings>(json!({ (field): bad })).is_err(),
                "{field}={bad}"
            );
        }
    }
}

#[tokio::test]
async fn configured_context_window_and_request_limits_apply_without_network() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let provider = OpenAiCompat::from_settings(
        serde_json::from_value(json!({
            "base_url": format!("http://{addr}/v1"),
            "context_window": 1_048_576,
            "max_request_bytes": 9_437_184
        }))
        .unwrap(),
    )
    .unwrap();

    assert_eq!(
        provider.context_window("us.amazon.ergo-1.0").await,
        Some(1_048_576)
    );
    assert_eq!(provider.context_window("other").await, Some(1_048_576));
    assert_eq!(
        provider.request_limits("us.amazon.ergo-1.0").await,
        RequestLimits {
            bytes: Some(9_437_184),
            ..Default::default()
        }
    );

    let unset = OpenAiCompat::from_settings(Settings::default()).unwrap();
    assert_eq!(unset.request_limits("m").await, RequestLimits::default());
}
