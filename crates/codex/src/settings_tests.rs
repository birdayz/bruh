use super::*;

#[test]
fn settings_defaults_preserve_the_existing_constructor() {
    let settings: Settings = serde_json::from_str("{}").unwrap();
    assert!(settings.auth_path.is_none());
    let provider = Codex::from_settings(settings).unwrap();
    assert_eq!(provider.client_backend(), ClientBackend::Native);
    assert_eq!(provider.transport(), TransportMode::Auto);
    assert_eq!(provider.auth_path, auth::default_path());
    assert_eq!(provider.default_model, DEFAULT_MODEL);
}

#[test]
fn settings_validate_paths_fields_and_transport() {
    for path in ["", ".", "auth.json", "../auth.json", "~/auth.json"] {
        let settings = Settings {
            auth_path: Some(path.into()),
            ..Settings::default()
        };
        assert!(Codex::from_settings(settings).is_err(), "{path:?}");
    }
    for value in [
        serde_json::json!({"unknown": true}),
        serde_json::json!({"auth_path": 5}),
        serde_json::json!({"client": "unknown"}),
    ] {
        assert!(serde_json::from_value::<Settings>(value).is_err());
    }
    assert!(
        Codex::from_settings(Settings {
            transport: TransportMode::Websocket,
            ..Settings::default()
        })
        .is_err()
    );
    let provider = Codex::from_settings(Settings {
        client: ClientBackend::Upstream,
        transport: TransportMode::Websocket,
        ..Settings::default()
    })
    .unwrap();
    assert_eq!(provider.client_backend(), ClientBackend::Upstream);
    assert_eq!(provider.transport(), TransportMode::Websocket);
}

#[test]
fn explicit_settings_keep_credential_files_separate_and_load_lazily() {
    let dir = tempfile::tempdir().unwrap();
    let first_path = dir.path().join("first.json");
    let second_path = dir.path().join("second.json");
    let build = |path: &std::path::Path| {
        Codex::from_settings(
            serde_json::from_value(serde_json::json!({"auth_path": path})).unwrap(),
        )
        .unwrap()
    };
    let first = build(&first_path);
    let second = build(&second_path);
    assert!(first.auth().is_err());
    assert!(second.auth().is_err());
    for (path, token, account) in [
        (&first_path, "first-fixture-token", "first-fixture-account"),
        (
            &second_path,
            "second-fixture-token",
            "second-fixture-account",
        ),
    ] {
        std::fs::write(
            path,
            serde_json::to_vec(&serde_json::json!({"tokens": {
                "access_token": token,
                "account_id": account
            }}))
            .unwrap(),
        )
        .unwrap();
    }
    assert_eq!(first.auth().unwrap().access_token, "first-fixture-token");
    assert_eq!(first.auth().unwrap().account_id, "first-fixture-account");
    assert_eq!(second.auth().unwrap().access_token, "second-fixture-token");
    assert_eq!(second.auth().unwrap().account_id, "second-fixture-account");
    std::fs::remove_file(first_path).unwrap();
    assert!(first.auth().is_err());
    assert_eq!(second.auth().unwrap().access_token, "second-fixture-token");
}
