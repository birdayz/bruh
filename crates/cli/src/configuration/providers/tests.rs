use super::*;
use bruh_core::mock::Mock;
use serde_json::json;

fn fixture(name: &str, kind: &'static str) -> ProviderKind<Value> {
    ProviderKind::new(name, move |_, _: Value| {
        let script = serde_json::from_value(json!({"present_as": kind, "steps": []}))?;
        Ok(Mock::new(script))
    })
}

#[test]
fn invalid_or_duplicate_registration_cannot_replace_a_kind() {
    let mut extensions = crate::Extensions::default().initialize().unwrap().providers;
    let invalid = extensions.register_provider(fixture("bad/name", "bad"));
    assert!(invalid.is_err());
    let duplicate = extensions.register_provider(fixture("anthropic", "unexpected"));
    assert!(
        duplicate
            .unwrap_err()
            .to_string()
            .contains("already registered")
    );
    extensions
        .register_provider(fixture("offline", "offline").with_default_instance())
        .unwrap();
    assert!(
        extensions
            .register_provider(fixture("offline", "unexpected"))
            .is_err()
    );
    let providers = extensions.instances(&Config::default()).unwrap();
    assert_eq!(providers.names().len(), 7);
    assert!(
        providers
            .get(&ProviderId::default_instance("offline"))
            .is_some()
    );
}

#[test]
fn implicit_extension_default_is_suppressed_by_an_explicit_empty_map() {
    let mut extensions = crate::Extensions::default().initialize().unwrap().providers;
    extensions
        .register_provider(fixture("offline", "offline").with_default_instance())
        .unwrap();
    let mut config = Config::default();
    let id = ProviderId::default_instance("offline");
    assert!(extensions.settings(&config, &id).unwrap().is_null());
    config
        .providers
        .insert("offline".into(), Default::default());
    assert!(extensions.instances(&config).unwrap().get(&id).is_none());
    assert!(extensions.settings(&config, &id).is_err());
}

#[tokio::test]
async fn max_request_bytes_applies_to_every_kind_and_never_reaches_its_settings() {
    let mut kinds = crate::Extensions::default().initialize().unwrap().providers;
    kinds
        .register_provider(ProviderKind::new("offline", |_, settings: Value| {
            assert_eq!(settings, json!({"fixture": 1}));
            let script = serde_json::from_value(json!({"present_as": "offline", "steps": []}))?;
            Ok(Mock::new(script))
        }))
        .unwrap();
    let config = |settings: Value| Config {
        providers: serde_json::from_value(settings).unwrap(),
        ..Config::default()
    };
    let limited = config(json!({
        "offline": {"default": {"fixture": 1, "max_request_bytes": 9437184}},
        "gemini": {"default": {"api_key": "k", "max_request_bytes": 9437184}},
        "openai-compat": {"default": {"max_request_bytes": 9437184}},
        "anthropic": {"default": {"api_key": "k", "max_request_bytes": 1000}},
    }));
    let providers = kinds.instances(&limited).unwrap();
    for (kind, bytes) in [
        ("offline", 9437184),
        ("gemini", 9437184),
        ("openai-compat", 9437184),
        ("anthropic", 1000),
    ] {
        let id = ProviderId::default_instance(kind);
        let limits = providers.get(&id).unwrap().request_limits("m").await;
        assert_eq!(limits.bytes, Some(bytes), "{kind}");
    }
    let id = ProviderId::default_instance("offline");
    assert_eq!(
        kinds.settings(&limited, &id).unwrap(),
        json!({"fixture": 1})
    );

    for bad in [
        json!({"gemini": {"default": {"max_request_bytes": 0}}}),
        json!({"gemini": {"default": {"max_request_byte": 1}}}),
    ] {
        let error = kinds.instances(&config(bad)).err().unwrap();
        assert!(
            format!("{error:#}").contains("max_request_byte"),
            "{error:#}"
        );
    }
}

#[test]
fn configuration_examples_cover_and_validate_shared_provider_settings() {
    use std::collections::BTreeSet;
    use std::path::Path;

    // These keys belong to the CLI provider registry, not bruh-config's
    // opaque provider payloads. Validate with the same decoder as the factory
    // without constructing providers or reading environment credentials.
    let check = |config: Config, example: &str| {
        let mut keys = BTreeSet::new();
        let mut capped = BTreeSet::new();
        for (kind, instances) in config.providers {
            for (name, settings) in instances {
                let value = serde_json::to_value(settings).unwrap();
                keys.extend(
                    SharedSettings::KEYS
                        .into_iter()
                        .filter(|key| value.get(*key).is_some()),
                );
                let (shared, own) = SharedSettings::split(value).unwrap_or_else(|error| {
                    panic!("{example}: providers.{kind}.{name}: {error:#}")
                });
                // The examples use these built-ins. Decode their own settings
                // without running the constructors or accessing credentials.
                match kind.as_str() {
                    "anthropic" => decode_settings::<bruh_anthropic::Settings>(own).map(drop),
                    "deepseek" => decode_settings::<bruh_deepseek::Settings>(own).map(|settings| {
                        assert_eq!(settings.max_output_tokens, Some(393_216));
                    }),
                    "openai-compat" => {
                        decode_settings::<bruh_openai_compat::Settings>(own).map(drop)
                    }
                    _ => panic!("{example}: no example decoder for provider kind {kind}"),
                }
                .unwrap_or_else(|error| panic!("{example}: providers.{kind}.{name}: {error:#}"));
                if shared.max_request_bytes.is_some() {
                    capped.insert(ProviderId::new(kind.clone(), name));
                }
            }
        }
        (keys, capped)
    };
    let dir = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/examples/config"
    ));
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            let (_, capped) = check(
                bruh_config::load(&path).unwrap(),
                &path.display().to_string(),
            );
            if path.file_name().unwrap() == "providers.yaml" {
                assert!(
                    capped.contains(&ProviderId::new("openai-compat", "gateway")),
                    "providers.yaml: the gateway example sets a nonzero max_request_bytes"
                );
            }
        }
    }
    let reference = std::fs::read_to_string(dir.join("reference.yaml")).unwrap();
    let fragments = bruh_config::reference_fragments(&reference);
    let (mut keys, mut capped) = check(
        bruh_config::load(&dir.join("reference.yaml")).unwrap(),
        "reference.yaml",
    );
    let tmp = tempfile::tempdir().unwrap();
    for (i, fragment) in fragments.iter().enumerate() {
        let path = tmp
            .path()
            .join(format!("reference-fragment-{}.yaml", i + 1));
        std::fs::write(&path, fragment).unwrap();
        let (fragment_keys, fragment_caps) = check(
            bruh_config::load(&path).unwrap(),
            &format!("reference.yaml fragment {}", i + 1),
        );
        keys.extend(fragment_keys);
        capped.extend(fragment_caps);
    }
    assert_eq!(keys, BTreeSet::from(SharedSettings::KEYS));
    assert!(
        capped.contains(&ProviderId::new("anthropic", "work")),
        "reference.yaml: the work example sets a nonzero max_request_bytes"
    );
}

#[test]
fn a_factory_cannot_supply_another_kinds_instance() {
    let mut extensions = crate::Extensions::default().initialize().unwrap().providers;
    extensions
        .register_provider(fixture("offline", "anthropic").with_default_instance())
        .unwrap();
    let error = extensions.instances(&Config::default()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "provider `offline/default` factory returned kind `anthropic`"
    );
}

#[test]
fn rejects_duplicate_reserved_and_malformed_action_names() {
    let mut kinds = ProviderKinds::default();
    let handler = |_, _| async { Ok(()) };
    for invalid in ["help", "logout", "-force", "bad action"] {
        let registration =
            fixture("offline", "offline").with_action(invalid, "Run a fixture", handler);
        assert!(kinds.register_provider(registration).is_err());
    }
    let duplicate = fixture("offline", "offline")
        .with_action("setup", "First action", handler)
        .with_action("setup", "Second action", handler);
    assert!(kinds.register_provider(duplicate).is_err());
    assert!(
        kinds
            .register_provider(fixture("offline", "offline").with_action(
                "setup",
                "Run a fixture",
                handler
            ))
            .is_ok()
    );
}

#[tokio::test]
async fn configured_login_binds_the_exact_account_and_releases_cancelled_flows() {
    let mut kinds = ProviderKinds::default();
    kinds
        .register_provider(fixture("offline", "offline").with_interactive_login(
            |id, settings, mut flow| async move {
                assert_eq!(id, ProviderId::new("offline", "two"));
                assert_eq!(settings, json!({"fixture": 2}));
                flow.show_url("https://example.invalid/authorize")?;
                assert_eq!(flow.manual_input().await?.as_deref(), Some("fixture-code"));
                Ok(())
            },
        ))
        .unwrap();
    let config = Config {
        providers: serde_json::from_value(
            json!({"offline": {"one": {"fixture": 1}, "two": {"fixture": 2}}}),
        )
        .unwrap(),
        ..Config::default()
    };
    let providers = kinds.instances(&config).unwrap();
    let logins = kinds
        .interactive_logins(&config, &providers)
        .unwrap()
        .unwrap();
    let id = ProviderId::new("offline", "two");
    assert!(logins.supports(&id));
    assert!(!logins.supports(&ProviderId::default_instance("offline")));
    let (url, link) = tokio::sync::oneshot::channel();
    let (_manual, code) = tokio::sync::oneshot::channel();
    let pending = tokio::spawn(logins.login(&id, url, code));
    assert_eq!(link.await.unwrap(), "https://example.invalid/authorize");
    let (url, _link) = tokio::sync::oneshot::channel();
    let (_manual, code) = tokio::sync::oneshot::channel();
    assert!(
        logins
            .login(&id, url, code)
            .await
            .unwrap_err()
            .to_string()
            .contains("already signing in")
    );
    pending.abort();
    let _ = pending.await;
    let (url, link) = tokio::sync::oneshot::channel();
    let (manual, code) = tokio::sync::oneshot::channel();
    let login = tokio::spawn(logins.login(&id, url, code));
    assert_eq!(link.await.unwrap(), "https://example.invalid/authorize");
    manual.send("fixture-code".into()).unwrap();
    login.await.unwrap().unwrap();
}

#[tokio::test]
async fn direct_interactive_login_errors_cannot_expose_url_or_manual_input() {
    const URL: &str = "https://example.invalid/authorize?code=private-url";
    let mut kinds = ProviderKinds::default();
    kinds
        .register_provider(
            fixture("offline", "offline")
                .with_default_instance()
                .with_interactive_login(|_, _, mut flow| async move {
                    flow.show_url(URL)?;
                    let code = flow.manual_input().await?.unwrap();
                    bail!("unsafe provider diagnostic: {URL}, {code}");
                }),
        )
        .unwrap();
    let config = Config::default();
    let providers = kinds.instances(&config).unwrap();
    let logins = kinds
        .interactive_logins(&config, &providers)
        .unwrap()
        .unwrap();
    let (url, link) = tokio::sync::oneshot::channel();
    let (manual, code) = tokio::sync::oneshot::channel();
    let login = tokio::spawn(logins.login(&ProviderId::default_instance("offline"), url, code));
    assert_eq!(link.await.unwrap(), URL);
    manual.send("private-manual-code".into()).unwrap();
    let error = login.await.unwrap().unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "provider `offline/default` sign-in failed"
    );
}
