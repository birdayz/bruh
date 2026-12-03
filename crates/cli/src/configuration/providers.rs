//! Startup composition of independently configured provider instances.
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bruh_config::Config;
use bruh_core::provider::{Instance, Provider, ProviderId, Providers};
use serde::de::DeserializeOwned;

const KINDS: &[&str] = &[
    "anthropic",
    "kimi-code",
    "google-ai-ultra",
    "gemini",
    "openai-compat",
];

fn decode<T: DeserializeOwned>(value: &serde_json::Value) -> Result<T> {
    let value = if value.is_null() {
        serde_json::json!({})
    } else {
        value.clone()
    };
    Ok(serde_json::from_value(value)?)
}

/// Resolve settings for an exact instance, including an omitted kind's default.
/// In particular, never substitute another account when a named instance is gone.
pub(crate) fn settings<T: DeserializeOwned + Default>(
    config: &Config,
    id: &ProviderId,
) -> Result<T> {
    id.validate()?;
    match config.providers.get(&id.kind) {
        Some(instances) => {
            let value = instances
                .get(&id.name)
                .with_context(|| format!("provider `{id}` is not configured"))?;
            decode(&serde_json::to_value(value)?)
                .with_context(|| format!("invalid providers.{}.{} settings", id.kind, id.name))
        }
        None if id.name == "default" && KINDS.contains(&id.kind.as_str()) => Ok(T::default()),
        None => bail!("provider `{id}` is not configured"),
    }
}

fn build(kind: &str, value: &serde_json::Value) -> Result<Arc<dyn Provider>> {
    Ok(match kind {
        "anthropic" => Arc::new(bruh_anthropic::Anthropic::from_settings(decode(value)?)?),
        "kimi-code" => Arc::new(bruh_kimi_code::KimiCode::from_settings(decode(value)?)?),
        "google-ai-ultra" => Arc::new(bruh_google_ai::GoogleAi::plan_from_settings(decode(
            value,
        )?)?),
        "gemini" => Arc::new(bruh_google_ai::GoogleAi::api_key_from_settings(decode(
            value,
        )?)?),
        "openai-compat" => Arc::new(bruh_openai_compat::OpenAiCompat::from_settings(decode(
            value,
        )?)?),
        _ => bail!(
            "unknown provider type `{kind}` (have: {})",
            KINDS.join(", ")
        ),
    })
}

pub(crate) fn registry(config: &Config) -> Result<Providers> {
    for kind in config.providers.keys() {
        anyhow::ensure!(
            KINDS.contains(&kind.as_str()),
            "unknown provider type `{kind}` (have: {})",
            KINDS.join(", ")
        );
    }
    let mut registry = Providers::new();
    for kind in KINDS {
        match config.providers.get(*kind) {
            Some(instances) => {
                for (name, value) in instances {
                    let id = ProviderId::new(*kind, name);
                    id.validate()?;
                    let provider = build(kind, &serde_json::to_value(value)?)
                        .with_context(|| format!("invalid providers.{kind}.{name} settings"))?;
                    registry.register(Arc::new(Instance::new(name.clone(), provider)));
                }
            }
            None => {
                registry.register(build(kind, &serde_json::Value::Null)?);
            }
        }
    }
    Ok(registry)
}
