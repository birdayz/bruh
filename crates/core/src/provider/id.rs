//! Structured provider selection identity, separate from leaf-owned wire tags.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// The instance name of an unwrapped compiled provider.
const DEFAULT_NAME: &str = "default";

/// A selectable instance of a compiled provider implementation.
///
/// Both components participate in identity. The slash-separated [`fmt::Display`]
/// form is for people and CLI input; registries and serialized metadata retain
/// the structured pair rather than a flattened string key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct ProviderId {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
}

impl ProviderId {
    pub fn new(kind: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
        }
    }

    /// The identity an unwrapped compiled provider exposes.
    pub fn default_instance(kind: impl Into<String>) -> Self {
        Self::new(kind, DEFAULT_NAME)
    }

    /// Whether this is its type's `default` instance.
    pub fn is_default(&self) -> bool {
        self.name == DEFAULT_NAME
    }

    /// The short form frontends show people: the type alone for the `default`
    /// instance, otherwise `type/name`. Every other label has a separator, so
    /// it stays unambiguous, but unlike [`fmt::Display`] it is not CLI input.
    pub fn label(&self) -> String {
        if self.is_default() {
            self.kind.clone()
        } else {
            self.to_string()
        }
    }

    /// Check the shared type/name grammar without normalizing either component.
    /// Constructors remain infallible; external/configuration input validates
    /// before use. Parsing and deserialization always apply this check.
    pub fn validate(&self) -> anyhow::Result<()> {
        for (component, value) in [("type", &self.kind), ("name", &self.name)] {
            anyhow::ensure!(
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')),
                "provider {component} must be nonempty ASCII letters, digits, underscores or hyphens"
            );
        }
        Ok(())
    }
}

impl<'de> Deserialize<'de> for ProviderId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            #[serde(rename = "type")]
            kind: String,
            name: String,
        }

        struct Object;

        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = ProviderId;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a provider object with type and name")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let fields =
                    Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                let id = ProviderId::new(fields.kind, fields.name);
                id.validate().map_err(serde::de::Error::custom)?;
                Ok(id)
            }
        }

        deserializer.deserialize_map(Object)
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.kind, self.name)
    }
}

impl FromStr for ProviderId {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (kind, name) = value.split_once('/').ok_or_else(|| {
            anyhow::anyhow!("provider must be a type/name pair, not an unqualified type")
        })?;
        let id = Self::new(kind, name);
        id.validate()?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeSet, HashSet};

    #[test]
    fn serialization_retains_both_components_as_an_object() {
        let id = ProviderId::new("family", "account-1");
        let encoded = serde_json::to_value(&id).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"type": "family", "name": "account-1"})
        );
        assert_eq!(serde_json::from_value::<ProviderId>(encoded).unwrap(), id);
        for invalid in [
            serde_json::json!("family/account-1"),
            serde_json::json!(["family", "account-1"]),
            serde_json::json!({"kind": "family", "name": "account-1"}),
            serde_json::json!({"type": "family"}),
            serde_json::json!({"name": "account-1"}),
            serde_json::json!({"type": "family", "name": "account-1", "extra": true}),
            serde_json::json!({"type": "", "name": "account-1"}),
            serde_json::json!({"type": "family", "name": ""}),
            serde_json::json!({"type": "family/name", "name": "account-1"}),
            serde_json::json!({"type": "family", "name": "account.name"}),
            serde_json::json!({"type": "family", "name": "🦀"}),
        ] {
            assert!(serde_json::from_value::<ProviderId>(invalid).is_err());
        }
    }

    #[test]
    fn cli_spelling_requires_the_full_pair_without_flat_aliases() {
        let id = ProviderId::new("family", "account-1");
        assert_eq!(id.to_string(), "family/account-1");
        assert_eq!(id.to_string().parse::<ProviderId>().unwrap(), id);
        assert_eq!(
            "family/default".parse::<ProviderId>().unwrap(),
            ProviderId::default_instance("family")
        );
        for invalid in ["", "family", "family/", "/account-1", "/", "family/a/b"] {
            assert!(invalid.parse::<ProviderId>().is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn labels_omit_only_the_default_instance_name() {
        assert_eq!(
            ProviderId::default_instance("openai-compat").label(),
            "openai-compat"
        );
        assert_eq!(
            ProviderId::new("openai-compat", "work").label(),
            "openai-compat/work"
        );
        assert_eq!(
            ProviderId::default_instance("openai-compat").to_string(),
            "openai-compat/default"
        );
    }

    #[test]
    fn directly_constructed_ids_validate_both_components() {
        assert!(ProviderId::new("Family-1", "account_2").validate().is_ok());
        for invalid in [
            "",
            "with space",
            "with/slash",
            "with.dot",
            "🦀",
            "newline\n",
            "nul\0",
        ] {
            assert!(ProviderId::new(invalid, "valid").validate().is_err());
            assert!(ProviderId::new("valid", invalid).validate().is_err());
            assert!(format!("{invalid}/valid").parse::<ProviderId>().is_err());
            assert!(format!("valid/{invalid}").parse::<ProviderId>().is_err());
        }
    }

    #[test]
    fn equality_ordering_and_hashing_include_type_and_name() {
        let ids = [
            ProviderId::new("second", "same"),
            ProviderId::new("first", "same"),
            ProviderId::new("first", "other"),
            ProviderId::new("first", "same"),
        ];
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), 3);
        assert_eq!(
            ids.into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>(),
            [
                ProviderId::new("first", "other"),
                ProviderId::new("first", "same"),
                ProviderId::new("second", "same"),
            ]
        );
    }
}
