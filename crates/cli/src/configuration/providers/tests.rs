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
    let mut extensions = Extensions::default();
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
    assert_eq!(providers.names().len(), 6);
    assert!(
        providers
            .get(&ProviderId::default_instance("offline"))
            .is_some()
    );
}

#[test]
fn implicit_extension_default_is_suppressed_by_an_explicit_empty_map() {
    let mut extensions = Extensions::default();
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

#[test]
fn a_factory_cannot_supply_another_kinds_instance() {
    let mut extensions = Extensions::default();
    extensions
        .register_provider(fixture("offline", "anthropic").with_default_instance())
        .unwrap();
    let error = extensions.instances(&Config::default()).err().unwrap();
    assert_eq!(
        error.to_string(),
        "provider `offline/default` factory returned kind `anthropic`"
    );
}
