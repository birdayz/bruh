//! The privileged host engine: durable intent, observed status and storage.
//! RPCs commit intent; the level-triggered controller serializes effects by
//! sandbox ID. Worker forks share short synchronous catalog authority, never
//! held across runtime/storage/guest awaits. Guest calls go through [`Gates`].
use crate::backend::{ImageOps, RuntimeKind, RuntimeOps, Runtimes, StorageOps};
use crate::catalog::{Begin, Catalog, Operation};
use crate::error::{Code, code_of, fault, refuse, require};
use crate::firecracker::{Firecracker, FirecrackerConfig};
use crate::guest::{Gates, RuntimeConnector};
use crate::images::Images;
use crate::network::{Attachment, Lease, Network, NetworkConfig};
use crate::records::{
    DesiredExecution, Generation, LaunchSource, NamedSnapshot, Reference, Resources, SandboxRecord,
    SavedMemory, Spec, matches_reservation, now, reference, snapshot_reference, validate_id,
    validate_labels, validate_name, validate_snapshot_name,
};
use crate::runtime::{Runtime, RuntimeConfig, RuntimeResources};
use crate::storage::{Storage, WorkingSet};
use anyhow::{Context, Result, ensure};
use bruh_sandbox_api::pb;
use connectrpc::ErrorCode;
use connectrpc::client::CallOptions;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, path::PathBuf, sync::Arc, time::Duration};

#[path = "controller_host.rs"]
mod controller_impl;

use crate::records::FULL;
const NONE: i32 = pb::NetworkMode::NETWORK_MODE_NONE as i32;
/// How long pause and suspend wait for proxied calls to end after closing
/// admission, before refusing with `unavailable`.
const DRAIN: Duration = Duration::from_secs(2);
/// Bound on one host-internal guest call (Hold, Release).
const GUEST_CALL: Duration = Duration::from_secs(10);
/// Bound on the guest `sync` before a live snapshot.
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);

fn data_dir() -> PathBuf {
    "/var/lib/bruh-sandbox".into()
}
fn socket() -> PathBuf {
    bruh_sandbox_api::HOST_SOCKET.into()
}
fn guestd() -> PathBuf {
    "/usr/local/libexec/bruh-sandbox-guestd".into()
}
fn runsc_path() -> Option<PathBuf> {
    Some("/usr/local/bin/runsc".into())
}
fn max_sandboxes() -> usize {
    32
}
fn minimum_free_bytes() -> u64 {
    512 * 1024 * 1024
}
fn default_cpu_millis() -> u32 {
    crate::runtime::DEFAULT_CPU_MILLIS
}
fn default_memory_bytes() -> u64 {
    crate::runtime::DEFAULT_MEMORY_BYTES
}
fn default_pids_limit() -> u32 {
    4096
}

/// `/etc/bruh/sandbox-hostd.json`. Every field has a default.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    #[serde(default = "data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "socket")]
    pub socket: PathBuf,
    /// The one non-root UID allowed on the socket.
    #[serde(default)]
    pub allowed_uid: Option<u32>,
    /// The static guest daemon sealed into each sandbox at /opt/bruh.
    #[serde(default = "guestd")]
    pub guestd: PathBuf,
    /// gVisor's runsc; null disables the runsc runtime.
    #[serde(default = "runsc_path")]
    pub runsc: Option<PathBuf>,
    /// Firecracker microVMs; absent disables the runtime.
    #[serde(default)]
    pub firecracker: Option<FirecrackerConfig>,
    /// The runtime of sandboxes whose spec does not name one.
    #[serde(default)]
    pub runtime: RuntimeKind,
    #[serde(default)]
    pub cgroup_parent: Option<PathBuf>,
    #[serde(default)]
    pub resource_pool: Option<crate::resources::ResourcePool>,
    #[serde(default = "max_sandboxes")]
    pub max_sandboxes: usize,
    #[serde(default = "minimum_free_bytes")]
    pub minimum_free_bytes: u64,
    #[serde(default = "default_cpu_millis")]
    pub default_cpu_millis: u32,
    #[serde(default = "default_memory_bytes")]
    pub default_memory_bytes: u64,
    #[serde(default = "default_pids_limit")]
    pub default_pids_limit: u32,
    /// NETWORK_MODE_FULL; off by default.
    #[serde(default)]
    pub network: NetworkConfig,
    /// Docker engines inside sandboxes; off by default. Requires
    /// `network.full`.
    #[serde(default)]
    pub docker: DockerConfig,
    /// Accept `docker-daemon:` images: hostd, as root, exports them from the
    /// host's Docker engine. Off by default, because it gives `allowed_uid`
    /// read access to every image in that engine, whether or not it may use
    /// Docker itself.
    #[serde(default)]
    pub docker_daemon_images: bool,
}

impl HostConfig {
    pub fn defaults(&self) -> Resources {
        Resources {
            cpu_millis: self.default_cpu_millis,
            memory_bytes: self.default_memory_bytes,
            disk_bytes: 0,
            pids_limit: self.default_pids_limit,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.max_sandboxes > 0, "max_sandboxes must be positive");
        if let Some(pool) = &self.resource_pool {
            pool.validate()?;
        }
        ensure!(
            self.cgroup_parent
                .as_ref()
                .is_none_or(|p| p.file_name().is_none_or(|n| n != "pool")),
            "delegated cgroup_parent must not itself be named pool"
        );
        ensure!(
            self.socket.is_absolute() && self.socket.as_os_str().len() <= 100,
            "socket must be an absolute path of at most 100 bytes"
        );
        let spec = Spec {
            cpu_millis: self.default_cpu_millis,
            memory_bytes: self.default_memory_bytes,
            pids_limit: self.default_pids_limit,
            ..Default::default()
        };
        spec.validate().context("invalid default resources")?;
        self.network.validate().context("invalid network config")?;
        ensure!(
            !self.docker.enabled || self.network.full,
            "docker.enabled requires network.full"
        );
        if let Some(firecracker) = &self.firecracker {
            firecracker
                .validate()
                .context("invalid firecracker config")?;
        }
        ensure!(
            match self.runtime {
                RuntimeKind::Gvisor => self.runsc.is_some(),
                RuntimeKind::Firecracker => self.firecracker.is_some(),
            },
            "the default runtime {} is not configured",
            self.runtime.name()
        );
        ensure!(
            self.default_cpu_millis > 0
                && self.default_memory_bytes > 0
                && self.default_pids_limit > 0,
            "default resources must be positive"
        );
        Ok(())
    }
}

/// The host config's `docker` object.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DockerConfig {
    /// Accept SandboxSpec.docker: dockerd as root inside gVisor, with raw and
    /// packet sockets in that sandbox's network stack.
    #[serde(default)]
    pub enabled: bool,
}

/// Local images need the operator's opt-in (`docker_daemon_images`).
fn image_source_allowed(config: &HostConfig, image: &str) -> Result<()> {
    require!(
        !image.starts_with(crate::images::DAEMON) || config.docker_daemon_images,
        FailedPrecondition,
        "this host does not accept docker-daemon: images (host config docker_daemon_images)"
    );
    Ok(())
}

/// A runtime's base derived from an image base (`Host::derived_base`), in the
/// catalog under `derived_bases`, keyed `<runtime>:<base UUID>`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DerivedBase {
    base_uuid: String,
    runtime: RuntimeKind,
    checkpoint: crate::storage::Checkpoint,
    create_time: String,
}

/// Deterministic, distinct operation identities for per-sandbox mutations.
/// UUIDv8 carries the first 128 bits of a domain-separated SHA-256 digest.
pub fn operation_id(action: &str, id: &str) -> String {
    let hash = Sha256::digest(format!("bruh-sandbox-v1\0{action}\0{id}").as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes).to_string()
}

#[cfg(test)]
type NetworkAllocationHook = Arc<dyn Fn(&str, bool) + Send + Sync>;
#[cfg(test)]
type NetworkReleaseHook = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;
#[cfg(test)]
type SealedPublicationHook = Arc<dyn Fn() -> crate::backend::BoxFuture<'static, ()> + Send + Sync>;

pub struct Host {
    config: HostConfig,
    catalog: Catalog,
    storage: Arc<dyn StorageOps>,
    images: Arc<dyn ImageOps>,
    runtimes: Runtimes,
    gates: Arc<Gates>,
    /// Present when the config enables NETWORK_MODE_FULL.
    network: Option<Arc<Network>>,
    /// The cgroup parent of incarnation cgroups (`pool` when a resource pool
    /// is configured).
    cgroup_parent: PathBuf,
    /// Set by the service on shutdown, without the authority lock.
    closing: Arc<std::sync::atomic::AtomicBool>,
    /// Protects synchronous catalog decisions, never an external await.
    authority: Arc<std::sync::Mutex<()>>,
    derived_locks: Arc<tokio::sync::Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    #[cfg(test)]
    available_memory_bytes: u64,
    #[cfg(test)]
    pub(super) network_allocation_hook: Option<NetworkAllocationHook>,
    #[cfg(test)]
    pub(super) network_release_hook: Option<NetworkReleaseHook>,
    #[cfg(test)]
    pub(super) sealed_publication_hook: Option<SealedPublicationHook>,
    /// A bounded fake barrier may own the deadline for a deliberately held
    /// observation on one test fork; production always uses five seconds.
    #[cfg(test)]
    pub(super) observation_timeout: Option<Duration>,
}

/// What a create or reserve asks for.
pub struct Intent {
    pub sandbox_id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub spec: Spec,
}

impl Intent {
    fn json(&self, action: &str, id: &str) -> Value {
        json!({"action":action,"target":id,"name":self.name,"labels":self.labels,"spec":self.spec})
    }
}

impl Host {
    pub async fn open(config: HostConfig) -> Result<Self> {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "the sandbox host service requires root"
        );
        config.validate()?;
        let storage = Storage::new(config.data_dir.clone())?;
        let catalog = Catalog::open(&config.data_dir.join("catalog.sqlite"))?;
        let images = Images::new(config.data_dir.join("images"))?;
        let cgroup_parent = match &config.cgroup_parent {
            Some(parent) => parent.clone(),
            None => crate::runtime::initialize_delegated_parent()?,
        };
        ensure!(
            cgroup_parent.file_name().is_none_or(|n| n != "pool"),
            "delegated cgroup_parent must not itself be named pool"
        );
        let cgroup_parent = match &config.resource_pool {
            Some(pool) => pool.prepare(&cgroup_parent)?,
            None => cgroup_parent,
        };
        let runsc = match &config.runsc {
            Some(runsc) => Some(Runtime::new(RuntimeConfig {
                runsc: runsc.clone(),
                state_dir: config.data_dir.join("runtime"),
                bundles_dir: config.data_dir.join("bundles"),
                assets_dir: config.data_dir.join("managed/assets"),
                guestd: config.guestd.clone(),
                cgroup_parent: cgroup_parent.clone(),
            })?),
            None => None,
        };
        let firecracker = match &config.firecracker {
            Some(firecracker) => Some(Firecracker::new(
                firecracker.clone(),
                crate::firecracker::Paths::under(&config.data_dir, &config.guestd, &cgroup_parent),
            )?),
            None => None,
        };
        let gates = Gates::new(Arc::new(RuntimeConnector {
            runsc: runsc.clone(),
            firecracker: firecracker.clone(),
        }));
        let runtimes = Runtimes {
            runsc: runsc.map(|r| Arc::new(r) as Arc<dyn RuntimeOps>),
            firecracker: firecracker.map(|f| Arc::new(f) as Arc<dyn RuntimeOps>),
        };
        let network = match config.network.full {
            true => Some(Arc::new(Network::new(config.network.clone())?)),
            false => None,
        };
        let mut host = Self {
            config,
            catalog,
            storage: Arc::new(storage),
            images: Arc::new(images),
            runtimes,
            gates,
            network,
            cgroup_parent,
            closing: Arc::default(),
            authority: Arc::default(),
            derived_locks: Arc::default(),
            #[cfg(test)]
            available_memory_bytes: u64::MAX,
            #[cfg(test)]
            network_allocation_hook: None,
            #[cfg(test)]
            network_release_hook: None,
            #[cfg(test)]
            sealed_publication_hook: None,
            #[cfg(test)]
            observation_timeout: Some(Duration::from_secs(5)),
        };
        if let Some(network) = &host.network {
            network.prepare().await.context("prepare FULL networking")?;
        }
        host.recover().await?;
        host.sweep_orphans().await?;
        host.sweep_network().await?;
        for record in host.catalog.records::<SandboxRecord>("sandboxes")? {
            host.gates.sync(&record);
        }
        Ok(host)
    }

    /// A host over other parts, without `open`'s startup (recovery, sweeps):
    /// unit tests, with fakes.
    #[cfg(test)]
    pub(crate) fn with_parts(
        config: HostConfig,
        catalog: Catalog,
        storage: Arc<dyn StorageOps>,
        images: Arc<dyn ImageOps>,
        runtimes: Runtimes,
        gates: Arc<Gates>,
        network: Option<Arc<Network>>,
    ) -> Self {
        let cgroup_parent = config
            .cgroup_parent
            .clone()
            .unwrap_or_else(|| config.data_dir.join("cgroups"));
        Self {
            config,
            catalog,
            storage,
            images,
            runtimes,
            gates,
            network,
            cgroup_parent,
            closing: Arc::default(),
            authority: Arc::default(),
            derived_locks: Arc::default(),
            #[cfg(test)]
            available_memory_bytes: u64::MAX,
            #[cfg(test)]
            network_allocation_hook: None,
            #[cfg(test)]
            network_release_hook: None,
            #[cfg(test)]
            sealed_publication_hook: None,
            #[cfg(test)]
            observation_timeout: Some(Duration::from_secs(5)),
        }
    }

    /// The shutdown flag: once set, mutations are refused with `unavailable`.
    pub fn closing(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.closing.clone()
    }

    /// FULL networking, when enabled: for the periodic firewall check.
    pub fn network(&self) -> Option<Arc<Network>> {
        self.network.clone()
    }

    pub fn gates(&self) -> Arc<Gates> {
        self.gates.clone()
    }

    pub fn host_id(&self) -> &str {
        self.catalog.host_id()
    }

    fn require_open(&self) -> Result<()> {
        require!(
            !self.closing.load(std::sync::atomic::Ordering::SeqCst),
            Unavailable,
            "the sandbox host is shutting down"
        );
        Ok(())
    }

    fn sandbox_pb(&self, record: &SandboxRecord) -> pb::Sandbox {
        let mut sandbox = record.to_pb(self.catalog.host_id());
        // What a start resumes: the selected checkpoint's kind.
        if !sandbox.checkpoint_id.is_empty() {
            let memory = self
                .catalog
                .record::<Generation>("generations", &sandbox.checkpoint_id)
                .ok()
                .flatten()
                .is_some_and(|generation| generation.memory.is_some());
            sandbox.suspend_mode = match memory {
                true => pb::SuspendMode::SUSPEND_MODE_MEMORY,
                false => pb::SuspendMode::SUSPEND_MODE_FILESYSTEM,
            }
            .into();
        }
        sandbox
    }

    /// A sandbox by ID (including deleted ones) or by live name.
    fn find(&self, value: &str) -> Result<SandboxRecord> {
        let id = match reference(value)? {
            Reference::Id(id) => id.to_owned(),
            Reference::Name(name) => self
                .gates
                .id_of(name)
                .ok_or_else(|| fault(Code::NotFound, format!("no sandbox named {name:?}")))?,
        };
        self.catalog
            .record("sandboxes", &id)?
            .ok_or_else(|| fault(Code::NotFound, format!("no sandbox {id}")))
    }

    fn save(&self, record: &SandboxRecord) -> Result<()> {
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        let record = self.merge_status(record)?;
        if let Some(previous) = self
            .catalog
            .record::<SandboxRecord>("sandboxes", &record.id)?
            && Self::same_status(&previous, &record)?
        {
            self.gates.sync(&previous);
            return Ok(());
        }
        self.catalog.put_record_and_pins(
            "sandboxes",
            &record.id,
            &record,
            &owner(&record.id),
            &sandbox_pins(&record),
        )?;
        self.gates.sync(&record);
        Ok(())
    }

    fn same_status(left: &SandboxRecord, right: &SandboxRecord) -> Result<bool> {
        let normalize = |record: &SandboxRecord| -> Result<Value> {
            let mut value = serde_json::to_value(record)?;
            for key in ["status_version", "update_time"] {
                value.as_object_mut().unwrap().remove(key);
            }
            Ok(value)
        };
        let mut left_value = normalize(left)?;
        let mut right_value = normalize(right)?;
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_sub(60);
        let cutoff = crate::records::rfc3339(seconds as i64, 0);
        // A stable healthy probe persists a bounded heartbeat, not one write
        // per resync. It never changes desired generation or command revision.
        if left.observed_at >= cutoff {
            left_value.as_object_mut().unwrap().remove("observed_at");
            right_value.as_object_mut().unwrap().remove("observed_at");
        }
        Ok(left_value == right_value)
    }

    /// Progress owns runtime/storage identities, not desired intent. Even a
    /// superseded worker must retain its planned identities for the next pass.
    fn merge_status(&self, record: &SandboxRecord) -> Result<SandboxRecord> {
        let mut merged = record.clone();
        if let Some(latest) = self
            .catalog
            .record::<SandboxRecord>("sandboxes", &record.id)?
        {
            merged.execution_started |= latest.execution_started;
            merged.desired_execution = latest.desired_execution;
            merged.generation = latest.generation;
            merged.revision = latest.revision;
            merged.suspend_memory = latest.suspend_memory;
            merged.status_version = latest.status_version + 1;
            merged.ready_transition_time = if latest.ready != record.ready
                || latest.ready_reason != record.ready_reason
                || latest.controller_error != record.controller_error
                || latest.observed_generation != record.observed_generation
                || latest.runtime.as_ref().map(|r| &r.id) != record.runtime.as_ref().map(|r| &r.id)
            {
                now()
            } else {
                latest.ready_transition_time
            };
            if latest.generation != record.generation || latest.revision != record.revision {
                merged.pending_operation = latest.pending_operation;
                merged.fence = latest.fence.or(merged.fence);
                merged.ready = false;
                merged.ready_reason = "Superseded".into();
            }
        }
        merged.update_time = now();
        Ok(merged)
    }

    /// Accept a reservation and its source pins in one FULL-synchronous commit.
    fn begin_with_record(&self, op: &str, intent: &Value, record: &SandboxRecord) -> Result<Begin> {
        let write = |c: &Catalog| {
            c.begin_operation_with_record(
                op,
                intent,
                "sandboxes",
                &record.id,
                record,
                &owner(&record.id),
                &sandbox_pins(record),
            )
        };
        let begin = write(&self.catalog)?;
        if matches!(begin, Begin::New) {
            self.gates.sync(record);
        }
        Ok(begin)
    }

    /// A live snapshot by ID or name.
    fn find_snapshot(&self, value: &str) -> Result<NamedSnapshot> {
        let found = match snapshot_reference(value)? {
            Reference::Id(id) => self.catalog.record::<NamedSnapshot>("snapshots", id)?,
            Reference::Name(name) => self
                .catalog
                .records::<NamedSnapshot>("snapshots")?
                .into_iter()
                .find(|s| !s.deleted && s.name == name),
        };
        found
            .filter(|s| !s.deleted)
            .ok_or_else(|| fault(Code::NotFound, format!("no snapshot {value:?}")))
    }

    fn snapshot_by_id(&self, id: &str) -> Result<NamedSnapshot> {
        let record: NamedSnapshot = self
            .catalog
            .record("snapshots", id)?
            .ok_or_else(|| fault(Code::NotFound, format!("no snapshot {id}")))?;
        require!(!record.deleted, NotFound, "snapshot {id} was deleted");
        Ok(record)
    }

    fn generation(&self, id: &str) -> Result<Generation> {
        self.catalog
            .record("generations", id)?
            .context("checkpoint generation is unavailable")
    }

    /// Resolve old checkpoint metadata from the actual image, never a host
    /// default. Memory generations keep their exact saved device capacity.
    async fn resolved_generation(&mut self, id: &str) -> Result<Generation> {
        let mut generation = self.generation(id)?;
        if generation.runtime == RuntimeKind::Firecracker {
            let mut changed = false;
            if generation.disk_bytes == 0 {
                generation.disk_bytes = self
                    .storage
                    .checkpoint_disk_bytes(&generation.payload)
                    .await?;
                changed = true;
            }
            if let Some(memory) = &mut generation.memory {
                ensure!(
                    memory.resources.disk_bytes == 0
                        || memory.resources.disk_bytes == generation.disk_bytes,
                    "saved memory disk capacity disagrees with its checkpoint"
                );
                if memory.resources.disk_bytes == 0 {
                    memory.resources.disk_bytes = generation.disk_bytes;
                    changed = true;
                }
            }
            if changed {
                let authority = self.authority.clone();
                let _guard = authority.lock().unwrap();
                require!(
                    self.catalog
                        .record::<Generation>("generations", id)?
                        .is_some(),
                    FailedPrecondition,
                    "checkpoint generation was retired during metadata resolution"
                );
                self.catalog.put_record("generations", id, &generation)?;
            }
        }
        Ok(generation)
    }

    fn selected_disk_bytes(
        &self,
        kind: RuntimeKind,
        requested: u64,
        source: u64,
        memory: bool,
    ) -> Result<u64> {
        if kind != RuntimeKind::Firecracker {
            require!(
                requested == 0,
                FailedPrecondition,
                "disk_bytes requires runtime firecracker"
            );
            return Ok(0);
        }
        let selected = if requested != 0 {
            requested
        } else if source != 0 {
            source
        } else {
            self.config
                .firecracker
                .as_ref()
                .context("Firecracker configuration is unavailable")?
                .disk_bytes
        };
        require!(
            !memory || selected == source,
            FailedPrecondition,
            "memory snapshots require the exact saved disk capacity ({source} bytes)"
        );
        require!(
            selected >= source,
            FailedPrecondition,
            "disk_bytes cannot shrink the source disk ({source} bytes)"
        );
        Ok(selected)
    }

    /// Freeze a legacy record's capacity before a new launch or memory save.
    /// Existing disks always win over today's host default.
    async fn resolve_record_disk(&mut self, record: &mut SandboxRecord) -> Result<()> {
        if record.runtime_kind != RuntimeKind::Firecracker || record.resources.disk_bytes != 0 {
            return Ok(());
        }
        let disk_bytes = match &record.launch_source {
            LaunchSource::Image => {
                self.selected_disk_bytes(record.runtime_kind, record.spec.disk_bytes, 0, false)?
            }
            LaunchSource::Checkpoint { generation } => {
                let source = self.resolved_generation(&generation.clone()).await?;
                self.selected_disk_bytes(
                    record.runtime_kind,
                    record.spec.disk_bytes,
                    source.disk_bytes,
                    source.memory.is_some(),
                )?
            }
            LaunchSource::Current => {
                let working = self
                    .working_or_planned(record)
                    .await?
                    .context("existing Firecracker sandbox has no disk working set")?;
                self.storage.working_disk_bytes(&working).await?
            }
            LaunchSource::Unspecified => anyhow::bail!("launch provenance is not migrated"),
        };
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        let mut latest = self.find(&record.id)?;
        require!(
            latest.revision == record.revision
                && latest.generation == record.generation
                && latest.write_epoch == record.write_epoch
                && latest.launch_source == record.launch_source
                && latest.working.as_ref().map(|w| (&w.id, &w.uuid))
                    == record.working.as_ref().map(|w| (&w.id, &w.uuid))
                && latest.runtime.as_ref().map(|r| &r.id) == record.runtime.as_ref().map(|r| &r.id)
                && latest.planned_runtime == record.planned_runtime
                && latest.checkpoint == record.checkpoint,
            Aborted,
            "disk metadata source changed while it was being resolved"
        );
        require!(
            latest.resources.disk_bytes == 0 || latest.resources.disk_bytes == disk_bytes,
            FailedPrecondition,
            "resolved disk capacity conflicts with frozen capacity"
        );
        latest.resources.disk_bytes = disk_bytes;
        latest.status_version += 1;
        latest.update_time = now();
        self.catalog.put_record_and_pins(
            "sandboxes",
            &latest.id,
            &latest,
            &owner(&latest.id),
            &sandbox_pins(&latest),
        )?;
        self.gates.sync(&latest);
        *record = latest;
        Ok(())
    }

    fn live_count(&self) -> Result<usize> {
        Ok(self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .iter()
            .filter(|s| s.live())
            .count())
    }

    fn free_bytes(&self) -> Result<u64> {
        let path = std::ffi::CString::new(self.config.data_dir.as_os_str().as_encoded_bytes())?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        ensure!(
            unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } == 0,
            "query pool capacity: {}",
            std::io::Error::last_os_error()
        );
        let stat = unsafe { stat.assume_init() };
        Ok(((stat.f_bavail as u128) * (stat.f_frsize as u128)).min(u64::MAX as u128) as u64)
    }

    fn capacity(&self) -> Result<()> {
        require!(
            self.live_count()? < self.config.max_sandboxes,
            ResourceExhausted,
            "this host's limit of {} sandboxes is reached",
            self.config.max_sandboxes
        );
        require!(
            self.free_bytes()? >= self.config.minimum_free_bytes,
            ResourceExhausted,
            "the storage pool's free-space headroom is exhausted"
        );
        Ok(())
    }

    fn resource_overhead(&self, kind: RuntimeKind) -> u64 {
        crate::resources::overhead(
            kind,
            self.config
                .firecracker
                .as_ref()
                .map_or(0, |f| f.memory_overhead_bytes),
        )
    }

    fn resource_usage(&self, excluding: Option<&str>) -> Result<crate::resources::Usage> {
        let mut usage = crate::resources::Usage::default();
        for record in self.catalog.records::<SandboxRecord>("sandboxes")? {
            if excluding == Some(record.id.as_str()) || !crate::resources::claims_baseline(&record)
            {
                continue;
            }
            usage.add(
                record.resources,
                self.resource_overhead(record.runtime_kind),
            )?;
        }
        Ok(usage)
    }

    /// Whether admission preserves resident or sealed memory rather than
    /// cold-booting a new balloon-enabled guest. Durable launch provenance,
    /// not a transient diagnostic phase, selects an exact sealed source.
    fn preserves_guest_memory(&self, record: &SandboxRecord) -> Result<bool> {
        if record.runtime.is_some() {
            return Ok(true);
        }
        match &record.launch_source {
            LaunchSource::Checkpoint { generation } => {
                return Ok(self.generation(generation)?.memory.is_some());
            }
            LaunchSource::Image | LaunchSource::Current => return Ok(false),
            LaunchSource::Unspecified => {} // Legacy input, before migration.
        }
        match record.state.as_str() {
            "running" | "paused" => Ok(record.runtime.is_some()),
            "suspended" => {
                let checkpoint = record
                    .checkpoint
                    .as_ref()
                    .context("suspended sandbox has no checkpoint")?;
                Ok(self.generation(checkpoint)?.memory.is_some())
            }
            "reserved" => match &record.origin {
                Some(origin) => Ok(self
                    .generation(&self.snapshot_by_id(origin)?.generation)?
                    .memory
                    .is_some()),
                None => Ok(false),
            },
            _ => Ok(false),
        }
    }

    fn require_resource_policy(
        &self,
        resources: Resources,
        kind: RuntimeKind,
        preserves_memory: bool,
    ) -> Result<()> {
        resources.validate()?;
        let value = resources.normalized();
        if kind == RuntimeKind::Firecracker
            && !preserves_memory
            && self
                .config
                .firecracker
                .as_ref()
                .is_some_and(|config| config.balloon)
        {
            require!(
                value.memory_request_bytes >= 128 << 20,
                FailedPrecondition,
                "Firecracker ballooning requires a memory request of at least 128 MiB"
            );
        }
        require!(
            self.config.resource_pool.is_some()
                || (value.cpu_request_millis == value.cpu_millis
                    && value.memory_request_bytes == value.memory_bytes),
            FailedPrecondition,
            "effective requests below hard limits require host resource_pool configuration"
        );
        Ok(())
    }

    /// Called under short catalog authority before desired Running is accepted.
    /// Pending Running targets retain their baseline across replacement; no
    /// disk-tree walk or runtime probe occurs in this admission decision.
    fn admit_resources(&self, candidate: &SandboxRecord) -> Result<()> {
        self.require_resource_policy(
            candidate.resources,
            candidate.runtime_kind,
            self.preserves_guest_memory(candidate)?,
        )?;
        let Some(pool) = &self.config.resource_pool else {
            return Ok(());
        };
        let mut usage = self.resource_usage(Some(&candidate.id))?;
        usage.add(
            candidate.resources,
            self.resource_overhead(candidate.runtime_kind),
        )?;
        #[cfg(not(test))]
        let available = crate::resources::available_memory()?;
        #[cfg(test)]
        let available = self.available_memory_bytes;
        pool.admit(usage, available)
    }

    /// The full readiness probe.
    pub async fn check(&mut self) -> Result<()> {
        self.storage.check().await?;
        self.images.check().await?;
        for kind in self.runtimes.offered() {
            self.runtime(kind)?
                .check()
                .await
                .with_context(|| format!("check the {} runtime", kind.name()))?;
        }
        Ok(())
    }

    /// A runtime this host offers, or `failed_precondition`.
    fn runtime(&self, kind: RuntimeKind) -> Result<Arc<dyn RuntimeOps>> {
        match self.runtimes.get(kind) {
            Some(runtime) => Ok(runtime.clone()),
            None => refuse!(
                FailedPrecondition,
                "this host does not offer the {} runtime",
                kind.name()
            ),
        }
    }

    /// The runtimes a spec may name, the default first.
    fn offered_runtimes(&self) -> Vec<RuntimeKind> {
        let mut kinds = self.runtimes.offered();
        kinds.sort_by_key(|kind| *kind != self.config.runtime);
        kinds
    }

    pub async fn get_host(&mut self, check: bool) -> Result<pb::Host> {
        let check_error = if check {
            check_error(&self.check().await)
        } else {
            String::new()
        };
        Ok(pb::Host {
            id: self.catalog.host_id().into(),
            version: env!("CARGO_PKG_VERSION").into(),
            runtime: self.runtime(self.config.runtime)?.version(),
            filesystem_profile: crate::storage::FILESYSTEM_PROFILE.into(),
            capabilities: buffa::MessageField::some(pb::HostCapabilities {
                pause: true,
                suspend_filesystem: true,
                suspend_memory: self
                    .runtimes
                    .offered()
                    .into_iter()
                    .any(|kind| self.runtimes.get(kind).is_some_and(|r| r.supports_memory())),
                snapshots: true,
                archive: false,
                interactive_exec: true,
                network_modes: self.network_modes().into_iter().map(Into::into).collect(),
                docker: self.config.docker.enabled,
                live_snapshots: true,
                resource_requests: self.config.resource_pool.is_some(),
                disk_size: self.runtimes.firecracker.is_some(),
                runtimes: self
                    .offered_runtimes()
                    .into_iter()
                    .map(|kind| kind.to_pb().into())
                    .collect(),
                ..Default::default()
            }),
            sandboxes: self.live_count()? as u32,
            max_sandboxes: self.config.max_sandboxes as u32,
            free_bytes: self.free_bytes()?,
            resource_pool: match &self.config.resource_pool {
                Some(pool) => {
                    let usage = self.resource_usage(None)?;
                    buffa::MessageField::some(pb::ResourcePoolStatus {
                        cpu_millis: pool.cpu_millis,
                        memory_bytes: pool.memory_bytes,
                        minimum_available_bytes: pool.minimum_available_bytes,
                        cpu_request_millis: usage.cpu_request_millis,
                        memory_request_bytes: usage.memory_request_bytes,
                        cpu_limit_millis: usage.cpu_limit_millis,
                        memory_limit_bytes: usage.memory_limit_bytes,
                        ..Default::default()
                    })
                }
                None => buffa::MessageField::none(),
            },
            check_error,
            ..Default::default()
        })
    }

    pub fn get(&self, value: &str) -> Result<pb::Sandbox> {
        Ok(self.sandbox_pb(&self.find(value)?))
    }

    /// Host-side cgroup, pool and VMM observations. Never contacts a guest.
    pub fn top(&self, sandbox: &str) -> Result<pb::TopResponse> {
        let records = if sandbox.is_empty() {
            self.catalog
                .records::<SandboxRecord>("sandboxes")?
                .into_iter()
                .filter(SandboxRecord::live)
                .collect()
        } else {
            vec![self.find(sandbox)?]
        };
        #[cfg(not(test))]
        let host_available_memory_bytes = crate::resources::available_memory().unwrap_or(0);
        #[cfg(test)]
        let host_available_memory_bytes = self.available_memory_bytes;
        let host_free_disk_bytes = self.free_bytes().unwrap_or(0);
        let pool = match &self.config.resource_pool {
            Some(pool) => {
                let usage = self.resource_usage(None)?;
                let pool_dir = if self.cgroup_parent.file_name().is_some_and(|n| n == "pool") {
                    self.cgroup_parent.clone()
                } else {
                    self.cgroup_parent.join("pool")
                };
                buffa::MessageField::some(pb::PoolTop {
                    cpu_millis: pool.cpu_millis,
                    memory_bytes: pool.memory_bytes,
                    memory_high_bytes: pool.memory_high(),
                    minimum_available_bytes: pool.minimum_available_bytes,
                    cpu_request_millis: usage.cpu_request_millis,
                    memory_request_bytes: usage.memory_request_bytes,
                    cpu_limit_millis: usage.cpu_limit_millis,
                    memory_limit_bytes: usage.memory_limit_bytes,
                    cgroup: crate::top::read_cgroup(&pool_dir).into(),
                    ..Default::default()
                })
            }
            None => buffa::MessageField::none(),
        };
        let mut sandboxes = Vec::with_capacity(records.len());
        for record in &records {
            let cgroup = record
                .runtime
                .as_ref()
                .and_then(|handle| crate::top::read_cgroup(&handle.cgroup));
            let firecracker = if record.runtime_kind == RuntimeKind::Firecracker {
                record.runtime.as_ref().and_then(|handle| {
                    self.runtimes
                        .get(RuntimeKind::Firecracker)
                        .and_then(|runtime| runtime.firecracker_top(&handle.id))
                })
            } else {
                None
            };
            sandboxes.push(pb::SandboxTop {
                sandbox: buffa::MessageField::some(self.sandbox_pb(record)),
                active_calls: self.gates.active(&record.id).min(u32::MAX as usize) as u32,
                cgroup: cgroup.into(),
                firecracker: firecracker.into(),
                ..Default::default()
            });
        }
        Ok(pb::TopResponse {
            monotonic_ns: crate::top::monotonic_ns(),
            host_available_memory_bytes,
            host_free_disk_bytes,
            pool,
            sandboxes,
            ..Default::default()
        })
    }

    pub fn list(
        &self,
        labels: &BTreeMap<String, String>,
        show_deleted: bool,
    ) -> Result<Vec<pb::Sandbox>> {
        Ok(self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .iter()
            .filter(|s| show_deleted || s.live())
            .filter(|s| labels.iter().all(|(k, v)| s.labels.get(k) == Some(v)))
            .map(|s| self.sandbox_pb(s))
            .collect())
    }

    fn validate_intent(intent: &Intent) -> Result<()> {
        if !intent.sandbox_id.is_empty() {
            validate_id(&intent.sandbox_id)?;
        }
        if !intent.name.is_empty() {
            validate_name(&intent.name)?;
        }
        validate_labels(&intent.labels)?;
        intent.spec.validate()
    }

    pub async fn reserve(&mut self, intent: Intent) -> Result<pb::Sandbox> {
        self.require_open()?;
        Self::validate_intent(&intent)?;
        let record = self.reserve_record(intent, false).await?;
        Ok(self.sandbox_pb(&record))
    }

    async fn reserve_record(&mut self, intent: Intent, for_create: bool) -> Result<SandboxRecord> {
        let id = if intent.sandbox_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            intent.sandbox_id.clone()
        };
        if let Some(existing) = self.catalog.record::<SandboxRecord>("sandboxes", &id)? {
            require!(
                existing.live(),
                AlreadyExists,
                "sandbox {id} was deleted; sandbox IDs are never reused"
            );
            matches_reservation(&existing, &intent.name, &intent.labels, &intent.spec)?;
            self.require_offered(&existing.spec, existing.runtime_kind)?;
            self.require_resource_policy(
                existing.resources,
                existing.runtime_kind,
                self.preserves_guest_memory(&existing)?,
            )?;
            return Ok(existing);
        }
        require!(
            !intent.name.is_empty(),
            InvalidArgument,
            "name is required for a new sandbox"
        );
        if let Some(other) = self.gates.id_of(&intent.name) {
            refuse!(
                AlreadyExists,
                "the name {:?} belongs to sandbox {other}",
                intent.name
            );
        }
        let runtime_kind = intent.spec.runtime_kind(self.config.runtime);
        self.require_offered(&intent.spec, runtime_kind)?;
        if intent.spec.snapshot.is_empty() {
            self.require_resource_policy(
                intent.spec.resources(self.config.defaults()),
                runtime_kind,
                false,
            )?;
        }
        self.capacity()?;
        let op = operation_id("reserve", &id);
        let spec = intent.spec.clone();
        // Resolution only fills caches, so nothing is journaled until the
        // reservation itself commits, together with its operation.
        let (image, origin, saved, source_disk) = if !spec.snapshot.is_empty() {
            let source = self.find_snapshot(&spec.snapshot)?;
            require!(
                spec.image.is_empty()
                    || spec.image == source.image.source_reference
                    || spec.image == source.image.pinned_reference,
                InvalidArgument,
                "spec.image {:?} conflicts with snapshot {}'s image {}",
                spec.image,
                source.name,
                source.image.pinned_reference
            );
            let generation = self.resolved_generation(&source.generation).await?;
            require!(
                generation.runtime != RuntimeKind::Firecracker
                    || runtime_kind == RuntimeKind::Firecracker,
                FailedPrecondition,
                "snapshot {} holds a firecracker sandbox's disk image; start it with runtime \
                 firecracker",
                source.name
            );
            if let Some(memory) = &generation.memory {
                let mode = |network: i32| if network == 0 { NONE } else { network };
                require!(
                    mode(spec.network) == mode(memory.network) && spec.docker == memory.docker,
                    FailedPrecondition,
                    "snapshot {} holds memory: it resumes with its source's network mode and \
                     Docker engine",
                    source.name
                );
                require!(
                    spec.resources(memory.resources.normalized()) == memory.resources.normalized(),
                    FailedPrecondition,
                    "snapshot {} holds memory: it resumes with its source's resources \
                     ({} millicpu, {} bytes, {} pids)",
                    source.name,
                    memory.resources.cpu_millis,
                    memory.resources.memory_bytes,
                    memory.resources.pids_limit
                );
            }
            (
                generation.image,
                Some(source.id),
                generation.memory,
                generation.disk_bytes,
            )
        } else {
            require!(
                !spec.image.is_empty(),
                InvalidArgument,
                "spec.image is required unless spec.snapshot is given"
            );
            image_source_allowed(&self.config, &spec.image)?;
            let platform = if spec.platform.is_empty() {
                crate::records::DEFAULT_PLATFORM
            } else {
                &spec.platform
            };
            let image = self
                .images
                .resolve(&spec.image, platform)
                .await
                .map_err(|e| {
                    e.context(fault(
                        Code::InvalidArgument,
                        format!("resolve image {}", spec.image),
                    ))
                })?;
            // guestd runs shell commands with `bash -c`; refuse before reserving.
            let base = self.images.materialize(&image).await?;
            require!(
                has_bash(&base.rootfs),
                InvalidArgument,
                "image {} has no bash (/usr/bin/bash or /bin/bash)",
                spec.image
            );
            // Ahead of time: create is then a snapshot.
            let disk_bytes = self.selected_disk_bytes(runtime_kind, spec.disk_bytes, 0, false)?;
            self.derived_base(runtime_kind, &image, disk_bytes).await?;
            (image, None, None, 0)
        };
        // The image's USER is ignored: guestd runs every command as UID 1000.
        let mut resources = match &saved {
            Some(memory) => memory.resources.normalized(),
            None => spec.resources(self.config.defaults()),
        };
        resources.disk_bytes =
            self.selected_disk_bytes(runtime_kind, spec.disk_bytes, source_disk, saved.is_some())?;
        self.require_resource_policy(resources, runtime_kind, saved.is_some())?;
        if let Some(storage) = spec.docker_storage() {
            require!(
                storage <= resources.memory_bytes,
                InvalidArgument,
                "docker.storage_bytes {storage} exceeds the memory limit {}",
                resources.memory_bytes
            );
            let base = self.images.materialize(&image).await?;
            for (tool, paths) in [("dockerd", DOCKERD), ("iptables", IPTABLES)] {
                require!(
                    paths.iter().any(|path| image_has(&base.rootfs, path)),
                    InvalidArgument,
                    "image {} has no {tool} ({}); docker.enabled needs a Docker engine image",
                    image.pinned_reference,
                    paths.join(", ")
                );
            }
        }
        let time = now();
        let record = SandboxRecord {
            id: id.clone(),
            name: Some(intent.name.clone()),
            labels: intent.labels.clone(),
            resources,
            runtime_kind,
            spec,
            image,
            state: "reserved".into(),
            revision: 1,
            desired_execution: DesiredExecution::Reserved,
            generation: 1,
            observed_generation: 1,
            status_version: 1,
            suspend_memory: false,
            controller_error: None,
            ready: false,
            ready_reason: "Reserved".into(),
            observed_at: time.clone(),
            ready_transition_time: time.clone(),
            guest_hold_token: None,
            execution_started: false,
            launch_source: match &origin {
                Some(origin) => LaunchSource::Checkpoint {
                    generation: self.snapshot_by_id(origin)?.generation,
                },
                None => LaunchSource::Image,
            },
            write_epoch: 0,
            origin,
            working: None,
            prepared_generation: None,
            planned_working: None,
            runtime: None,
            planned_runtime: None,
            checkpoint: None,
            planned_checkpoint: None,
            planned_checkpoint_revision: None,
            planned_checkpoint_epoch: None,
            planned_checkpoint_working: None,
            fence: None,
            pending_operation: None,
            error: None,
            create_time: time.clone(),
            update_time: time,
        };
        // Preparation above only fills caches. Identity/name/source validation
        // and pin acceptance are one short authority decision after all awaits.
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        self.require_open()?;
        if let Some(existing) = self.catalog.record::<SandboxRecord>("sandboxes", &id)? {
            require!(existing.live(), AlreadyExists, "sandbox {id} was deleted");
            matches_reservation(&existing, &intent.name, &intent.labels, &intent.spec)?;
            return Ok(existing);
        }
        if let Some(name) = &record.name {
            require!(
                self.gates.id_of(name).is_none(),
                AlreadyExists,
                "sandbox name {name:?} was reserved concurrently"
            );
        }
        if let Some(origin) = &record.origin {
            let source = self.snapshot_by_id(origin)?;
            self.generation(&source.generation)?;
        }
        self.capacity()?;
        if for_create {
            self.admit_resources(&record)?;
        }
        if let Begin::Known(old) =
            self.begin_with_record(&op, &intent.json("reserve", &id), &record)?
        {
            require!(
                old.state == "completed",
                FailedPrecondition,
                "reserve operation {} is {}",
                old.id,
                old.state
            );
            return self
                .catalog
                .record("sandboxes", &id)?
                .context("reserved sandbox disappeared");
        }
        let value = json!({"sandbox": serde_json::to_value(self.sandbox_pb(&record))?});
        self.catalog
            .deferred(|c| c.finish_operation(&op, value.clone()))?;
        Ok(record)
    }

    /// Whether this host offers what a spec needs (its runtime, FULL
    /// networking, a Docker engine): at reservation and again before every
    /// launch, since the operator may have turned any off since a sandbox was
    /// reserved.
    fn require_offered(&self, spec: &Spec, runtime: RuntimeKind) -> Result<()> {
        self.runtime(runtime)?;
        require!(
            spec.disk_bytes == 0 || runtime == RuntimeKind::Firecracker,
            FailedPrecondition,
            "disk_bytes requires runtime firecracker"
        );
        require!(
            self.config.resource_pool.is_some()
                || (spec.cpu_request_millis == 0 && spec.memory_request_bytes == 0),
            FailedPrecondition,
            "explicit resource requests require host resource_pool configuration"
        );
        require!(
            spec.network != FULL || self.network.is_some(),
            FailedPrecondition,
            "this host does not offer NETWORK_MODE_FULL"
        );
        require!(
            !spec.docker || self.config.docker.enabled,
            FailedPrecondition,
            "this host does not offer a Docker engine in sandboxes (host config docker.enabled)"
        );
        Ok(())
    }

    fn network_modes(&self) -> Vec<pb::NetworkMode> {
        let mut modes = vec![pb::NetworkMode::NETWORK_MODE_NONE];
        if self.network.is_some() {
            modes.push(pb::NetworkMode::NETWORK_MODE_FULL);
        }
        modes
    }

    /// Allocate an address and attach a FULL incarnation. The lease is in the
    /// catalog before the namespace exists, so recovery and the startup sweep
    /// find it. Deferred: neither survives a reboot.
    async fn attach_network(
        &mut self,
        sandbox: &str,
        incarnation: &str,
        link: crate::network::Link,
    ) -> Result<Attachment> {
        let Some(network) = &self.network else {
            refuse!(
                FailedPrecondition,
                "sandbox {sandbox} uses NETWORK_MODE_FULL, which this host no longer offers"
            );
        };
        #[cfg(test)]
        if let Some(hook) = &self.network_allocation_hook {
            hook(incarnation, true);
        }
        let address = {
            let authority = self.authority.clone();
            let _guard = authority.lock().unwrap();
            match self.catalog.record::<Lease>("leases", incarnation)? {
                Some(lease) => lease.address,
                None => {
                    let used = self
                        .catalog
                        .records::<Lease>("leases")?
                        .into_iter()
                        .map(|lease| lease.address)
                        .collect();
                    let address = network.subnet().allocate(&used).ok_or_else(|| {
                        fault(
                            Code::ResourceExhausted,
                            "the sandbox subnet has no free address",
                        )
                    })?;
                    #[cfg(test)]
                    if let Some(hook) = &self.network_allocation_hook {
                        hook(incarnation, false);
                    }
                    let lease = Lease {
                        incarnation: incarnation.into(),
                        sandbox: sandbox.into(),
                        address,
                    };
                    self.catalog
                        .deferred(|c| c.put_record("leases", incarnation, &lease))?;
                    address
                }
            }
        };
        network.attach_link(incarnation, address, link).await
    }

    /// Tear down an incarnation's network and release its address. Idempotent;
    /// a no-op for NONE incarnations.
    async fn release_network(&mut self, incarnation: &str) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.network_release_hook {
            hook(incarnation)?;
        }
        let lease = self.catalog.record::<Lease>("leases", incarnation)?;
        let leased = lease.is_some();
        if leased || crate::network::netns_path(incarnation).exists() {
            match &self.network {
                Some(network) => {
                    network
                        .detach(incarnation, lease.map(|lease| lease.address))
                        .await?
                }
                None => crate::network::detach(&self.config.network.bridge, incarnation).await?,
            }
        }
        if leased {
            self.catalog.remove_record("leases", incarnation)?;
        }
        Ok(())
    }

    /// Remove namespaces, links and leases no live incarnation owns. Runs
    /// after recovery, which stops every runtime.
    async fn sweep_network(&mut self) -> Result<()> {
        let live: std::collections::HashSet<String> = self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .into_iter()
            .filter(|r| matches!(r.state.as_str(), "running" | "paused"))
            .filter_map(|r| r.runtime.map(|runtime| runtime.id))
            .collect();
        crate::network::sweep(&self.config.network.bridge, &live).await?;
        for lease in self.catalog.records::<Lease>("leases")? {
            if !live.contains(&lease.incarnation) {
                self.catalog.remove_record("leases", &lease.incarnation)?;
            }
        }
        Ok(())
    }

    /// Provision the planned working set and incarnation, publishing incremental
    /// durable ownership before and after external effects. `reuse` is either
    /// the current writable files or a proven untouched sealed-source clone.
    /// Guest readiness is verified by the controller before public admission.
    async fn launch(
        &mut self,
        record: &mut SandboxRecord,
        source: Option<Generation>,
        reuse: Option<WorkingSet>,
    ) -> Result<()> {
        let mut timing = Timing::new("launch");
        // Callers refuse before accepting; this keeps every launch gated.
        self.require_offered(&record.spec, record.runtime_kind)?;
        let runtime_ops = self.runtime(record.runtime_kind)?;
        let working_id = record
            .planned_working
            .clone()
            .context("launch without a planned working set")?;
        let incarnation = record
            .planned_runtime
            .clone()
            .context("launch without a planned incarnation")?;
        let working = match (reuse, &source) {
            (Some(prepared), Some(source)) => {
                ensure!(
                    prepared.id == working_id,
                    "prepared working set is not the planned one"
                );
                // Prepared clones are not synced: after power loss one may be
                // missing or damaged. Replace it rather than fail the start.
                match self.storage.reopen_working(&prepared).await {
                    Ok(working) => working,
                    Err(error) => {
                        eprintln!(
                            "sandbox {}: prepared working set unusable, cloning: {error:#}",
                            record.id
                        );
                        if let Some(damaged) = self.storage.discover_working(&working_id).await? {
                            require!(
                                damaged.uuid == prepared.uuid,
                                FailedPrecondition,
                                "prepared working-set identity changed"
                            );
                            self.storage.delete_working(&prepared).await?;
                        }
                        // Never publish a new UUID under the old catalogued ID.
                        // Once the exact old object is gone, reserve a fresh ID
                        // durably so interruption after clone publication can
                        // discover/adopt the replacement without an old UUID.
                        let replacement_id = uuid::Uuid::new_v4().to_string();
                        let mut replacement = record.clone();
                        replacement.working = None;
                        replacement.planned_working = Some(replacement_id.clone());
                        replacement.prepared_generation = Some(source.id.clone());
                        self.save(&replacement)?;
                        *record = replacement;
                        self.current(record)?;
                        self.storage
                            .clone_checkpoint(&source.payload, &replacement_id)
                            .await?
                    }
                }
            }
            (Some(prepared), None) => self.storage.reopen_working(&prepared).await?,
            (None, Some(source)) => {
                self.storage
                    .clone_checkpoint(&source.payload, &working_id)
                    .await?
            }
            (None, None) => match self
                .derived_base(
                    record.runtime_kind,
                    &record.image,
                    record.resources.disk_bytes,
                )
                .await?
            {
                // The runtime's base (built once per image base): a
                // snapshot of it shares every extent, including its image.
                Some(base) => {
                    timing.step("base");
                    self.storage.clone_checkpoint(&base, &working_id).await?
                }
                None => {
                    let base = self.images.materialize(&record.image).await?;
                    timing.step("base");
                    let subvolume = base
                        .rootfs
                        .parent()
                        .and_then(Path::parent)
                        .context("base rootfs has no subvolume")?;
                    self.storage
                        .create_working(&working_id, subvolume, &base.uuid)
                        .await?
                }
            },
        };
        record.working = Some(working.clone());
        if let Some(source) = &source {
            record.prepared_generation = Some(source.id.clone());
        }
        self.save(record)?;
        self.current(record)?;
        timing.step("working set");
        // The working set's own rootfs, in place: no mount.
        let rootfs = self.storage.rootfs(&working).await?;
        // Once a microVM ran from it, the disk image is the root filesystem
        // and the directory a stale copy of the image's base.
        require!(
            record.runtime_kind == RuntimeKind::Firecracker
                || !rootfs
                    .parent()
                    .is_some_and(|bundle| bundle.join(crate::firecracker::DISK).exists()),
            FailedPrecondition,
            "sandbox {} starts from a firecracker disk image; it needs runtime firecracker",
            record.id
        );
        let resources = RuntimeResources {
            cpu_millis: Some(record.resources.cpu_millis),
            memory_bytes: Some(record.resources.memory_bytes),
            disk_bytes: (record.resources.disk_bytes != 0).then_some(record.resources.disk_bytes),
            pids_limit: record.resources.pids_limit,
            cpu_request_millis: record.resources.normalized().cpu_request_millis,
            memory_request_bytes: record.resources.normalized().memory_request_bytes,
        };
        self.current(record)?;
        let attachment = match record.spec.network == FULL {
            true => Some(
                self.attach_network(&record.id, &incarnation, runtime_ops.link())
                    .await?,
            ),
            false => None,
        };
        timing.step("network");
        let restored = source.as_ref().and_then(|source| source.memory.clone());
        if restored.is_none() {
            record.guest_hold_token = None;
        }
        self.writer_attempt(record)?;
        let runtime = match &restored {
            None => {
                runtime_ops
                    .launch(
                        &incarnation,
                        &rootfs,
                        &resources,
                        &record.image.config.env,
                        attachment.as_ref(),
                        record.spec.docker_storage(),
                    )
                    .await?
            }
            Some(_) => {
                runtime_ops
                    .restore(
                        &incarnation,
                        &rootfs,
                        &resources,
                        &record.image.config.env,
                        attachment.as_ref(),
                        record.spec.docker_storage(),
                    )
                    .await?
            }
        };
        record.runtime = Some(runtime);
        if let Some(memory) = &restored {
            record.guest_hold_token = Some(memory.hold_token.clone());
        }
        self.save(record)?;
        self.current(record)?;
        timing.step("runtime");
        if let Some(memory) = restored {
            // The guest was saved drained and held: open it again (admission
            // stays closed by the caller's fence until it finishes).
            let state = std::mem::replace(&mut record.state, "running".into());
            self.writer_attempt(record)?;
            let released = self.release(&record.id, &memory.hold_token).await;
            record.state = state;
            self.save(record)?;
            released?;
            record.guest_hold_token = None;
            self.save(record)?;
            timing.step("release");
        }
        Ok(())
    }

    /// A runtime's own base for an image (`RuntimeOps::needs_base`): built
    /// once per image base, ahead of any create, as a read-only subvolume
    /// derived from it (a writable snapshot the runtime prepares, then sealed
    /// as a checkpoint); `None` for runtimes that use the image base itself.
    /// Interrupted builds leave an unreferenced working set and a pending
    /// checkpoint, both swept at startup.
    async fn derived_base(
        &mut self,
        kind: RuntimeKind,
        image: &crate::images::ResolvedImage,
        disk_bytes: u64,
    ) -> Result<Option<crate::storage::Checkpoint>> {
        let runtime = self.runtime(kind)?;
        if !runtime.needs_base() {
            return Ok(None);
        }
        let base = self.images.materialize(image).await?;
        let key = format!("{}:{}:{disk_bytes}", kind.name(), base.uuid);
        let keyed = {
            let mut locks = self.derived_locks.lock().await;
            locks.entry(key.clone()).or_default().clone()
        };
        let _build = keyed.lock().await;
        if let Some(derived) = self.catalog.record::<DerivedBase>("derived_bases", &key)? {
            match self
                .storage
                .discover_checkpoint(&derived.checkpoint.id)
                .await?
            {
                Some(checkpoint) => return Ok(Some(checkpoint)),
                None => self.catalog.remove_record("derived_bases", &key)?,
            }
        }
        let mut timing = Timing::new("derived base");
        let staging = uuid::Uuid::new_v4().to_string();
        let id = uuid::Uuid::new_v4().to_string();
        self.catalog
            .put_record("pending_derived_bases", &id, &json!({"key": key}))?;
        let subvolume = base
            .rootfs
            .parent()
            .and_then(Path::parent)
            .context("base rootfs has no subvolume")?;
        let working = self
            .storage
            .create_working(&staging, subvolume, &base.uuid)
            .await?;
        let built = async {
            let rootfs = self.storage.rootfs(&working).await?;
            runtime
                .prepare_base(&rootfs, (disk_bytes != 0).then_some(disk_bytes))
                .await?;
            timing.step("prepare");
            self.storage.checkpoint(&working, &id).await
        }
        .await;
        self.storage.delete_working(&working).await?;
        let checkpoint = built.with_context(|| {
            format!(
                "build the {} base of image {}",
                kind.name(),
                image.pinned_reference
            )
        })?;
        self.catalog.put_record(
            "derived_bases",
            &key,
            &DerivedBase {
                base_uuid: base.uuid.clone(),
                runtime: kind,
                checkpoint: checkpoint.clone(),
                create_time: now(),
            },
        )?;
        self.catalog.remove_record("pending_derived_bases", &id)?;
        timing.step("sealed");
        Ok(Some(checkpoint))
    }

    fn recovery_error(
        &self,
        record: &mut SandboxRecord,
        op: &str,
        error: &anyhow::Error,
    ) -> Result<Operation> {
        record.state = "recovery_required".into();
        record.ready = false;
        record.ready_reason = "SnapshotThawUnknown".into();
        record.controller_error = Some(format!("{error:#}"));
        record.observed_at = now();
        record.error = Some(format!("{error:#}"));
        record.fence = Some(op.into());
        record.pending_operation = Some(op.into());
        record.update_time = now();
        self.save(record)?;
        self.catalog
            .fail_operation(op, code_of(error).as_str(), &format!("{error:#}"), true)
    }

    /// Close the guest to new work. `Ok(None)`: held. `Ok(Some(reason))`: the
    /// guest is busy or held by another token.
    async fn hold(&mut self, id: &str, token: &str) -> Result<Option<String>> {
        let client = self.gates.client(id)?;
        let request = pb::HoldRequest {
            token: token.into(),
            ..Default::default()
        };
        match client
            .hold_with_options(request, CallOptions::default().with_timeout(GUEST_CALL))
            .await
        {
            Ok(_) => Ok(None),
            Err(error)
                if matches!(
                    error.code,
                    ErrorCode::Unavailable | ErrorCode::FailedPrecondition
                ) =>
            {
                // Generic unavailable is not evidence of genuine guest busy.
                // Old guest binaries expose structured call/hold state via
                // GetGuest, so no new guest protocol is required.
                let guest = client
                    .get_guest_with_options(
                        pb::GetGuestRequest::default(),
                        CallOptions::default().with_timeout(GUEST_CALL),
                    )
                    .await
                    .map_err(|probe| {
                        fault(
                            Code::Unavailable,
                            format!("guest Hold failed and guest state is unknown: {probe}"),
                        )
                    })?
                    .into_owned();
                if guest.active_calls > 0 {
                    Ok(Some(format!(
                        "{} guest calls are active",
                        guest.active_calls
                    )))
                } else if !guest.hold_token.is_empty() && guest.hold_token != token {
                    Ok(Some("guest is held by another operation".into()))
                } else {
                    Err(fault(
                        Code::Unavailable,
                        format!("guest Hold failed: {error}"),
                    ))
                }
            }
            Err(error) => Err(anyhow::anyhow!("guest Hold failed: {error}")),
        }
    }

    async fn release(&mut self, id: &str, token: &str) -> Result<()> {
        let client = self.gates.client(id)?;
        let request = pb::ReleaseRequest {
            token: token.into(),
            ..Default::default()
        };
        client
            .release_with_options(request, CallOptions::default().with_timeout(GUEST_CALL))
            .await
            .map_err(|error| anyhow::anyhow!("guest Release failed: {error}"))?;
        Ok(())
    }

    /// With admission already closed: wait for proxied calls to end, then hold
    /// the guest. `Ok(Some(reason))` when it is still busy.
    async fn drain_and_hold(&mut self, id: &str, token: &str) -> Result<Option<String>> {
        if !self.gates.drain(id, DRAIN).await {
            return Ok(Some(format!(
                "{} proxied calls are still active",
                self.gates.active(id)
            )));
        }
        self.hold(id, token).await
    }

    /// With `memory`, the guest's memory and device state are saved too
    /// (`RuntimeOps::save_memory`), and the generation starts warm.
    async fn suspend(
        &mut self,
        record: &mut SandboxRecord,
        previous_state: &str,
        memory: bool,
    ) -> Result<()> {
        let mut saved = None;
        if previous_state == "suspended" {
            // Cleanup: keep an untouched clone of the selected checkpoint, replace
            // anything else.
            if record.prepared_generation.is_none()
                || record.prepared_generation != record.checkpoint
            {
                self.retire_working(record).await?;
                self.prepare_next(record).await;
            }
            return Ok(());
        }
        if let Some(runtime) = record.runtime.clone() {
            let token = if memory && previous_state == "paused" {
                record
                    .guest_hold_token
                    .clone()
                    .context("paused memory suspension has no owned Hold token")?
            } else {
                record
                    .guest_hold_token
                    .clone()
                    .or_else(|| record.fence.clone())
                    .context("suspend without an owned hold or admission fence")?
            };
            // A paused guest is drained and held already; its memory is
            // saved as it stands.
            let held = memory && previous_state == "paused";
            if previous_state == "paused" && !held {
                self.retire_checkpoint_plan(record).await?;
                self.writer_attempt(record)?;
                self.runtime(record.runtime_kind)?
                    .resume(&runtime.id)
                    .await?;
                self.gates.reconnectable(&record.id);
            }
            record.ready_reason = "GuestUnresponsive".into();
            let busy = match held {
                true => None,
                false => self.drain_and_hold(&record.id, &token).await?,
            };
            if let Some(reason) = busy {
                if previous_state == "paused" {
                    self.gates.disconnect(&record.id);
                    self.runtime(record.runtime_kind)?
                        .pause(&runtime.id)
                        .await?;
                }
                // Accepted desired suspension remains pending. A busy guest
                // is retried, never an implicit rollback to Running.
                record.ready_reason = "GuestBusy".into();
                self.save(record)?;
                refuse!(
                    Unavailable,
                    "sandbox {} is busy: {reason}; nothing was suspended",
                    record.id
                );
            }
            record.guest_hold_token = Some(token.clone());
            self.save(record)?;
            self.current(record)?;
            record.ready_reason = "Suspending".into();
            self.gates.disconnect(&record.id);
            if memory {
                let working = match &record.working {
                    Some(working) => working.clone(),
                    None => self
                        .working_or_planned(record)
                        .await?
                        .context("live sandbox has no working set")?,
                };
                let rootfs = self.storage.rootfs(&working).await?;
                self.current(record)?;
                self.runtime(record.runtime_kind)?
                    .save_memory(&runtime.id, &rootfs)
                    .await?;
                saved = Some(SavedMemory {
                    hold_token: token,
                    resources: record.resources,
                    network: record.spec.network,
                    docker: record.spec.docker,
                });
            } else {
                self.runtime(record.runtime_kind)?.stop(&runtime.id).await?;
            }
            self.runtime(record.runtime_kind)?
                .delete(&runtime.id)
                .await?;
            self.prove_absent(record.runtime_kind, &runtime.id).await?;
            self.release_network(&runtime.id).await?;
            // Writer absence is proven even if sealing/publication fails next.
            // Retain the planned identity for idempotent cleanup, not a false
            // observed Running/Paused phase during diagnostic persistence.
            record.runtime = None;
            record.guest_hold_token = None;
            record.state = "recovery_required".into();
        }
        self.adopt_working(record).await?;
        self.current(record)?;
        let working = match &record.working {
            Some(working) => working.clone(),
            None => self
                .storage
                .discover_working(
                    record
                        .planned_working
                        .as_deref()
                        .context("no recoverable user working set")?,
                )
                .await?
                .context("planned working set is missing")?,
        };
        record.working = Some(working.clone());
        let plan_matches = record.planned_checkpoint_revision == Some(record.revision)
            && record.planned_checkpoint_epoch == Some(record.write_epoch)
            && record.planned_checkpoint_working.as_deref() == Some(&working.id);
        if record.planned_checkpoint.is_some() && !plan_matches {
            self.retire_checkpoint_plan(record).await?;
        }
        let generation_id = record.planned_checkpoint.clone().unwrap_or_else(|| {
            operation_id("generation", &format!("{}:{}", record.id, record.revision))
        });
        record.planned_checkpoint = Some(generation_id.clone());
        record.planned_checkpoint_revision = Some(record.revision);
        record.planned_checkpoint_epoch = Some(record.write_epoch);
        record.planned_checkpoint_working = Some(working.id.clone());
        self.save(record)?;
        self.current(record)?;
        let payload = match self.storage.discover_checkpoint(&generation_id).await? {
            Some(payload) => payload,
            None => self.storage.checkpoint(&working, &generation_id).await?,
        };
        let old = record.checkpoint.clone();
        let generation = Generation {
            id: generation_id.clone(),
            source: record.id.clone(),
            image: record.image.clone(),
            payload,
            create_time: now(),
            consistency: match saved {
                Some(_) => "memory",
                None => "filesystem/crash",
            }
            .into(),
            runtime: record.runtime_kind,
            disk_bytes: record.resources.disk_bytes,
            memory: saved,
        };
        self.publish_sealed_checkpoint(record, &generation).await?;
        self.retire_working(record).await?;
        if let Some(old) = old {
            self.gc_generation(&old).await?;
        }
        self.prepare_next(record).await;
        Ok(())
    }

    /// Persist actual sealed progress without exposing a split memory-generation
    /// publication. A superseding command keeps its intent/operation; the old
    /// worker remains fenced after this durable status/provenance publication.
    pub(super) async fn publish_sealed_checkpoint(
        &mut self,
        record: &mut SandboxRecord,
        generation: &Generation,
    ) -> Result<()> {
        let mut selected = record.clone();
        selected.checkpoint = Some(generation.id.clone());
        selected.launch_source = LaunchSource::Checkpoint {
            generation: generation.id.clone(),
        };
        selected.prepared_generation = Some(generation.id.clone());
        selected.state = "suspended".into();
        selected.runtime = None;
        selected.planned_runtime = None;
        selected.guest_hold_token = None;
        selected.fence = None;
        selected.ready = false;
        selected.planned_checkpoint = None;
        selected.planned_checkpoint_revision = None;
        selected.planned_checkpoint_epoch = None;
        selected.planned_checkpoint_working = None;
        {
            let authority = self.authority.clone();
            let _guard = authority.lock().unwrap();
            let latest = self.find(&record.id)?;
            require!(
                latest.write_epoch == record.write_epoch
                    && latest.working.as_ref().map(|w| (&w.id, &w.uuid))
                        == record.working.as_ref().map(|w| (&w.id, &w.uuid))
                    && latest.planned_working == record.planned_working,
                Aborted,
                "checkpoint source changed before sealed publication"
            );
            if let Some(existing) = self
                .catalog
                .record::<Generation>("generations", &generation.id)?
            {
                require!(
                    serde_json::to_value(&existing)? == serde_json::to_value(generation)?,
                    FailedPrecondition,
                    "sealed generation identity was already published differently"
                );
            }
            let merged = self.merge_status(&selected)?;
            self.catalog.publish_checkpoint(
                &generation.id,
                generation,
                &record.id,
                &merged,
                &owner(&record.id),
                &sandbox_pins(&merged),
            )?;
            self.gates.sync(&merged);
            // Keep the caller's original command epoch for supersession fencing,
            // but expose selected progress only after the entire transaction committed.
            *record = selected;
        }
        #[cfg(test)]
        if let Some(hook) = self.sealed_publication_hook.clone() {
            hook().await?;
        }
        self.current(record)
    }

    /// Clone the selected checkpoint ahead of time so a cold start skips the
    /// snapshot. Best effort: suspension already succeeded, and start clones
    /// on demand when no prepared working set is present.
    async fn prepare_next(&mut self, record: &mut SandboxRecord) {
        let result = async {
            // Capture uniquely: a shared &Host held across await would need Sync.
            let this = &mut *self;
            this.current(record)?;
            let checkpoint = record
                .checkpoint
                .clone()
                .context("no selected checkpoint")?;
            let generation = this.generation(&checkpoint)?;
            let id = uuid::Uuid::new_v4().to_string();
            // Durable before the subvolume exists, so a crash cannot leak it.
            record.planned_working = Some(id.clone());
            this.save(record)?;
            let working = this
                .storage
                .clone_checkpoint(&generation.payload, &id)
                .await?;
            record.working = Some(working);
            record.prepared_generation = Some(checkpoint);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            eprintln!(
                "sandbox {}: could not prepare a working set: {error:#}",
                record.id
            );
            if record.working.is_none()
                && let Some(id) = record.planned_working.clone()
                && let Ok(Some(partial)) = self.storage.discover_working(&id).await
                && self.storage.delete_working(&partial).await.is_ok()
            {
                record.planned_working = None;
            }
        }
    }

    async fn retire_working(&mut self, record: &mut SandboxRecord) -> Result<()> {
        self.current(record)?;
        if let Some(working) = self.working_or_planned(record).await? {
            self.storage.delete_working(&working).await?;
        }
        record.working = None;
        record.planned_working = None;
        record.prepared_generation = None;
        self.save(record)
    }

    /// The recorded working set, or a planned creation whose physical publication
    /// preceded the next incremental catalog progress commit.
    async fn working_or_planned(&mut self, record: &SandboxRecord) -> Result<Option<WorkingSet>> {
        Ok(match (&record.working, &record.planned_working) {
            (Some(working), _) => Some(working.clone()),
            (None, Some(id)) => self.storage.discover_working(id).await?,
            (None, None) => None,
        })
    }

    /// Recover planned working-set ownership across a partial progress commit.
    /// There is nothing to unmount: the rootfs is the working set itself.
    async fn adopt_working(&mut self, record: &mut SandboxRecord) -> Result<()> {
        if record.working.is_none() {
            record.working = self.working_or_planned(record).await?;
        }
        self.save(record)
    }

    /// Capture a running or paused sandbox's root filesystem (its working set) without stopping it:
    /// flush the guest's writes (`sync` through the guest connection; a
    /// paused guest drained before it froze), freeze the runtime, snapshot
    /// the working set read-only, thaw, record it as a new generation. State,
    /// revision and admission are unchanged; proxied calls just stall for the
    /// freeze.
    async fn capture_live(&mut self, record: &SandboxRecord) -> Result<Generation> {
        let mut timing = Timing::new("live snapshot");
        let runtime_ops = self.runtime(record.runtime_kind)?;
        let runtime = record
            .runtime
            .clone()
            .context("live sandbox has no runtime")?;
        let working = record
            .working
            .clone()
            .context("live sandbox has no working set")?;
        let running = record.state == "running";
        // Named before it exists, so a crash between the snapshot and its
        // generation record leaves something the startup sweep can delete.
        let id = uuid::Uuid::new_v4().to_string();
        self.catalog
            .put_record("pending_generations", &id, &json!({"source": record.id}))?;
        timing.step("record");
        let frozen = std::time::Instant::now();
        // A runtime that can freeze the guest's filesystem does (a clean
        // snapshot); otherwise the guest's `sync` flushes it.
        let quiesced = running && runtime_ops.quiesce(&runtime.id).await?;
        if running && !quiesced {
            self.guest_sync(&record.id).await?;
        }
        timing.step(if quiesced { "quiesce" } else { "guest sync" });
        let paused = match running {
            true => runtime_ops.pause(&runtime.id).await,
            false => Ok(()),
        };
        timing.step("pause");
        let captured = match paused {
            Ok(()) => self.storage.checkpoint(&working, &id).await,
            Err(error) => Err(error.context("freeze the sandbox for a live snapshot")),
        };
        timing.step("snapshot");
        // Thaw on every path: a pause that failed may have frozen it anyway.
        let thawed = match (running, captured.is_ok()) {
            (false, _) => Ok(()),
            (true, true) => runtime_ops.resume(&runtime.id).await,
            (true, false) => runtime_ops.recover_pause(&runtime.id).await,
        };
        timing.step("resume");
        if quiesced && let Err(error) = runtime_ops.unquiesce(&runtime.id).await {
            // The guest thaws by itself once the connection is gone.
            eprintln!(
                "sandbox {}: thaw after a live snapshot: {error:#}",
                record.id
            );
        }
        let freeze = frozen.elapsed();
        timing.step("thaw");
        if Timing::enabled() || freeze > Duration::from_millis(500) {
            eprintln!(
                "sandbox {}: live snapshot froze it for {freeze:?}",
                record.id
            );
        }
        if let Err(error) = thawed {
            let mut record = record.clone();
            let op = operation_id("thaw", &uuid::Uuid::new_v4().to_string());
            self.catalog
                .begin_operation(&op, &json!({"action":"thaw","target":record.id}))?;
            self.recovery_error(&mut record, &op, &error)?;
            return Err(error.context("the sandbox could not be thawed after a live snapshot"));
        }
        let payload = captured?;
        let generation = Generation {
            id: id.clone(),
            source: record.id.clone(),
            image: record.image.clone(),
            payload,
            create_time: now(),
            consistency: "filesystem/live".into(),
            runtime: record.runtime_kind,
            disk_bytes: if record.runtime_kind == RuntimeKind::Firecracker {
                self.storage.working_disk_bytes(&working).await?
            } else {
                0
            },
            memory: None,
        };
        // Still pending: create_snapshot clears it once the snapshot record
        // pins the generation, so a failure in between leaves it to the sweep.
        self.catalog.put_record("generations", &id, &generation)?;
        Ok(generation)
    }

    /// Make every completed write in the guest reach the working set.
    async fn guest_sync(&mut self, id: &str) -> Result<()> {
        let client = self.gates.client(id)?;
        let request = pb::RunRequest {
            process: buffa::MessageField::some(pb::ProcessSpec {
                argv: vec!["sync".into()],
                working_directory: "/".into(),
                timeout_ms: SYNC_TIMEOUT.as_millis() as u64,
                ..Default::default()
            }),
            ..Default::default()
        };
        let failed = |message: String| {
            fault(
                Code::Unavailable,
                format!("could not flush the guest's writes: {message}"),
            )
        };
        let mut stream = client
            .run_with_options(
                request,
                CallOptions::default().with_timeout(SYNC_TIMEOUT + GUEST_CALL),
            )
            .await
            .map_err(|e| failed(e.to_string()))?;
        let mut code = None;
        while let Some(message) = stream
            .message::<pb::RunResponse>()
            .await
            .map_err(|e| failed(e.to_string()))?
        {
            use pb::__buffa::oneof::process_event::Event;
            if let Some(Event::Exited(exited)) = message
                .to_owned_message()
                .event
                .into_option()
                .and_then(|e| e.event)
            {
                code = Some(exited.exit_code);
            }
        }
        match code {
            Some(0) => Ok(()),
            other => Err(failed(format!("sync exited with {other:?}"))),
        }
    }

    pub async fn create_snapshot(&mut self, value: &str, name: &str) -> Result<pb::Snapshot> {
        self.require_open()?;
        validate_snapshot_name(name)?;
        let source = self.find(value)?;
        for record in self.catalog.records::<NamedSnapshot>("snapshots")? {
            if !record.deleted && record.name == name {
                require!(
                    record.source == source.id,
                    AlreadyExists,
                    "snapshot name {name:?} belongs to a snapshot of sandbox {}",
                    record.source
                );
                let references = self.catalog.references(&snapshot_key(&record.id))?;
                return Ok(record.to_pb(references));
            }
        }
        let generation = match source.state.as_str() {
            "suspended" => self.generation(
                source
                    .checkpoint
                    .as_deref()
                    .context("suspended source has no checkpoint")?,
            )?,
            "running" | "paused" if source.pending_operation.is_none() => {
                self.capture_live(&source).await?
            }
            state => refuse!(
                FailedPrecondition,
                "a snapshot needs a running, paused or suspended sandbox; {} is {state}",
                source.id
            ),
        };
        let op = uuid::Uuid::new_v4().to_string();
        let mut timing = Timing::new("snapshot record");
        let named = NamedSnapshot {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
            source: source.id.clone(),
            generation: generation.id.clone(),
            image: generation.image.clone(),
            create_time: now(),
            deleted: false,
            runtime: generation.runtime,
            memory: generation.memory.is_some(),
        };
        // Final name validation and pin publication exclude concurrent
        // snapshot deletion/GC, but no authority guard covers capture I/O.
        let authority = self.authority.clone();
        let _guard = authority.lock().unwrap();
        for existing in self.catalog.records::<NamedSnapshot>("snapshots")? {
            if !existing.deleted && existing.name == name {
                require!(
                    existing.source == source.id,
                    AlreadyExists,
                    "snapshot name {name:?} was allocated concurrently"
                );
                return Ok(existing.to_pb(self.catalog.references(&snapshot_key(&existing.id))?));
            }
        }
        self.generation(&generation.id)?;
        self.catalog.deferred(|catalog| {
            catalog.begin_operation(
                &op,
                &json!({"action":"create_snapshot","target":source.id,"name":name}),
            )?;
            catalog.put_record_and_pins(
                "snapshots",
                &named.id,
                &named,
                &snapshot_key(&named.id),
                &[generation_key(&generation.id)],
            )?;
            // A live capture's generation is pinned now.
            catalog.remove_record("pending_generations", &generation.id)
        })?;
        let snapshot = named.to_pb(Vec::new());
        self.catalog
            .finish_operation(&op, json!({"snapshot": serde_json::to_value(&snapshot)?}))?;
        timing.step("committed");
        Ok(snapshot)
    }

    /// Freeze a deletion reference before waiting for its source effect lock.
    /// UUID lookup includes tombstones so retries can finish owned cleanup.
    pub(crate) fn snapshot_for_delete(&self, value: &str) -> Result<(String, String)> {
        let named = match snapshot_reference(value)? {
            Reference::Id(id) => self
                .catalog
                .record::<NamedSnapshot>("snapshots", id)?
                .ok_or_else(|| fault(Code::NotFound, format!("no snapshot {id}")))?,
            Reference::Name(_) => self.find_snapshot(value)?,
        };
        Ok((named.id, named.source))
    }

    pub fn get_snapshot(&self, value: &str) -> Result<pb::Snapshot> {
        let named = self.find_snapshot(value)?;
        let references = self.catalog.references(&snapshot_key(&named.id))?;
        Ok(named.to_pb(references))
    }

    pub fn list_snapshots(&self) -> Result<Vec<pb::Snapshot>> {
        self.catalog
            .records::<NamedSnapshot>("snapshots")?
            .into_iter()
            .filter(|s| !s.deleted)
            .map(|s| Ok(s.to_pb(self.catalog.references(&snapshot_key(&s.id))?)))
            .collect()
    }

    pub async fn delete_snapshot(&mut self, value: &str) -> Result<()> {
        self.require_open()?;
        let (named, op) = {
            let authority = self.authority.clone();
            let _guard = authority.lock().unwrap();
            let mut named = match snapshot_reference(value)? {
                Reference::Id(id) => self
                    .catalog
                    .record::<NamedSnapshot>("snapshots", id)?
                    .ok_or_else(|| fault(Code::NotFound, format!("no snapshot {id}")))?,
                Reference::Name(_) => self.find_snapshot(value)?,
            };
            let op = operation_id("delete_snapshot", &named.id);
            if named.deleted
                && self
                    .catalog
                    .operation(&op)?
                    .is_some_and(|o| o.state == "completed")
            {
                return Ok(());
            }
            let references = self.catalog.references(&snapshot_key(&named.id))?;
            require!(
                references.is_empty(),
                FailedPrecondition,
                "snapshot {} is referenced by {}",
                named.id,
                references.join(", ")
            );
            self.catalog
                .begin_operation(&op, &json!({"action":"delete_snapshot","target":named.id}))?;
            named.deleted = true;
            self.catalog.put_record_and_pins(
                "snapshots",
                &named.id,
                &named,
                &snapshot_key(&named.id),
                &[],
            )?;
            (named, op)
        };
        self.gc_generation(&named.generation).await?;
        self.catalog.finish_operation(&op, json!({}))?;
        Ok(())
    }

    /// Delete only the exact catalog-authorized payload. Missing storage is an
    /// idempotent completion, including a crash after physical deletion but
    /// before the catalog finalizer. Permission and identity failures propagate.
    async fn delete_checkpoint_owned(
        &mut self,
        payload: &crate::storage::Checkpoint,
    ) -> Result<()> {
        let same = |actual: &crate::storage::Checkpoint| {
            actual.id == payload.id
                && actual.uuid == payload.uuid
                && actual.filesystem_profile == payload.filesystem_profile
        };
        match self.storage.discover_checkpoint(&payload.id).await? {
            None => return Ok(()),
            Some(actual) => require!(
                same(&actual),
                FailedPrecondition,
                "checkpoint payload identity changed during cleanup"
            ),
        }
        match self.storage.delete_checkpoint(payload).await {
            Ok(()) => Ok(()),
            Err(error) => match self.storage.discover_checkpoint(&payload.id).await? {
                None => Ok(()),
                Some(actual) => {
                    require!(
                        same(&actual),
                        FailedPrecondition,
                        "checkpoint payload identity changed during cleanup"
                    );
                    Err(error)
                }
            },
        }
    }

    /// Retire an unselected capture before its working files can change. Keep
    /// the plan durable until exact-payload cleanup succeeds; selected/pinned
    /// generations retain their independent catalog ownership.
    pub(super) async fn retire_checkpoint_plan(
        &mut self,
        record: &mut SandboxRecord,
    ) -> Result<()> {
        let Some(id) = record.planned_checkpoint.clone() else {
            return Ok(());
        };
        self.current(record)?;
        if record.checkpoint.as_deref() != Some(&id) {
            if self
                .catalog
                .record::<Generation>("generations", &id)?
                .is_some()
                || self
                    .catalog
                    .record::<Generation>("pending_generation_gc", &id)?
                    .is_some()
            {
                self.gc_generation(&id).await?;
            } else if let Some(payload) = self.storage.discover_checkpoint(&id).await? {
                self.delete_checkpoint_owned(&payload).await?;
            }
        }
        record.planned_checkpoint = None;
        record.planned_checkpoint_revision = None;
        record.planned_checkpoint_epoch = None;
        record.planned_checkpoint_working = None;
        self.save(record)?;
        self.current(record)
    }

    async fn gc_generation(&mut self, id: &str) -> Result<()> {
        let generation = {
            let authority = self.authority.clone();
            let _guard = authority.lock().unwrap();
            if !self.catalog.references(&generation_key(id))?.is_empty() {
                return Ok(());
            }
            let generation = self
                .catalog
                .record::<Generation>("generations", id)?
                .or(self
                    .catalog
                    .record::<Generation>("pending_generation_gc", id)?);
            if let Some(generation) = &generation {
                // Retire the logical source before deleting storage. New pins
                // require an active generation and cannot race this decision.
                // Retain payload identity durably for failed/crashed cleanup.
                self.catalog
                    .put_record("pending_generation_gc", id, generation)?;
                self.catalog.remove_record("generations", id)?;
                self.catalog
                    .put_record("generation_tombstones", id, &json!({"deleting":true}))?;
            }
            generation
        };
        if let Some(generation) = generation {
            self.delete_checkpoint_owned(&generation.payload).await?;
            let authority = self.authority.clone();
            let _guard = authority.lock().unwrap();
            self.catalog.remove_record("pending_generation_gc", id)?;
            self.catalog
                .put_record("generation_tombstones", id, &json!({"deleted":true}))?;
        }
        Ok(())
    }

    pub fn operation(&self, id: &str) -> Result<pb::Operation> {
        validate_id(id)?;
        let operation = self
            .catalog
            .operation(id)?
            .ok_or_else(|| fault(Code::NotFound, format!("no operation {id}")))?;
        operation_pb(operation)
    }

    /// Delete working sets no record names, including leftovers from legacy
    /// deferred Create intents and interrupted cache/snapshot work. Modern
    /// accepted intent and ownership are durable. Runs before serving only.
    async fn sweep_orphans(&mut self) -> Result<()> {
        self.storage.sweep_staging().await?;
        for id in self.catalog.record_ids("pending_generation_gc")? {
            self.gc_generation(&id).await?;
        }
        // Derived bases whose build was interrupted before their record.
        let derived: std::collections::HashSet<String> = self
            .catalog
            .records::<DerivedBase>("derived_bases")?
            .into_iter()
            .map(|base| base.checkpoint.id)
            .collect();
        for id in self.catalog.record_ids("pending_derived_bases")? {
            if !derived.contains(&id)
                && let Some(orphan) = self.storage.discover_checkpoint(&id).await?
            {
                eprintln!("deleting unrecorded derived base {id}");
                self.storage.delete_checkpoint(&orphan).await?;
            }
            self.catalog.remove_record("pending_derived_bases", &id)?;
        }
        // Live captures interrupted before a snapshot record pinned them:
        // a checkpoint without a generation, or an unpinned generation.
        for id in self.catalog.record_ids("pending_generations")? {
            if self
                .catalog
                .record::<Generation>("generations", &id)?
                .is_some()
            {
                eprintln!("collecting unpinned live snapshot {id}");
                self.gc_generation(&id).await?;
            } else if let Some(orphan) = self.storage.discover_checkpoint(&id).await? {
                eprintln!("deleting unrecorded live snapshot {id}");
                self.storage.delete_checkpoint(&orphan).await?;
            }
            self.catalog.remove_record("pending_generations", &id)?;
        }
        let referenced: std::collections::HashSet<String> = self
            .catalog
            .records::<SandboxRecord>("sandboxes")?
            .into_iter()
            .flat_map(|r| [r.working.map(|w| w.id), r.planned_working])
            .flatten()
            .collect();
        for id in self.storage.working_ids().await? {
            if !referenced.contains(&id)
                && let Some(orphan) = self.storage.discover_working(&id).await?
            {
                eprintln!("deleting unreferenced working set {id}");
                self.storage.delete_working(&orphan).await?;
            }
        }
        Ok(())
    }
}

/// Return a lifecycle operation's recorded outcome.
fn replay(old: Operation) -> Result<pb::Sandbox> {
    match old.state.as_str() {
        "completed" => {
            let value = old.result.context("completed operation has no result")?;
            Ok(serde_json::from_value(value["sandbox"].clone())
                .context("decode recorded sandbox")?)
        }
        "failed" | "recovery_required" => Err(crate::error::Fault {
            code: code_from_connect(crate::error::recorded(old.error_code.as_deref(), None).code),
            message: crate::error::redact(old.error.as_deref().unwrap_or_default()),
        }
        .into()),
        state => refuse!(
            FailedPrecondition,
            "operation {} was interrupted ({state}); its sandbox requires recovery",
            old.id
        ),
    }
}

/// GetHost's `check_error`: the probe's failure, redacted like every client
/// message (the probe names paths below the data directory).
fn check_error(result: &Result<()>) -> String {
    match result {
        Ok(()) => String::new(),
        Err(error) => crate::error::redact(&format!("{error:#}")),
    }
}

fn code_from_connect(code: ErrorCode) -> Code {
    match code {
        ErrorCode::NotFound => Code::NotFound,
        ErrorCode::AlreadyExists => Code::AlreadyExists,
        ErrorCode::FailedPrecondition => Code::FailedPrecondition,
        ErrorCode::Aborted => Code::Aborted,
        ErrorCode::Unavailable => Code::Unavailable,
        ErrorCode::ResourceExhausted => Code::ResourceExhausted,
        ErrorCode::InvalidArgument => Code::InvalidArgument,
        ErrorCode::Unimplemented => Code::Unimplemented,
        ErrorCode::PermissionDenied => Code::PermissionDenied,
        _ => Code::Internal,
    }
}

/// The API form of a recorded operation.
pub fn operation_pb(operation: Operation) -> Result<pb::Operation> {
    use pb::__buffa::oneof::operation::Result as Outcome;
    use pb::OperationState::*;
    let state = match operation.state.as_str() {
        "pending" => OPERATION_STATE_PENDING,
        "completed" => OPERATION_STATE_COMPLETED,
        "failed" => OPERATION_STATE_FAILED,
        "recovery_required" => OPERATION_STATE_RECOVERY_REQUIRED,
        _ => OPERATION_STATE_UNSPECIFIED,
    };
    let result = match &operation.result {
        Some(value) if value.get("sandbox").is_some() => Some(Outcome::from(
            serde_json::from_value::<pb::Sandbox>(value["sandbox"].clone())
                .context("decode recorded sandbox")?,
        )),
        Some(value) if value.get("snapshot").is_some() => Some(Outcome::from(
            serde_json::from_value::<pb::Snapshot>(value["snapshot"].clone())
                .context("decode recorded snapshot")?,
        )),
        _ => None,
    };
    let outcome = match operation.state.as_str() {
        "completed" => pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
        "failed"
            if operation.error_code.as_deref() == Some("aborted")
                && operation
                    .error
                    .as_deref()
                    .is_some_and(|message| message.starts_with("superseded by ")) =>
        {
            pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED
        }
        "failed" => pb::OperationOutcome::OPERATION_OUTCOME_FAILED,
        _ => pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
    };
    Ok(pb::Operation {
        generation: operation.generation,
        outcome: outcome.into(),
        id: operation.id,
        action: operation.action,
        target: operation.target,
        state: state.into(),
        error_code: operation.error_code.unwrap_or_default(),
        error_message: crate::error::redact(operation.error.as_deref().unwrap_or_default()),
        result,
        ..Default::default()
    })
}

/// Phase latencies for one host operation, written to the service's stderr
/// (the journal) only when hostd runs with `BRUH_RUNSC_TIMING` set.
pub(crate) struct Timing {
    label: &'static str,
    start: std::time::Instant,
    last: std::time::Instant,
    steps: Vec<String>,
}
impl Timing {
    pub(crate) fn enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("BRUH_RUNSC_TIMING").is_some())
    }
    pub(crate) fn new(label: &'static str) -> Self {
        let now = std::time::Instant::now();
        Self {
            label,
            start: now,
            last: now,
            steps: Vec::new(),
        }
    }
    pub(crate) fn step(&mut self, name: &str) {
        if Self::enabled() {
            let now = std::time::Instant::now();
            self.steps.push(format!(
                "{name} {:.1}ms",
                (now - self.last).as_secs_f64() * 1e3
            ));
            self.last = now;
        }
    }
}
impl Drop for Timing {
    fn drop(&mut self) {
        if Self::enabled() {
            eprintln!(
                "timing {}: {:.1}ms [{}]",
                self.label,
                self.start.elapsed().as_secs_f64() * 1e3,
                self.steps.join(", ")
            );
        }
    }
}

fn owner(id: &str) -> String {
    format!("sandbox:{id}")
}
fn snapshot_key(id: &str) -> String {
    format!("snapshot:{id}")
}
fn generation_key(id: &str) -> String {
    format!("generation:{id}")
}
fn sandbox_pins(record: &SandboxRecord) -> Vec<String> {
    if !record.live() {
        return Vec::new();
    }
    let mut pins = vec![format!("image:{}", record.image.digest)];
    if let Some(id) = &record.origin {
        pins.push(snapshot_key(id));
    }
    if let Some(id) = &record.checkpoint {
        pins.push(generation_key(id));
    }
    if let LaunchSource::Checkpoint { generation } = &record.launch_source {
        pins.push(generation_key(generation));
    }
    pins
}
const DOCKERD: &[&str] = &[
    "usr/bin/dockerd",
    "usr/local/bin/dockerd",
    "usr/sbin/dockerd",
];
const IPTABLES: &[&str] = &[
    "usr/sbin/iptables-legacy",
    "usr/sbin/iptables",
    "sbin/iptables",
    "usr/bin/iptables",
];
/// Whether `relative` exists in the base, its directories real (never
/// followed) and its last component a file or a symlink (alternatives links
/// resolve only inside the sandbox).
fn image_has(rootfs: &Path, relative: &str) -> bool {
    let parts: Vec<&str> = relative.split('/').collect();
    let mut path = rootfs.to_path_buf();
    parts.iter().enumerate().all(|(i, part)| {
        path.push(part);
        fs::symlink_metadata(&path).is_ok_and(|m| {
            if i + 1 == parts.len() {
                m.is_file() || m.file_type().is_symlink()
            } else {
                m.is_dir()
            }
        })
    })
}
/// Inspect the materialized base without following any symlink inside it: an
/// absolute link such as `/bin -> /usr/bin` would otherwise resolve on the host.
fn has_bash(rootfs: &Path) -> bool {
    [&["usr", "bin", "bash"][..], &["bin", "bash"][..]]
        .iter()
        .any(|parts| {
            let mut path = rootfs.to_path_buf();
            parts.iter().enumerate().all(|(i, part)| {
                path.push(part);
                fs::symlink_metadata(&path).is_ok_and(|m| {
                    if i + 1 == parts.len() {
                        m.is_file()
                    } else {
                        m.is_dir()
                    }
                })
            })
        })
}

#[cfg(test)]
#[path = "host_tests.rs"]
pub(crate) mod engine_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_operation_ids_are_distinct_canonical_uuids() {
        let id = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
        let a = operation_id("reserve", id);
        let b = operation_id("create", id);
        assert_ne!(a, b);
        assert_eq!(a, operation_id("reserve", id));
        validate_id(&a).unwrap();
    }

    #[test]
    fn configuration_defaults_and_rejects_unknown_fields() {
        let config: HostConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.socket, PathBuf::from(bruh_sandbox_api::HOST_SOCKET));
        assert_eq!(config.data_dir, PathBuf::from("/var/lib/bruh-sandbox"));
        assert_eq!(
            config.guestd,
            PathBuf::from("/usr/local/libexec/bruh-sandbox-guestd")
        );
        assert_eq!(config.allowed_uid, None);
        config.validate().unwrap();
        assert!(serde_json::from_str::<HostConfig>(r#"{"sandboxd":"/x"}"#).is_err());
        let docker: HostConfig = serde_json::from_str(r#"{"docker":{"enabled":true}}"#).unwrap();
        assert!(docker.validate().is_err(), "docker needs network.full");
        let docker: HostConfig =
            serde_json::from_str(r#"{"docker":{"enabled":true},"network":{"full":true}}"#).unwrap();
        docker.validate().unwrap();
        let bad: HostConfig = serde_json::from_str(r#"{"default_memory_bytes":1024}"#).unwrap();
        assert!(bad.validate().is_err());
        let bad: HostConfig = serde_json::from_str(r#"{"socket":"relative.sock"}"#).unwrap();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn local_images_need_the_operators_opt_in() {
        let default: HostConfig = serde_json::from_str("{}").unwrap();
        assert!(!default.docker_daemon_images);
        let error = image_source_allowed(&default, "docker-daemon:secret:latest").unwrap_err();
        assert_eq!(code_of(&error), Code::FailedPrecondition);
        image_source_allowed(&default, "docker.io/library/debian:12").unwrap();
        let opted: HostConfig = serde_json::from_str(r#"{"docker_daemon_images":true}"#).unwrap();
        image_source_allowed(&opted, "docker-daemon:secret:latest").unwrap();
    }

    #[test]
    fn recorded_operations_keep_their_outcome_and_code() {
        let sandbox = pb::Sandbox {
            id: "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a".into(),
            state: pb::SandboxState::SANDBOX_STATE_PAUSED.into(),
            revision: 3,
            ..Default::default()
        };
        let completed = Operation {
            id: "30ce14a8-1ed2-4937-9b8c-b31cc6c9142a".into(),
            action: "pause".into(),
            target: sandbox.id.clone(),
            generation: 3,
            state: "completed".into(),
            result: Some(json!({"sandbox": serde_json::to_value(&sandbox).unwrap()})),
            error_code: None,
            error: None,
        };
        let pb = operation_pb(completed).unwrap();
        assert_eq!(
            pb.state.as_known(),
            Some(pb::OperationState::OPERATION_STATE_COMPLETED)
        );
        assert_eq!(
            pb.result,
            Some(pb::__buffa::oneof::operation::Result::from(sandbox))
        );
        let failed = Operation {
            id: "702a0f9b-2b17-4fe7-a24c-960667d80385".into(),
            action: "pause".into(),
            target: "t".into(),
            generation: 0,
            state: "failed".into(),
            result: None,
            error_code: Some("unavailable".into()),
            error: Some("busy".into()),
        };
        let pb = operation_pb(failed).unwrap();
        assert_eq!(
            (pb.error_code.as_str(), pb.error_message.as_str()),
            ("unavailable", "busy")
        );
        assert!(pb.result.is_none());
    }

    /// GetOperation, a replayed request and GetHost's check report recorded
    /// errors without host paths (F42, F56).
    #[test]
    fn recorded_and_probe_errors_never_name_the_data_directory() {
        let dir = crate::error::test_data_dir();
        let message = format!("start: {dir}/working/x has no bundle/rootfs");
        let failed = Operation {
            id: "702a0f9b-2b17-4fe7-a24c-960667d80385".into(),
            action: "start".into(),
            target: "t".into(),
            generation: 0,
            state: "failed".into(),
            result: None,
            error_code: Some("failed_precondition".into()),
            error: Some(message.clone()),
        };
        let expected = "start: <data_dir>/working/x has no bundle/rootfs";
        assert_eq!(
            operation_pb(failed.clone()).unwrap().error_message,
            expected
        );
        let replayed = replay(failed).unwrap_err();
        assert_eq!(code_of(&replayed), Code::FailedPrecondition);
        assert_eq!(format!("{replayed:#}"), expected);
        let probe = Err(anyhow::anyhow!(
            "create Btrfs subvolume {dir}/managed/probe-1: Operation not permitted"
        ));
        assert_eq!(
            check_error(&probe),
            "create Btrfs subvolume <data_dir>/managed/probe-1: Operation not permitted"
        );
        assert_eq!(check_error(&Ok(())), "");
    }

    #[test]
    fn bash_probe_never_follows_image_symlinks_onto_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!has_bash(root));
        // An absolute link would resolve to the host's /usr/bin/bash.
        std::os::unix::fs::symlink("/usr/bin", root.join("bin")).unwrap();
        assert!(!has_bash(root));
        fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::os::unix::fs::symlink("/usr/bin/bash", root.join("usr/bin/bash")).unwrap();
        assert!(!has_bash(root));
        fs::remove_file(root.join("usr/bin/bash")).unwrap();
        fs::write(root.join("usr/bin/bash"), b"").unwrap();
        assert!(has_bash(root));
    }
}
