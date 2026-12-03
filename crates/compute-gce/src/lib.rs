//! Google Compute Engine provider: one VM per sandbox, GuestService over SSH,
//! instant-snapshot-first snapshots. See README.md.
pub mod access;
mod api;
mod auth;
mod config;
#[cfg(test)]
mod fake;
mod lifecycle;
mod network;
mod provider;
mod snapshots;
#[cfg(test)]
mod tests;

use anyhow::Result;
use bruh_compute::{
    Capabilities, Instance, LifecycleCapabilities, MutationContext, Operation, Provider, Snapshot,
};
use bruh_core::computer::Computer;
pub use config::{Config, Credentials, SnapshotPromotion, SpotTermination};
pub use provider::SshAccess;
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Clone)]
pub struct Gce {
    pub name: String,
    pub config: Config,
    api: Arc<dyn api::Api>,
    /// Controller-owned files (pinned host keys).
    state_dir: PathBuf,
    /// Pause between polls of an unfinished GCE operation or resource.
    poll: Duration,
    /// Bound on the best-effort guest `sync` before a snapshot; zero skips it.
    sync_timeout: Duration,
    /// Minimum time a delete waits for snapshot promotion (a first standard
    /// snapshot of a big disk is a full copy).
    promotion_timeout: Duration,
    /// The network parts last ensured by a create, shared by clones of this value.
    network_ensured: Arc<tokio::sync::Mutex<Option<String>>>,
}

fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("bruh/gce")
}

impl Gce {
    pub fn new(name: String, config: Config) -> Result<Self> {
        config.validate()?;
        let api = Arc::new(api::Http::new(auth::Auth::new(config.credentials.clone())));
        Ok(Self {
            name,
            config,
            api,
            state_dir: state_dir(),
            poll: Duration::from_secs(2),
            sync_timeout: Duration::from_secs(30),
            promotion_timeout: Duration::from_secs(1800),
            network_ensured: Default::default(),
        })
    }
    /// Pin an immutable snapshot origin before the creation record is saved.
    pub fn with_snapshot(mut self, snapshot: Option<String>) -> Result<Self> {
        if let Some(snapshot) = snapshot {
            self.config.snapshot = Some(snapshot);
        }
        self.config.validate()?;
        Ok(self)
    }
    /// Resolve create-time overrides into the frozen spec. No network.
    pub fn with_resources(
        mut self,
        cpu_millis: Option<u32>,
        memory_bytes: Option<u64>,
        disk_bytes: Option<u64>,
        spot: Option<bool>,
    ) -> Result<Self> {
        self.config.cpu_millis = cpu_millis.or(self.config.cpu_millis);
        self.config.memory_bytes = memory_bytes.or(self.config.memory_bytes);
        self.config.disk_bytes = disk_bytes.or(self.config.disk_bytes);
        self.config.spot = spot.unwrap_or(self.config.spot);
        self.config.validate()?;
        Ok(self)
    }
    /// Validates credentials, project, zone, image and SSH key. Creates nothing.
    pub async fn check(&self) -> Result<serde_json::Value> {
        self.check_access().await
    }
}

#[async_trait::async_trait]
impl Provider for Gce {
    fn lifecycle_capabilities(&self) -> LifecycleCapabilities {
        LifecycleCapabilities {
            pause: true,
            start: true,
            suspend_filesystem: true,
            operations: true,
            inspect_snapshot: true,
            inspect_lifecycle: true,
            ..Default::default()
        }
    }
    async fn pause(&self, request_id: &str, context: &MutationContext) -> Result<Operation> {
        self.mutate(lifecycle::Action::Pause, request_id, context)
            .await
    }
    async fn start(&self, request_id: &str, context: &MutationContext) -> Result<Operation> {
        self.mutate(lifecycle::Action::Start, request_id, context)
            .await
    }
    async fn suspend_filesystem(
        &self,
        request_id: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        self.mutate(lifecycle::Action::Stop, request_id, context)
            .await
    }
    async fn operation(&self, operation_id: &str) -> Result<Option<Operation>> {
        self.lookup_operation(operation_id).await
    }
    async fn inspect_snapshot(&self, snapshot: &str) -> Result<Option<serde_json::Value>> {
        self.snapshot_residency(snapshot).await
    }
    async fn inspect_lifecycle(&self, request_id: &str) -> Result<Option<serde_json::Value>> {
        self.lifecycle_state(request_id).await
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            snapshot: true,
            snapshot_connected: true,
            list_snapshots: true,
            create_from_snapshot: true,
            delete_snapshot: true,
        }
    }
    async fn snapshot(&self, request_id: &str, name: &str) -> Result<Snapshot> {
        self.capture(request_id, name).await
    }
    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        self.snapshots().await
    }
    async fn create_from_snapshot(&self, request_id: &str, snapshot: &str) -> Result<Instance> {
        self.clone()
            .with_snapshot(Some(snapshot.into()))?
            .create(request_id)
            .await
    }
    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        self.remove_snapshot(snapshot).await
    }
    async fn list(&self) -> Result<Vec<Instance>> {
        self.instances().await
    }
    async fn inspect(&self, request_id: &str) -> Result<Option<Instance>> {
        self.observe(request_id).await
    }
    async fn create(&self, request_id: &str) -> Result<Instance> {
        self.provision(request_id).await
    }
    async fn delete(&self, request_id: &str) -> Result<()> {
        self.destroy(request_id).await
    }
    async fn connect(&self, request_id: &str) -> Result<Arc<dyn Computer>> {
        Ok(Arc::new(self.guest(request_id).await?))
    }
}
