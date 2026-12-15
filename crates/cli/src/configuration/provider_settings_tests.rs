use super::providers::decode_settings;
use crate::Extensions;
use anyhow::Result;
use bruh_config::Config;
use bruh_core::provider::{ProviderId, Providers};
use serde::de::DeserializeOwned;

fn registry(config: &Config) -> Result<Providers> {
    Extensions::default()
        .initialize()?
        .providers
        .instances(config)
}

fn settings<S: DeserializeOwned>(config: &Config, id: &ProviderId) -> Result<S> {
    decode_settings(
        Extensions::default()
            .initialize()?
            .providers
            .settings(config, id)?,
    )
}

fn config(providers: serde_json::Value) -> Config {
    Config {
        providers: serde_json::from_value(providers).unwrap(),
        ..Default::default()
    }
}

#[test]
fn omitted_types_have_explicit_default_instance_identities() {
    let registry = registry(&Config::default()).unwrap();
    assert_eq!(registry.names().len(), 6);
    for id in registry.names() {
        assert_eq!(id.name, "default");
        let provider = registry.get(id).unwrap();
        assert_eq!(provider.id(), *id);
        assert_eq!(provider.kind(), id.kind);
    }
    let settings: bruh_anthropic::Settings = settings(
        &Config::default(),
        &ProviderId::default_instance("anthropic"),
    )
    .unwrap();
    assert!(settings.api_key.is_none());
}

#[test]
fn named_instances_replace_only_their_type_and_never_alias_the_first_account() {
    let config = config(serde_json::json!({
        "anthropic": {"account-1": {}, "account-2": null},
        "openai-compat": {"account-1": {"base_url": "https://example.invalid/v1"}}
    }));
    let registry = registry(&config).unwrap();
    for (kind, name) in [
        ("anthropic", "account-1"),
        ("anthropic", "account-2"),
        ("openai-compat", "account-1"),
    ] {
        let id = ProviderId::new(kind, name);
        let provider = registry.get(&id).unwrap();
        assert_eq!(provider.id(), id);
        assert_eq!(provider.kind(), kind);
        assert_eq!(
            provider.name(),
            kind,
            "wire identity is not the instance name"
        );
    }
    assert!(
        registry
            .get(&ProviderId::default_instance("openai-compat"))
            .is_none()
    );
    assert!(
        registry
            .get(&ProviderId::default_instance("anthropic"))
            .is_none()
    );
    assert!(
        registry
            .get(&ProviderId::default_instance("kimi-code"))
            .is_some()
    );
    assert!(
        settings::<bruh_anthropic::Settings>(&config, &ProviderId::new("anthropic", "gone"))
            .is_err()
    );
    assert!(
        settings::<bruh_anthropic::Settings>(&config, &ProviderId::default_instance("anthropic"))
            .is_err()
    );
}

#[test]
fn an_empty_type_map_disables_its_default_instance() {
    let config = config(serde_json::json!({"anthropic": {}}));
    assert!(
        registry(&config)
            .unwrap()
            .get(&ProviderId::default_instance("anthropic"))
            .is_none()
    );
    assert!(
        settings::<bruh_anthropic::Settings>(&config, &ProviderId::default_instance("anthropic"))
            .is_err()
    );
}

#[test]
fn settings_and_validation_are_scoped_to_the_exact_instance() {
    let config = config(serde_json::json!({"anthropic": {
        "personal": {"api_key": "fixture-personal"},
        "gateway": {"api_key": "fixture-gateway", "base_url": "https://gateway.example"}
    }}));
    let personal: bruh_anthropic::Settings =
        settings(&config, &ProviderId::new("anthropic", "personal")).unwrap();
    let gateway: bruh_anthropic::Settings =
        settings(&config, &ProviderId::new("anthropic", "gateway")).unwrap();
    assert_eq!(personal.api_key.as_deref(), Some("fixture-personal"));
    assert!(personal.base_url.is_none());
    assert_eq!(gateway.api_key.as_deref(), Some("fixture-gateway"));
    assert_eq!(gateway.base_url.as_deref(), Some("https://gateway.example"));
    assert!(registry(&config).is_ok());
}

#[test]
fn invalid_settings_include_type_and_instance_in_diagnostics() {
    for value in [
        serde_json::json!({"api_key": 5}),
        serde_json::json!({"unexpected": true}),
        serde_json::json!({"api_key": " "}),
        serde_json::json!({"base_url": "relative/path"}),
    ] {
        let config = config(serde_json::json!({"anthropic": {"work": value}}));
        let error = registry(&config).err().unwrap();
        let message = format!("{error:#}");
        assert!(message.contains("providers.anthropic.work"), "{message}");
    }
}

#[test]
fn unknown_types_and_malformed_old_flat_settings_fail_startup() {
    let unknown = config(serde_json::json!({"future-provider": {"work": {}}}));
    assert!(
        registry(&unknown)
            .err()
            .unwrap()
            .to_string()
            .contains("future-provider")
    );
    let old_flat = config(serde_json::json!({"anthropic": {"api_key": "fixture"}}));
    assert!(registry(&old_flat).is_err());
}

#[test]
fn all_provider_factories_decode_their_own_settings() {
    let config = config(serde_json::json!({
        "anthropic": {"work": {"api_key": "fixture", "model": "claude-test"}},
        "kimi-code": {"work": {"base_url": "https://example.invalid/v1", "api_key": "fixture", "model": "kimi-test"}},
        "deepseek": {"work": {"base_url": "https://example.invalid", "api_key": "fixture", "model": "deepseek-test"}},
        "openai-compat": {"work": {"base_url": "https://example.invalid/v1", "api_key": "fixture", "model": "local-test"}},
        "google-ai-ultra": {"work": {"auth_path": "/accounts/work/google-ai-ultra.json", "model": "gemini-4-carbon"}},
        "gemini": {"work": {"api_key": "fixture"}}
    }));
    let registry = registry(&config).unwrap();
    assert_eq!(registry.names().len(), 6);
    assert!(registry.names().iter().all(|id| id.name == "work"));
    for (kind, model) in [
        ("anthropic", "claude-test"),
        ("kimi-code", "kimi-test"),
        ("deepseek", "deepseek-test"),
        ("openai-compat", "local-test"),
    ] {
        assert_eq!(
            registry
                .get(&ProviderId::new(kind, "work"))
                .unwrap()
                .default_model(),
            model
        );
    }
    for kind in [
        "anthropic",
        "kimi-code",
        "deepseek",
        "openai-compat",
        "google-ai-ultra",
        "gemini",
    ] {
        let config = self::config(serde_json::json!({kind: {"work": {"not_a_setting": true}}}));
        assert!(
            self::registry(&config).is_err(),
            "{kind} ignored unknown settings"
        );
    }
}

#[test]
fn separate_anthropic_keys_do_not_fall_back_to_another_account() {
    let config = config(serde_json::json!({"anthropic": {
        "account-1": {"api_key": "fixture-account-1"},
        "account-2": {"api_key": "fixture-account-2"}
    }}));
    let registry = registry(&config).unwrap();
    for name in ["account-1", "account-2"] {
        assert!(
            registry
                .get(&ProviderId::new("anthropic", name))
                .unwrap()
                .ready()
                .is_ok()
        );
    }
}

#[tokio::test]
async fn live_instance_edit_reports_restart_and_retains_the_startup_registry() {
    use bruh_config::{ConfigHub, MemoryLoader, runtime::Retirement};
    use std::sync::Arc;
    use std::time::Duration;

    let startup = config(
        serde_json::json!({"openai-compat": {"work": {"base_url": "https://example.invalid/v1"}}}),
    );
    let registry = registry(&startup).unwrap();
    let id = ProviderId::new("openai-compat", "work");
    let startup_provider = registry.get(&id).unwrap().clone();
    let loader = MemoryLoader::new(startup.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let mut components = super::Components::new(startup).await.unwrap();
    components
        .runtime
        .reconciled("mcp", |c| c.mcp.clone(), Retirement::Revoke)
        .unwrap();
    let mut diagnostics = components.runtime.diagnostics();
    components.runtime.attach(hub.handle()).unwrap();
    loader.publish(config(
        serde_json::json!({"openai-compat": {"personal": {}}}),
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        hub.handle().settle().await.unwrap();
        components.runtime.settle(&hub.handle()).await.unwrap();
    })
    .await
    .unwrap();
    let diagnostic = tokio::time::timeout(Duration::from_secs(5), diagnostics.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(diagnostic.section, "providers");
    assert!(diagnostic.message.contains("restart required"));
    assert!(Arc::ptr_eq(&startup_provider, registry.get(&id).unwrap()));
    assert!(
        registry
            .get(&ProviderId::new("openai-compat", "personal"))
            .is_none()
    );
    assert!(
        self::registry(&hub.handle().current().value)
            .unwrap()
            .get(&ProviderId::new("openai-compat", "personal"))
            .is_some()
    );
    components.runtime.close().await;
    hub.close().await;
}
