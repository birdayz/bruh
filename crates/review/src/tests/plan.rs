use bruh_core::provider::ProviderId;
use serde_json::json;

use crate::ModelChoice;

#[test]
fn model_choices_round_trip_named_provider_instances() {
    let model = ModelChoice {
        provider: ProviderId::new("family", "account-1"),
        model: "review-model".into(),
        effort: Some("high".into()),
    };
    let encoded = serde_json::to_value(&model).unwrap();
    assert_eq!(
        encoded,
        json!({
            "provider": {"type": "family", "name": "account-1"},
            "model": "review-model",
            "effort": "high"
        })
    );
    assert_eq!(
        serde_json::from_value::<ModelChoice>(encoded).unwrap(),
        model
    );
    assert_eq!(model.label(), "family/account-1/review-model high");
    let other = ModelChoice {
        provider: ProviderId::new("family", "account-2"),
        effort: None,
        ..model.clone()
    };
    assert_eq!(other.label(), "family/account-2/review-model");
    assert_ne!(model.provider, other.provider);
}

#[test]
fn model_choices_refuse_string_or_incomplete_provider_metadata() {
    for provider in [
        json!("family"),
        json!("family/account-1"),
        json!({"type": "family"}),
        json!({"name": "account-1"}),
        json!({"kind": "family", "name": "account-1"}),
        json!({"type": "family", "name": "account-1", "extra": true}),
    ] {
        let encoded = json!({"provider": provider, "model": "review-model"});
        assert!(
            serde_json::from_value::<ModelChoice>(encoded.clone()).is_err(),
            "{encoded}"
        );
    }
}
