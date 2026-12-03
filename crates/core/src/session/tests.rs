use super::*;

#[test]
fn session_metadata_round_trips_distinct_instances_as_structured_pairs() {
    let mut identities = Vec::new();
    for name in ["first", "second"] {
        let meta = Meta {
            provider: ProviderId::new("family", name),
            model: "shared-model".into(),
            cwd: "/tmp".into(),
        };
        let saved = serde_json::to_value(&meta).unwrap();
        assert_eq!(
            saved["provider"],
            serde_json::json!({"type": "family", "name": name})
        );
        let loaded: Meta = serde_json::from_value(saved).unwrap();
        assert_eq!(loaded.provider, meta.provider);
        identities.push(loaded.provider);
    }
    assert_ne!(identities[0], identities[1]);
    for provider in ["family", "family/first"] {
        assert!(
            serde_json::from_value::<Meta>(serde_json::json!({
                "provider": provider,
                "model": "shared-model",
                "cwd": "/tmp",
            }))
            .is_err(),
            "accepted flattened provider identity {provider:?}"
        );
    }
}

#[test]
fn auxiliary_diagnostics_preserve_provider_instance_identity() {
    let call = AuxiliaryCall {
        purpose: "test".into(),
        provider: ProviderId::new("family", "second"),
        model: "shared-model".into(),
        system_bytes: 0,
        request: ItemShape::default(),
        elapsed_ms: 1,
        outcome: AuxiliaryOutcome::Failed {
            error: "cancelled".into(),
        },
    };
    let saved = serde_json::to_value(&call).unwrap();
    assert_eq!(
        saved["provider"],
        serde_json::json!({"type": "family", "name": "second"})
    );
    assert_eq!(
        serde_json::from_value::<AuxiliaryCall>(saved).unwrap(),
        call
    );
}
