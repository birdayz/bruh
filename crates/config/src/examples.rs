//! Check the copyable files and the commented reference fragments without
//! starting a daemon, any tool servers, or any model providers.
use std::collections::BTreeSet;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde_yaml::Value;

use super::{Config, HighlightFields};
use crate::example_fragments::reference_fragments;
use crate::{ConfigHub, FileLoader};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/examples/config");
const PROBE: &str = "__bruh_config_docs_probe";
const UNDOCUMENTED: &[&str] = &[
    "computers",                             // Removed; old values are ignored.
    "script.cpu_time_ms",                    // Retired; there is no CPU budget.
    "computer_providers.*.substrate.sizing", // Recorded by the provisioner; not a template setting.
];

async fn load(path: &Path) -> Config {
    let loader = FileLoader::yaml(path);
    let started = ConfigHub::start_validated(loader.clone(), crate::validate).await;
    if let Err(error) = &started {
        loader.close().await;
        panic!("{}: {error}", path.display());
    }
    let hub = started.unwrap();
    let config = hub.handle().current().value.as_ref().clone();
    hub.close().await;
    loader.close().await;
    // These two pure checks are also run by the daemon's component factories.
    config
        .compaction
        .validate()
        .unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
    config
        .tools
        .validate()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    config
}

fn reference_text() -> String {
    std::fs::read_to_string(Path::new(DIR).join("reference.yaml")).unwrap()
}

fn reference() -> Vec<Value> {
    let text = reference_text();
    std::iter::once(serde_yaml::from_str(&text).unwrap())
        .chain(
            reference_fragments(&text)
                .iter()
                .map(|example| serde_yaml::from_str(example).unwrap()),
        )
        .collect()
}

#[tokio::test]
async fn shipped_config_examples_pass_the_daemon_loader() {
    let dir = Path::new(DIR);
    for linked in [
        "minimal.yaml",
        "providers.yaml",
        "compaction.yaml",
        "tools-and-script.yaml",
        "mcp.yaml",
        "reference.yaml",
    ] {
        assert!(
            dir.join(linked).is_file(),
            "missing linked example {linked}"
        );
    }
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("yaml" | "yml")
        ) {
            let config = load(&path).await;
            match path.file_name().and_then(|name| name.to_str()) {
                Some("reference.yaml") => assert_eq!(
                    config,
                    Config::default(),
                    "the active reference document shows only defaults"
                ),
                Some("compaction.yaml") => assert_recipe_defaults(&config.compaction),
                _ => {}
            }
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let mut found_docker_snapshot_source = false;
    for (n, example) in reference_fragments(&reference_text()).iter().enumerate() {
        let path = tmp.path().join(format!("reference-example-{}.yaml", n + 1));
        std::fs::write(&path, example).unwrap();
        found_docker_snapshot_source |= assert_fresh_compute_examples(&load(&path).await);
    }
    assert!(
        found_docker_snapshot_source,
        "missing example-docker snapshot source"
    );
}

fn assert_fresh_compute_examples(config: &Config) -> bool {
    use bruh_computers::ConfiguredProvider::*;

    let mut found_docker_snapshot_source = false;
    for (name, provider) in &config.computer_providers {
        match provider {
            Docker { docker } => {
                assert!(
                    docker.snapshot.is_none(),
                    "{name}: create without a pinned snapshot"
                );
                if name == "example-docker" {
                    let filesystem = serde_yaml::to_value(&docker.filesystem).unwrap();
                    assert_eq!(
                        filesystem["type"].as_str(),
                        Some("image"),
                        "{name}: capture requires image-backed storage"
                    );
                    found_docker_snapshot_source = true;
                }
            }
            Substrate { substrate } => assert!(
                substrate.snapshot.is_none() && substrate.sizing.is_none(),
                "{name}: leave recorded values unset in the template"
            ),
            Gce { gce } => {
                assert_eq!(
                    gce.image,
                    format!("projects/{}/global/images/family/bruh-sandbox", gce.project),
                    "{name}: use the image built with the guest daemon"
                );
                assert!(
                    gce.snapshot.is_none()
                        && gce.disk_bytes.is_none()
                        && gce.cpu_millis.is_none()
                        && gce.memory_bytes.is_none(),
                    "{name}: leave recorded values unset in the template"
                );
                assert!(
                    gce.iap
                        && (gce.ssh_source_ranges.is_empty()
                            || gce
                                .ssh_source_ranges
                                .iter()
                                .any(|range| range == "35.235.240.0/20")),
                    "{name}: allow the IAP SSH route"
                );
            }
            Ssh { .. } | SandboxHost { .. } => {}
        }
    }
    found_docker_snapshot_source
}

fn assert_recipe_defaults(recipe: &bruh_core::compaction::Config) {
    use bruh_core::compaction::{Config, MaskSettings, TailSettings};
    use bruh_core::provider::ProviderId;

    let provider = ProviderId::default_instance("example");
    assert_eq!(
        recipe.triggers().resolve(&provider, "example"),
        Config::default().triggers().resolve(&provider, "example")
    );
    let mask = recipe.strategies.mask.unwrap();
    let default_mask = MaskSettings::default();
    assert_eq!(mask.min_freed_percent, default_mask.min_freed_percent);
    let fallback = mask.fallback.unwrap();
    let default_fallback = default_mask.fallback.unwrap();
    assert_eq!(fallback.strategy, default_fallback.strategy);
    assert_eq!(fallback.summary.chars, default_fallback.summary.chars);
    assert_eq!(recipe.checkpoint.tail, Some(Some(TailSettings::default())));
}

#[derive(Default)]
struct Coverage {
    expected: BTreeSet<String>,
    seen: BTreeSet<String>,
    // These branches have no configured instance in the defaults document.
    mappings: BTreeSet<String>,
}

fn choices<'a>(error: &'a str, kind: &str) -> impl Iterator<Item = &'a str> {
    let marker = format!("unknown {kind} `{PROBE}`");
    error
        .split_once(&marker)
        .into_iter()
        .flat_map(|(_, names)| names.split('`').skip(1).step_by(2))
}

fn variant(scope: &str, tag: &str) -> String {
    format!("{scope} (type: {tag})")
}

fn child(scope: &str, key: &str) -> String {
    if scope.is_empty() {
        key.into()
    } else {
        format!("{scope}.{key}")
    }
}

impl Coverage {
    fn walk<T: DeserializeOwned>(&mut self, value: &Value, name: &str) {
        let mut candidate = value.clone();
        self.at::<T>(&mut candidate, value, name, &mut Vec::new());
    }

    fn at<T: DeserializeOwned>(
        &mut self,
        candidate: &mut Value,
        original: &Value,
        name: &str,
        keys: &mut Vec<Value>,
    ) {
        // The global and override blocks use the same Rust types.
        let name = match name {
            "compaction.overrides[].strategies" => "compaction.strategies",
            "compaction.overrides[].checkpoint" => "compaction.checkpoint",
            _ => name,
        };
        if UNDOCUMENTED.contains(&name) || name == "providers.*.*" {
            return;
        }
        // Probe the real serde decoder with a deliberately unknown field. A
        // deny_unknown_fields struct reports its complete list of wire names
        // (including unset/skipped fields), not just what it serialized.
        if original.is_mapping() || original.is_null() {
            let mut probe = original.as_mapping().cloned().unwrap_or_default();
            probe.insert(PROBE.into(), Value::Null);
            *node_at(candidate, keys) = Value::Mapping(probe);
            let error = serde_yaml::from_value::<T>(candidate.clone())
                .err()
                .map(|error| error.to_string());
            *node_at(candidate, keys) = original.clone();
            if let Some(error) = error {
                self.expected
                    .extend(choices(&error, "field").map(|key| child(name, key)));
            }
        }
        if let Some(map) = original.as_mapping() {
            self.mappings.insert(name.into());
            if let Some(tag) = original["type"].as_str() {
                self.seen.insert(variant(name, tag));
                let mut probe = map.clone();
                probe.insert("type".into(), PROBE.into());
                *node_at(candidate, keys) = Value::Mapping(probe);
                if let Err(error) = serde_yaml::from_value::<T>(candidate.clone()) {
                    self.expected.extend(
                        choices(&error.to_string(), "variant").map(|tag| variant(name, tag)),
                    );
                }
                *node_at(candidate, keys) = original.clone();
            }
            let named_entries = matches!(
                name,
                "providers"
                    | "providers.*"
                    | "mcp.servers"
                    | "computer_providers"
                    | "secrets.vaults"
                    | "palette.syntax.highlights"
                    | "mcp.servers.*.stdio.env"
                    | "mcp.servers.*.http.headers"
            );
            for (key, value) in map {
                let key_name = if named_entries {
                    "*"
                } else {
                    key.as_str().unwrap()
                };
                let name = child(name, key_name);
                self.seen.insert(name.clone());
                keys.push(key.clone());
                self.at::<T>(candidate, value, &name, keys);
                keys.pop();
            }
        } else if let Some(items) = original.as_sequence() {
            for (n, value) in items.iter().enumerate() {
                keys.push(n.into());
                self.at::<T>(candidate, value, &format!("{name}[]"), keys);
                keys.pop();
            }
        }
    }

    fn variants(&mut self, doc: &Value) {
        // Serde's untagged enum hides the selected variant's error. Probe
        // the actual typed payload instead. An enum variant added here
        // requires a corresponding match arm.
        if let Some(providers) = doc["computer_providers"].as_mapping() {
            for entry in providers.values() {
                use bruh_computers::ConfiguredProvider::*;
                let provider = serde_yaml::from_value(entry.clone()).unwrap();
                match provider {
                    Ssh { ssh } => self.payload(&ssh, entry, "ssh"),
                    Docker { docker } => self.payload(&docker, entry, "docker"),
                    Substrate { substrate } => self.payload(&substrate, entry, "substrate"),
                    SandboxHost { sandbox_host } => {
                        self.payload(&sandbox_host, entry, "sandbox_host")
                    }
                    Gce { gce } => self.payload(&gce, entry, "gce"),
                }
            }
        }
        if let Some(highlights) = doc["palette"]["syntax"]["highlights"].as_mapping() {
            for highlight in highlights.values().filter(|value| value.is_mapping()) {
                self.walk::<HighlightFields>(highlight, "palette.syntax.highlights.*");
            }
        }
    }

    fn payload<T: DeserializeOwned>(&mut self, _: &T, entry: &Value, key: &str) {
        self.walk::<T>(&entry[key], &format!("computer_providers.*.{key}"));
    }
}

fn node_at<'a>(mut value: &'a mut Value, keys: &[Value]) -> &'a mut Value {
    for key in keys {
        value = if value.is_sequence() {
            value
                .get_mut(usize::try_from(key.as_u64().unwrap()).unwrap())
                .unwrap()
        } else {
            value.get_mut(key).unwrap()
        };
    }
    value
}

fn check_coverage(docs: &[Value]) -> Vec<String> {
    let mut coverage = Coverage::default();
    for example in docs {
        coverage.walk::<Config>(example, "");
        coverage.variants(example);
    }
    let mut missing: Vec<_> = coverage
        .expected
        .difference(&coverage.seen)
        .filter(|path| !UNDOCUMENTED.contains(&path.as_str()))
        .cloned()
        .collect();
    // Require at least one mapping per optional, dynamic, or tagged branch;
    // a bare null or empty container cannot witness its nested settings.
    for witness in [
        "selection.provider",
        "compaction.overrides[].provider",
        "compaction.strategies.summary",
        "compaction.strategies.chunked",
        "compaction.strategies.mask.fallback.summary",
        "compaction.checkpoint.tail",
        "compaction.checkpoint.reattach",
        "speech.server",
        "mcp.servers.*.stdio",
        "mcp.servers.*.http",
        "secrets.vaults.*",
        "palette.syntax.highlights.*",
        "computer_providers.*.ssh",
        "computer_providers.*.docker",
        "computer_providers.*.gce",
        "computer_providers.*.substrate",
        "computer_providers.*.sandbox_host",
    ] {
        if !coverage.mappings.contains(witness) {
            missing.push(format!("{witness} (no mapping example)"));
        }
    }
    missing
}

#[test]
fn reference_shows_effective_defaults_for_optional_blocks() {
    use bruh_core::compaction;
    use bruh_core::provider::ProviderId;

    let docs = reference();
    let doc = docs
        .iter()
        .find(|doc| doc["compaction"]["strategies"]["summary"].is_mapping())
        .unwrap();
    let shown: compaction::Config = serde_yaml::from_value(doc["compaction"].clone()).unwrap();
    let defaults = compaction::Config::default();
    let provider = ProviderId::default_instance("example");
    assert_eq!(
        shown.triggers().resolve(&provider, "example"),
        defaults.triggers().resolve(&provider, "example")
    );
    assert_eq!(
        shown.strategies.summary,
        Some(compaction::SummarySettings::default())
    );
    assert_eq!(
        shown.strategies.chunked,
        Some(compaction::SummarySettings::default())
    );
    assert_eq!(
        shown.strategies.mask,
        Some(compaction::MaskSettings::default())
    );
    assert_eq!(
        shown.checkpoint.tail,
        Some(Some(compaction::TailSettings::default()))
    );
    assert_eq!(
        shown.checkpoint.reattach,
        Some(Some(compaction::ReattachSettings::default()))
    );

    let speech = docs
        .iter()
        .find(|doc| doc["speech"]["server"]["api_key_env"].is_string())
        .unwrap();
    assert_explicit_default::<super::SpeechServer>(&speech["speech"]["server"], "model");

    let gce = docs
        .iter()
        .find_map(|doc| doc["computer_providers"].get("example-gce-adc"))
        .unwrap();
    let mut implicit = gce.clone();
    assert!(
        implicit["gce"]
            .as_mapping_mut()
            .unwrap()
            .remove("credentials")
            .is_some()
    );
    assert_eq!(
        serde_yaml::from_value::<bruh_computers::ConfiguredProvider>(gce.clone()).unwrap(),
        serde_yaml::from_value::<bruh_computers::ConfiguredProvider>(implicit).unwrap(),
    );
}

fn assert_explicit_default<T: DeserializeOwned + std::fmt::Debug + PartialEq>(
    value: &Value,
    key: &str,
) {
    let mut implicit = value.clone();
    assert!(implicit.as_mapping_mut().unwrap().remove(key).is_some());
    assert_eq!(
        serde_yaml::from_value::<T>(value.clone()).unwrap(),
        serde_yaml::from_value::<T>(implicit).unwrap()
    );
}

#[test]
fn reference_covers_configuration_fields() {
    let mut docs = reference();
    let missing = check_coverage(&docs);
    assert!(
        missing.is_empty(),
        "missing configuration documentation:\n{}",
        missing.join("\n")
    );

    // A field skipped when it has its default must still be documented.
    for doc in &mut docs {
        if let Some(map) = doc.get_mut("tools").and_then(Value::as_mapping_mut) {
            map.remove("one_shot");
        }
    }
    assert!(check_coverage(&docs).contains(&"tools.one_shot".to_string()));
}
