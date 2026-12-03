//! Provider-neutral compute interface and sandbox protocol client.
pub mod client;

use anyhow::Result;
use async_trait::async_trait;
use bruh_core::computer::Computer;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Instance {
    pub id: String,
    pub request_id: String,
    pub state: String,
    pub workspace: String,
    /// Provider-reported storage description, opaque to the generic interface.
    pub filesystem: serde_json::Value,
}

/// Optional operations are independent; support is inventory data, not tool schema.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub snapshot: bool,
    /// Logical activation may remain on; in-flight work may still block capture.
    #[serde(default)]
    pub snapshot_connected: bool,
    pub list_snapshots: bool,
    pub create_from_snapshot: bool,
    pub delete_snapshot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    /// Immutable backend identity, scoped to this provider/context.
    pub id: String,
    pub name: String,
    pub source_request_id: String,
    pub created_at: String,
}

/// Optional durable lifecycle support, independent of legacy snapshot support.
/// Memory suspension is deliberately separate from a filesystem-only cold stop.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleCapabilities {
    pub pause: bool,
    pub start: bool,
    pub suspend_filesystem: bool,
    pub suspend_memory: bool,
    pub archive: bool,
    pub evict: bool,
    pub hydrate: bool,
    pub operations: bool,
    pub inspect_snapshot: bool,
    pub inspect_lifecycle: bool,
}

/// Identity and precondition for one durable infrastructure mutation.
/// A retry must retain both fields, even if the observed revision has advanced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MutationContext {
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Historical disposition of a mutation, not the target's current state.
/// Inspect the target separately after a completed operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Operation {
    pub id: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct UnsupportedOperation(pub &'static str);
impl std::fmt::Display for UnsupportedOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "provider does not support {}", self.0)
    }
}
impl std::error::Error for UnsupportedOperation {}

/// Lifecycle is deliberately separate from the core execution/filesystem trait.
#[async_trait]
pub trait Provider: Send + Sync {
    fn lifecycle_capabilities(&self) -> LifecycleCapabilities {
        LifecycleCapabilities::default()
    }
    async fn pause(&self, _request_id: &str, _context: &MutationContext) -> Result<Operation> {
        Err(UnsupportedOperation("pause").into())
    }
    async fn start(&self, _request_id: &str, _context: &MutationContext) -> Result<Operation> {
        Err(UnsupportedOperation("start").into())
    }
    async fn suspend_filesystem(
        &self,
        _request_id: &str,
        _context: &MutationContext,
    ) -> Result<Operation> {
        Err(UnsupportedOperation("suspend_filesystem").into())
    }
    async fn archive(&self, _checkpoint_id: &str, _context: &MutationContext) -> Result<Operation> {
        Err(UnsupportedOperation("archive").into())
    }
    async fn evict(&self, _checkpoint_id: &str, _context: &MutationContext) -> Result<Operation> {
        Err(UnsupportedOperation("evict").into())
    }
    async fn hydrate(&self, _checkpoint_id: &str, _context: &MutationContext) -> Result<Operation> {
        Err(UnsupportedOperation("hydrate").into())
    }
    async fn operation(&self, _operation_id: &str) -> Result<Option<Operation>> {
        Err(UnsupportedOperation("operation lookup").into())
    }
    /// Provider-neutral inspection boundary; storage/runtime details stay opaque.
    async fn inspect_snapshot(&self, _checkpoint_id: &str) -> Result<Option<serde_json::Value>> {
        Err(UnsupportedOperation("inspect_snapshot").into())
    }
    async fn inspect_lifecycle(&self, _request_id: &str) -> Result<Option<serde_json::Value>> {
        Err(UnsupportedOperation("inspect_lifecycle").into())
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }
    async fn snapshot(&self, _request_id: &str, _name: &str) -> Result<Snapshot> {
        Err(UnsupportedOperation("snapshot").into())
    }
    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        Err(UnsupportedOperation("list_snapshots").into())
    }
    async fn create_from_snapshot(&self, _request_id: &str, _snapshot: &str) -> Result<Instance> {
        Err(UnsupportedOperation("create_from_snapshot").into())
    }
    async fn delete_snapshot(&self, _snapshot: &str) -> Result<()> {
        Err(UnsupportedOperation("delete_snapshot").into())
    }
    async fn list(&self) -> Result<Vec<Instance>>;
    async fn inspect(&self, request_id: &str) -> Result<Option<Instance>>;
    async fn create(&self, request_id: &str) -> Result<Instance>;
    async fn delete(&self, request_id: &str) -> Result<()>;
    async fn connect(&self, request_id: &str) -> Result<Arc<dyn Computer>>;
}

#[cfg(test)]
mod capability_tests {
    use super::*;

    struct InventoryOnly;
    #[async_trait]
    impl Provider for InventoryOnly {
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                list_snapshots: true,
                ..Default::default()
            }
        }
        async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
            Ok(vec![])
        }
        async fn list(&self) -> Result<Vec<Instance>> {
            Ok(vec![])
        }
        async fn inspect(&self, _: &str) -> Result<Option<Instance>> {
            Ok(None)
        }
        async fn create(&self, _: &str) -> Result<Instance> {
            anyhow::bail!("unused")
        }
        async fn delete(&self, _: &str) -> Result<()> {
            anyhow::bail!("unused")
        }
        async fn connect(&self, _: &str) -> Result<Arc<dyn Computer>> {
            anyhow::bail!("unused")
        }
    }

    #[tokio::test]
    async fn optional_lifecycle_defaults_do_not_claim_legacy_provider_support() {
        let provider: &dyn Provider = &InventoryOnly;
        assert_eq!(
            provider.lifecycle_capabilities(),
            LifecycleCapabilities::default()
        );
        let context = MutationContext {
            operation_id: "operation".into(),
            expected_revision: Some(7),
        };
        for result in [
            provider.pause("request", &context).await,
            provider.start("request", &context).await,
            provider.suspend_filesystem("request", &context).await,
            provider.archive("checkpoint", &context).await,
            provider.evict("checkpoint", &context).await,
            provider.hydrate("checkpoint", &context).await,
        ] {
            assert!(result.unwrap_err().is::<UnsupportedOperation>());
        }
        assert!(
            provider
                .operation("operation")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
        assert!(
            provider
                .inspect_snapshot("checkpoint")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
        assert!(
            provider
                .inspect_lifecycle("request")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
    }

    #[test]
    fn lifecycle_records_omit_absent_metadata_and_default_new_capabilities() {
        let operation: Operation =
            serde_json::from_value(serde_json::json!({"id":"operation", "state":"accepted"}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(operation).unwrap(),
            serde_json::json!({"id":"operation", "state":"accepted"})
        );
        let context: MutationContext =
            serde_json::from_value(serde_json::json!({"operation_id":"operation"})).unwrap();
        assert_eq!(
            serde_json::to_value(context).unwrap(),
            serde_json::json!({"operation_id":"operation"})
        );
        let capabilities: LifecycleCapabilities =
            serde_json::from_value(serde_json::json!({"pause":true})).unwrap();
        assert!(capabilities.pause);
        assert!(!capabilities.suspend_memory);
        assert!(!capabilities.archive);
        // Existing serialized observations do not gain null lifecycle fields.
        let old = serde_json::json!({"id":"instance", "request_id":"request", "state":"running", "workspace":"/workspace", "filesystem":{"type":"legacy"}});
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<Instance>(old.clone()).unwrap()).unwrap(),
            old
        );
    }
    #[tokio::test]
    async fn providers_can_implement_only_snapshot_inventory() {
        let provider: &dyn Provider = &InventoryOnly;
        assert!(provider.capabilities().list_snapshots);
        assert!(!provider.capabilities().snapshot);
        assert!(!provider.capabilities().create_from_snapshot);
        assert!(!provider.capabilities().delete_snapshot);
        assert!(provider.list_snapshots().await.unwrap().is_empty());
        assert!(
            provider
                .snapshot("source", "base")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
        assert!(
            provider
                .create_from_snapshot("clone", "base")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
        assert!(
            provider
                .delete_snapshot("base")
                .await
                .unwrap_err()
                .is::<UnsupportedOperation>()
        );
    }
}
