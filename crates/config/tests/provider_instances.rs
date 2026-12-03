use std::collections::BTreeMap;
use std::sync::{Arc, Barrier};

use bruh_config::{
    Config, ConfigOrigin, Selection, forget_sandbox, load, load_sandboxes, reserve_sandbox,
    save_mcp_enabled, save_selection, validate,
};
use bruh_core::provider::ProviderId;
use serde_yaml::Value;

const NAMED_PROVIDERS: &str = r#"
providers:
  future-v2:
    account_1:
      auth_path: /private/account-1.json
      unknown_settings:
        nested: {enabled: true, retries: 3}
        choices: [null, false, 12, 'quoted string']
    account-2:
    empty: {}
  anthropic: {}
"#;

fn checked(yaml: &str) -> anyhow::Result<Config> {
    Ok(validate(
        serde_yaml::from_str(yaml)?,
        &ConfigOrigin::detached(),
    )?)
}

#[test]
fn omitted_provider_types_and_explicit_empty_maps_remain_distinct() {
    for yaml in ["version: 1\n", "providers: {}\n"] {
        let config = checked(yaml).unwrap();
        assert!(config.providers.is_empty());
        assert_eq!(config.providers, Config::default().providers);
    }

    let config = checked("providers: {anthropic: {}}\n").unwrap();
    assert!(config.providers["anthropic"].is_empty());
    let serialized = serde_yaml::to_string(&config).unwrap();
    assert_eq!(checked(&serialized).unwrap(), config);
    assert!(
        checked(&serialized)
            .unwrap()
            .providers
            .contains_key("anthropic")
    );
}

#[test]
fn named_settings_and_structured_selection_round_trip_without_interpretation() {
    let yaml = format!(
        "{NAMED_PROVIDERS}\nselection:\n  provider: {{type: future-v2, name: account_1}}\n  model: model-1\n  effort: high\n"
    );
    let config = checked(&yaml).unwrap();
    let instances = &config.providers["future-v2"];
    assert_eq!(instances.len(), 3);
    assert_eq!(instances["account-2"], Value::Null);
    assert_eq!(instances["empty"], Value::Mapping(Default::default()));
    assert_eq!(
        config.selection.as_ref().unwrap().provider,
        ProviderId::new("future-v2", "account_1")
    );

    let serialized = serde_yaml::to_string(&config).unwrap();
    let value: Value = serde_yaml::from_str(&serialized).unwrap();
    assert_eq!(value["selection"]["provider"]["type"], "future-v2");
    assert_eq!(value["selection"]["provider"]["name"], "account_1");
    assert_eq!(checked(&serialized).unwrap(), config);
}

#[test]
fn instance_settings_must_be_objects_or_null() {
    for settings in [
        "true", "false", "12", "1.5", "'text'", "[]", "[{}]", "!tag {}",
    ] {
        let yaml = format!("providers: {{future: {{account: {settings}}}}}\n");
        let config: Config = serde_yaml::from_str(&yaml).unwrap();
        let error = validate(config, &ConfigOrigin::detached()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("settings must be an object or null"),
            "{settings}: {error}"
        );
    }
    for settings in ["{}", "null", "~"] {
        checked(&format!("providers: {{future: {{account: {settings}}}}}\n")).unwrap();
    }
}

#[test]
fn malformed_and_old_flat_provider_shapes_are_rejected() {
    for yaml in [
        "providers: null",
        "providers: []",
        "providers: {anthropic: null}",
        "providers: {anthropic: []}",
        "providers: {anthropic: native}",
        "providers: {anthropic: {client: native}}",
        "providers: {anthropic: {transport: auto}}",
        "providers: {claude-code: {executable: /usr/bin/claude}}",
        "providers: {openai-compatible: {base_url: 'https://example.test'}}",
    ] {
        assert!(
            checked(yaml).is_err(),
            "accepted malformed providers: {yaml}"
        );
    }
}

#[test]
fn provider_type_and_instance_names_use_nonempty_ascii_identifiers() {
    for invalid in [
        "",
        "has space",
        "has/slash",
        "has.dot",
        "ümlaut",
        "has\nnewline",
    ] {
        let mut config = Config::default();
        config.providers.insert(invalid.into(), BTreeMap::new());
        assert!(
            validate(config, &ConfigOrigin::detached()).is_err(),
            "accepted invalid type: {invalid:?}"
        );

        let mut config = Config::default();
        config.providers.insert(
            "future".into(),
            BTreeMap::from([(invalid.into(), Value::Null)]),
        );
        assert!(
            validate(config, &ConfigOrigin::detached()).is_err(),
            "accepted invalid instance name: {invalid:?}"
        );
    }
    checked("providers: {Future_v2-3: {Account_1-A: {}}}").unwrap();
}

#[test]
fn selection_requires_a_structured_valid_provider_identity() {
    for provider in [
        "anthropic",
        "anthropic/default",
        "{}",
        "{type: anthropic}",
        "{name: default}",
        "{type: anthropic, name: default, extra: true}",
        "{type: '', name: default}",
        "{type: anthropic, name: ''}",
        "{type: anthropic, name: has/slash}",
        "{type: anthropic, name: has.dot}",
        "{type: anthropic, name: ümlaut}",
        "null",
    ] {
        let yaml = format!("selection: {{provider: {provider}, model: model-1}}\n");
        assert!(
            checked(&yaml).is_err(),
            "accepted invalid selection: {yaml}"
        );
    }

    for provider in [
        ProviderId::new("", "default"),
        ProviderId::new("anthropic", "has space"),
    ] {
        let config = Config {
            selection: Some(Selection {
                provider,
                model: "model-1".into(),
                effort: None,
            }),
            ..Default::default()
        };
        assert!(validate(config, &ConfigOrigin::detached()).is_err());
    }
}

#[test]
fn malformed_provider_files_are_never_overwritten_by_picker_or_toggle_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    for malformed in [
        "providers: {anthropic: {client: native}}",
        "providers: {anthropic: {work: [unexpected]}}",
        "providers: {'bad/type': {}}",
        "providers: {anthropic: {'bad name': {}}}",
        "selection: {provider: anthropic, model: model-1}",
    ] {
        let yaml = format!(
            "{malformed}\nmcp:\n  servers:\n    docs:\n      stdio: {{command: fixture-server}}\ncomputer_providers:\n  workstation:\n    docker: {{context: fixture}}\n"
        );
        std::fs::write(&path, &yaml).unwrap();
        assert!(load(&path).is_err(), "loaded malformed config: {malformed}");
        assert!(
            save_selection(
                &path,
                Selection {
                    provider: ProviderId::default_instance("anthropic"),
                    model: "model-2".into(),
                    effort: None,
                },
            )
            .is_err()
        );
        assert!(save_mcp_enabled(&path, "docs", false).is_err());
        assert!(reserve_sandbox(&path, "dev", "workstation").is_err());
        assert!(!bruh_config::sandboxes_path(&path).exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), yaml);
    }
}

#[test]
fn invalid_new_selection_id_never_rewrites_valid_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, NAMED_PROVIDERS).unwrap();
    for provider in [
        ProviderId::new("", "default"),
        ProviderId::new("future-v2", "bad/name"),
    ] {
        assert!(
            save_selection(
                &path,
                Selection {
                    provider,
                    model: "model-2".into(),
                    effort: None,
                },
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), NAMED_PROVIDERS);
    }
}

#[test]
fn concurrent_selection_and_toggle_writes_preserve_all_named_settings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        format!(
            "{NAMED_PROVIDERS}\npalette:\n  status:\n    background: '#010203'\nmcp:\n  servers:\n    docs:\n      stdio: {{command: fixture-server}}\ncomputer_providers:\n  workstation:\n    docker: {{context: fixture}}\n"
        ),
    )
    .unwrap();
    let before = load(&path).unwrap();
    let start = Arc::new(Barrier::new(3));
    let workers: Vec<_> = (0..3)
        .map(|worker| {
            let path = path.clone();
            let start = Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                for iteration in 0..8 {
                    match worker {
                        0 => save_selection(
                            &path,
                            Selection {
                                provider: ProviderId::new(
                                    "future-v2",
                                    if iteration % 2 == 0 {
                                        "account_1"
                                    } else {
                                        "account-2"
                                    },
                                ),
                                model: format!("model-{iteration}"),
                                effort: Some("high".into()),
                            },
                        ),
                        1 => save_mcp_enabled(&path, "docs", iteration % 2 == 0),
                        _ => {
                            // Sandbox records share the config write lock.
                            let sandbox = reserve_sandbox(&path, "dev", "workstation").unwrap();
                            if iteration < 7 {
                                forget_sandbox(&path, "dev", &sandbox).unwrap();
                            }
                            Ok(())
                        }
                    }
                    .unwrap();
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }

    let after = load(&path).unwrap();
    assert_eq!(after.providers, before.providers);
    assert_eq!(after.palette, before.palette);
    assert!(!after.mcp.servers["docs"].enabled);
    assert_eq!(after.computer_providers, before.computer_providers);
    assert!(load_sandboxes(&path).unwrap().contains_key("dev"));
    let selection = after.selection.as_ref().unwrap();
    assert_eq!(
        selection.provider,
        ProviderId::new("future-v2", "account-2")
    );
    assert_eq!(selection.model, "model-7");
    validate(after, &ConfigOrigin::rooted(dir.path())).unwrap();
}
