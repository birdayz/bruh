//! Docker compute provider: lifecycle, storage, snapshots and access brokers.
mod broker;
mod dind;
pub mod docker;
pub mod mount;
pub mod ports;
pub mod setup;
mod snapshots;

pub use bruh_compute::{Capabilities, Instance, Provider, Snapshot};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerConfig {
    pub context: String,
    #[serde(default = "default_image")]
    pub image: String,
    #[serde(default)]
    pub filesystem: Filesystem,
    /// Docker CPU quota, in millicpus; absent means no CPU quota.
    pub cpu_millis: Option<u32>,
    pub memory_bytes: Option<u64>,
    #[serde(default = "default_pids")]
    pub pids_limit: u32,
    /// Docker-owned immutable creation origin. Generic config only persists it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// Explicit opt-in: substantially weaker isolation from the Docker host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged: bool,
    /// Supervised nested Docker daemon; never the host Docker socket.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dind: bool,
}
fn default_image() -> String {
    "bruh-sandbox:dev".into()
}
fn default_pids() -> u32 {
    4096
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Filesystem {
    /// Native Docker volume, owned and reclaimed together with the sandbox.
    #[default]
    Volume,
    /// Container writable layer: Docker-native snapshots and independent CoW clones.
    Image,
    /// Volatile memory-backed workspace. Size is bounded; reclaimed on stop.
    Tmpfs { size_bytes: u64 },
    /// Explicit directory on the Docker host, never recursively deleted by bruh.
    Bind { source: String },
}
