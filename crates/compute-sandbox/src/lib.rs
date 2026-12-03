//! bruh's compute provider for a `bruh-sandbox-hostd` host
//! ([RFC 0026](../../../docs/rfcs/0026-sandbox-api.md)). It is one client of the
//! host's public API; storage, runtime and recovery policy stay behind it. See
//! `README.md` for the mapping and its safety properties.
#[cfg(feature = "testing")]
pub mod testing;

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use bruh_compute::client::GuestComputer;
use bruh_compute::{
    Capabilities, Instance, LifecycleCapabilities, MutationContext, Operation, Provider, Snapshot,
};
use bruh_core::computer::Computer;
use bruh_sandbox_api::{
    client::{Channel, Endpoint, Transport},
    pb,
    service::GuestServiceClient,
};
use connectrpc::{ConnectError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    sync::{Arc, OnceLock},
    time::Duration,
};

/// The label every sandbox this provider reserves carries: its provider name.
pub const PROVIDER_LABEL: &str = "bruh.provider";
/// Bounds one transport call; acceptance is not convergence or readiness.
const HOST_TIMEOUT: Duration = Duration::from_secs(1200);

fn platform() -> String {
    "linux/amd64".into()
}
fn pids_limit() -> u32 {
    4096
}

/// Saved connection and creation intent. Mutable lifecycle observations live at
/// the host. A prepared configuration has its image pinned by digest and the
/// host's identity, so a saved record never retargets another host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub endpoint: String,
    pub image: String,
    #[serde(default = "platform")]
    pub platform: String,
    /// Fixed execution environment. Legacy records mean gvisor, never a host's
    /// changing default. Firecracker provides a real kernel for heavier work.
    #[serde(default)]
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    /// Firecracker virtual disk capacity; omitted lets the host resolve its default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    /// Admission baseline and relative CPU share; omitted means the effective
    /// limit (or a warm snapshot's captured baseline), not guaranteed cores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_request_millis: Option<u32>,
    /// Admission baseline and best-effort reclaim protection, not resident RAM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_request_bytes: Option<u64>,
    /// Host-resolved frozen resources. Keep original optional requests above so
    /// omitted defaults never turn into explicit unsupported baseline asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_resources: Option<Resources>,
    #[serde(default = "pids_limit")]
    pub pids_limit: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// Part of the frozen creation spec: a retry, clone or cold start keeps it.
    #[serde(default, skip_serializing_if = "Network::is_none")]
    pub network: Network,
    /// For `ssh://` endpoints: the program run on the remote machine, to which
    /// ` dial-stdio` is appended. Default `bruh sandbox`; explicit legacy
    /// commands in frozen records remain unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_command: Option<String>,
    /// Run a Docker engine inside the sandbox (requires `network: full`). Part
    /// of the frozen creation spec, like the network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub docker: bool,
    /// Optional RAM-backed `/var/lib/docker` size, counted against sandbox
    /// memory and excluded from snapshots. Omitted/zero keeps the store on
    /// disk, persistent across cold starts and included in snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker_storage_bytes: Option<u64>,
    /// Set only by `prepare`: this is a frozen reservation, not a template.
    /// A configured `host_id` alone is just the expected host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserved: bool,
}

/// Host-resolved limits and admission baselines, frozen with the reservation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resources {
    pub cpu_millis: u32,
    pub memory_bytes: u64,
    pub pids_limit: u32,
    pub cpu_request_millis: u32,
    pub memory_request_bytes: u64,
    /// Unknown on legacy hosts; never infer a disk size from today's defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
}
impl Resources {
    fn observed(resources: &pb::Resources) -> Option<Self> {
        if resources.cpu_millis == 0 || resources.memory_bytes == 0 || resources.pids_limit == 0 {
            return None;
        }
        let observed = Self {
            cpu_millis: resources.cpu_millis,
            memory_bytes: resources.memory_bytes,
            pids_limit: resources.pids_limit,
            cpu_request_millis: resources.cpu_request_millis,
            memory_request_bytes: resources.memory_request_bytes,
            disk_bytes: (resources.disk_bytes != 0).then_some(resources.disk_bytes),
        };
        observed.validate().ok()?;
        Some(observed)
    }
    fn validate(self) -> Result<()> {
        // Existing disks retain their exact capacity, including legacy sizes
        // that predate aligned creation requests. Observation cannot resize them.
        ensure!(
            self.disk_bytes
                .is_none_or(|disk| (1024 * 1024 * 1024..=i64::MAX as u64).contains(&disk)),
            "frozen sandbox_host disk_bytes must be at least 1 GiB and fit i64"
        );
        ensure!(
            (1..=1_000_000).contains(&self.cpu_millis)
                && (128 * 1024 * 1024..=i64::MAX as u64).contains(&self.memory_bytes)
                && (1..=1_000_000).contains(&self.pids_limit),
            "invalid frozen sandbox_host resource limits"
        );
        ensure!(
            self.cpu_request_millis > 0
                && self.cpu_request_millis <= self.cpu_millis
                && self.memory_request_bytes > 0
                && self.memory_request_bytes <= self.memory_bytes,
            "frozen sandbox_host resource requests must be positive and no greater than limits"
        );
        Ok(())
    }
}

/// Passive host inventory; no readiness check or provisioning side effects.
#[derive(Debug, Serialize)]
pub struct HostOffers {
    pub runtimes: Vec<String>,
    pub resource_requests: bool,
    pub disk_size: bool,
    pub resource_pool: Option<Value>,
}

/// A sandbox's immutable execution environment, independent of CPU/RAM sizing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// Lightweight, fast-starting userspace kernel.
    #[default]
    Gvisor,
    /// MicroVM with a real Linux kernel for Kubernetes and kernel features.
    Firecracker,
}
impl Runtime {
    pub fn name(self) -> &'static str {
        match self {
            Self::Gvisor => "gvisor",
            Self::Firecracker => "firecracker",
        }
    }
    fn mode(self) -> pb::Runtime {
        match self {
            Self::Gvisor => pb::Runtime::RUNTIME_GVISOR,
            Self::Firecracker => pb::Runtime::RUNTIME_FIRECRACKER,
        }
    }
    fn observed(mode: &buffa::EnumValue<pb::Runtime>) -> &'static str {
        match mode.as_known() {
            Some(pb::Runtime::RUNTIME_GVISOR | pb::Runtime::RUNTIME_UNSPECIFIED) => "gvisor",
            Some(pb::Runtime::RUNTIME_FIRECRACKER) => "firecracker",
            _ => "unknown",
        }
    }
    fn offers(host: &pb::Host) -> Vec<String> {
        host.capabilities
            .runtimes
            .iter()
            .filter_map(|mode| match mode.as_known() {
                Some(pb::Runtime::RUNTIME_GVISOR) => Some("gvisor".into()),
                Some(pb::Runtime::RUNTIME_FIRECRACKER) => Some("firecracker".into()),
                _ => None,
            })
            .collect()
    }
    fn require_offered(self, runtimes: &[String]) -> Result<()> {
        ensure!(
            runtimes.iter().any(|runtime| runtime == self.name()),
            "sandbox host does not offer runtime {}; offered runtimes: {}; no fallback",
            self.name(),
            runtimes.join(", ")
        );
        Ok(())
    }
}

/// A sandbox's network. Omitted from saved records when `none`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// Loopback only.
    #[default]
    None,
    /// Outbound IPv4 through the host, when its operator enables it.
    Full,
}
impl Network {
    pub fn is_none(&self) -> bool {
        *self == Self::None
    }
    fn mode(self) -> pb::NetworkMode {
        match self {
            Self::None => pb::NetworkMode::NETWORK_MODE_NONE,
            Self::Full => pb::NetworkMode::NETWORK_MODE_FULL,
        }
    }
    fn name(mode: &buffa::EnumValue<pb::NetworkMode>) -> &'static str {
        match mode.as_known() {
            Some(pb::NetworkMode::NETWORK_MODE_FULL) => "full",
            Some(
                pb::NetworkMode::NETWORK_MODE_NONE | pb::NetworkMode::NETWORK_MODE_UNSPECIFIED,
            ) => "none",
            _ => "unknown",
        }
    }
}
fn validate_disk_bytes(disk: u64) -> Result<()> {
    ensure!(
        (1024 * 1024 * 1024..=i64::MAX as u64).contains(&disk) && disk.is_multiple_of(4096),
        "sandbox_host disk_bytes must be at least 1 GiB, a multiple of 4096 bytes, and fit i64"
    );
    Ok(())
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        match self.endpoint()? {
            Endpoint::Unix(path) if path.as_os_str().len() > 100 => bail!(
                "sandbox_host endpoint must be an absolute local Unix socket path (at most 100 bytes)"
            ),
            Endpoint::Unix(_) if self.remote_command.is_some() => {
                bail!("sandbox_host remote_command applies to ssh:// endpoints only")
            }
            _ => {}
        }
        if let Some(command) = &self.remote_command
            && (command.trim().is_empty()
                || command.len() > 256
                || command.starts_with('-')
                || command.chars().any(|c| c.is_control()))
        {
            bail!("invalid sandbox_host remote_command");
        }
        if self.docker && self.network.is_none() {
            bail!("sandbox_host docker requires network: full");
        }
        if self.docker_storage_bytes.is_some_and(|v| v == 0)
            || (self.docker_storage_bytes.is_some() && !self.docker)
        {
            bail!("sandbox_host docker_storage_bytes must be positive and requires docker: true");
        }
        if self.image.is_empty()
            || self.image.len() > 1024
            || self.image.starts_with('-')
            || self.image.chars().any(char::is_whitespace)
            || self.image.contains('\0')
        {
            bail!("invalid sandbox_host base image reference");
        }
        if self.platform != "linux/amd64" {
            bail!("sandbox_host currently supports linux/amd64 only");
        }
        if self.pids_limit == 0 || self.pids_limit > 1_000_000 {
            bail!("sandbox_host pids_limit must be 1..1000000");
        }
        if self.cpu_millis.is_some_and(|v| v == 0 || v > 1_000_000) {
            bail!("invalid sandbox_host CPU limit");
        }
        if self
            .memory_bytes
            .is_some_and(|v| !(128 * 1024 * 1024..=i64::MAX as u64).contains(&v))
        {
            bail!("sandbox_host memory limit must be at least 128 MiB and fit i64");
        }
        if let Some(disk) = self.disk_bytes {
            ensure!(
                self.runtime == Runtime::Firecracker,
                "disk_bytes is only supported by sandbox_host firecracker"
            );
            validate_disk_bytes(disk)?;
        }
        if self.cpu_request_millis.is_some_and(|request| {
            request == 0 || self.cpu_millis.is_some_and(|limit| request > limit)
        }) {
            bail!(
                "sandbox_host cpu_request_millis must be positive and no greater than the CPU limit"
            );
        }
        if self.memory_request_bytes.is_some_and(|request| {
            request == 0 || self.memory_bytes.is_some_and(|limit| request > limit)
        }) {
            bail!(
                "sandbox_host memory_request_bytes must be positive and no greater than the memory limit"
            );
        }
        if let Some(resources) = self.effective_resources {
            ensure!(
                self.is_prepared(),
                "effective_resources is frozen reservation metadata, not a provider option"
            );
            resources.validate()?;
            self.check_resources(resources)?;
        }
        if let Some(snapshot) = &self.snapshot {
            validate_id(snapshot)?;
        }
        if let Some(host) = &self.host_id
            && (host.is_empty() || host.len() > 128 || !host.bytes().all(|b| b.is_ascii_graphic()))
        {
            bail!("invalid sandbox_host host_id");
        }
        Ok(())
    }
    fn has_resource_requests(&self) -> bool {
        self.cpu_request_millis.is_some() || self.memory_request_bytes.is_some()
    }
    fn require_resource_requests(&self, offered: bool) -> Result<()> {
        ensure!(
            !self.has_resource_requests() || offered,
            "sandbox host does not advertise resource_requests; explicit resource requests require an operator-configured resource pool"
        );
        Ok(())
    }
    fn require_disk_size(&self, offered: bool) -> Result<()> {
        ensure!(
            self.disk_bytes.is_none() || offered,
            "sandbox host does not advertise disk_size; explicit disk_bytes requires Firecracker disk sizing support"
        );
        Ok(())
    }
    fn check_resources(&self, resources: Resources) -> Result<()> {
        ensure!(
            !self
                .disk_bytes
                .is_some_and(|disk| Some(disk) != resources.disk_bytes),
            "host reserved different or unknown disk_bytes than requested"
        );
        ensure!(
            !self
                .cpu_millis
                .is_some_and(|limit| limit != resources.cpu_millis)
                && !self
                    .memory_bytes
                    .is_some_and(|limit| limit != resources.memory_bytes)
                && !self
                    .cpu_request_millis
                    .is_some_and(|request| request != resources.cpu_request_millis)
                && !self
                    .memory_request_bytes
                    .is_some_and(|request| request != resources.memory_request_bytes)
                && self.pids_limit == resources.pids_limit,
            "host reserved different resource requests or limits than requested"
        );
        Ok(())
    }
    /// Frozen by `prepare`. Records frozen before the `reserved` marker carry
    /// the host's ID and the image as the host pinned it: by registry digest
    /// (`…@sha256:…`) or, for a local image, by engine image ID
    /// (`docker-daemon:sha256:…`).
    pub fn is_prepared(&self) -> bool {
        self.reserved
            || (self.host_id.is_some()
                && (self.image.contains("@sha256:")
                    || self.image.starts_with("docker-daemon:sha256:")))
    }
    /// A local socket (`/path`, `unix:///path`) or `ssh://[user@]host[:port]`.
    pub fn endpoint(&self) -> Result<Endpoint> {
        Endpoint::parse(&self.endpoint).context(
            "sandbox_host endpoint must be unix:///absolute/path or ssh://[user@]host[:port]",
        )
    }
    fn spec(&self) -> pb::SandboxSpec {
        pb::SandboxSpec {
            image: self.image.clone(),
            platform: self.platform.clone(),
            runtime: self.runtime.mode().into(),
            resources: buffa::MessageField::some(pb::Resources {
                cpu_millis: self.cpu_millis.unwrap_or(0),
                memory_bytes: self.memory_bytes.unwrap_or(0),
                disk_bytes: self.disk_bytes.unwrap_or(0),
                cpu_request_millis: self.cpu_request_millis.unwrap_or(0),
                memory_request_bytes: self.memory_request_bytes.unwrap_or(0),
                pids_limit: self.pids_limit,
                ..Default::default()
            }),
            snapshot: self.snapshot.clone().unwrap_or_default(),
            network: self.network.mode().into(),
            docker: if self.docker {
                buffa::MessageField::some(pb::DockerEngine {
                    enabled: true,
                    storage_bytes: self.docker_storage_bytes.unwrap_or(0),
                    ..Default::default()
                })
            } else {
                buffa::MessageField::none()
            },
            ..Default::default()
        }
    }
}

pub(crate) fn validate_id(id: &str) -> Result<()> {
    let parsed = uuid::Uuid::parse_str(id).context("expected a canonical UUID")?;
    if parsed.to_string() != id {
        bail!("expected a lowercase canonical UUID");
    }
    Ok(())
}

/// A provider bound to one host endpoint (a socket, or ssh://). The connection opens on first use and
/// is shared by every call and every computer it hands out.
#[derive(Clone)]
pub struct SandboxHost {
    pub name: String,
    pub config: Config,
    channel: Arc<OnceLock<Channel>>,
    #[cfg(feature = "testing")]
    wait_limits: Option<(Duration, Duration)>,
}
impl SandboxHost {
    pub fn new(name: String, config: Config) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            name,
            config,
            channel: Arc::default(),
            #[cfg(feature = "testing")]
            wait_limits: None,
        })
    }
    /// Talk to a host over an already-built channel (an in-memory host in
    /// tests, another transport) instead of the configured socket.
    pub fn with_channel(name: String, config: Config, channel: Channel) -> Result<Self> {
        let host = Self::new(name, config)?;
        let _ = host.channel.set(channel);
        Ok(host)
    }
    /// Short real-clock polling bounds for the offline HTTP fixture. ConnectRPC
    /// deadlines use wall-clock instants, so these tests must not pause Tokio time.
    #[cfg(feature = "testing")]
    pub fn with_test_wait_limits(mut self, timeout: Duration, interval: Duration) -> Self {
        self.wait_limits = Some((timeout, interval));
        self
    }
    pub fn with_snapshot(mut self, snapshot: Option<String>) -> Result<Self> {
        if let Some(snapshot) = snapshot {
            validate_id(&snapshot)?;
            if self.config.is_prepared() && self.config.snapshot.as_deref() != Some(&snapshot) {
                bail!("snapshot conflicts with the saved sandbox_host reservation");
            }
            self.config.snapshot = Some(snapshot);
        }
        self.config.validate()?;
        Ok(self)
    }
    fn channel(&self) -> Result<&Channel> {
        if let Some(channel) = self.channel.get() {
            return Ok(channel);
        }
        let endpoint = self.config.endpoint()?;
        let command = self.config.remote_command.clone();
        Ok(self
            .channel
            .get_or_init(|| Channel::connect(&endpoint, command.as_deref())))
    }

    /// The host's `GuestService` proxy for a running sandbox: what `connect`,
    /// port forwards and mounts use.
    pub async fn guest(&self, id: &str) -> Result<GuestServiceClient<Transport>> {
        let sandbox = self
            .get(id)
            .await?
            .context("unknown sandbox_host sandbox")?;
        let state = state(&sandbox);
        if bruh_sandbox_api::lifecycle::readiness(&sandbox)
            != pb::ConditionStatus::CONDITION_STATUS_TRUE
        {
            bail!(
                "sandbox_host sandbox is {state}, readiness {}; inspect lifecycle/operation status; connecting never starts it",
                ready(&sandbox)
            );
        }
        Ok(self.channel()?.sandbox_guest(id))
    }

    /// Reserve `request_id` under the caller's unique sandbox `name` and return
    /// the frozen image and host identity. The provider name is only a label.
    pub async fn prepare(&self, request_id: &str, name: &str) -> Result<Config> {
        validate_id(request_id)?;
        ensure!(!name.is_empty(), "sandbox name is required");
        self.config.validate()?;
        let offered = self.offers().await?;
        self.config.runtime.require_offered(&offered.runtimes)?;
        self.config
            .require_resource_requests(offered.resource_requests)?;
        self.config.require_disk_size(offered.disk_size)?;
        let request = pb::ReserveSandboxRequest {
            sandbox_id: request_id.into(),
            name: name.into(),
            labels: [(PROVIDER_LABEL.to_owned(), self.name.clone())]
                .into_iter()
                .collect(),
            spec: buffa::MessageField::some(self.config.spec()),
            ..Default::default()
        };
        let client = self.channel()?.sandboxes();
        let sandbox = host_call(client.reserve_sandbox(request))
            .await?
            .into_owned()
            .sandbox
            .into_option()
            .context("host returned no reservation")?;
        ensure!(
            sandbox.id == request_id,
            "host reserved {} instead of {request_id}",
            sandbox.id
        );
        ensure!(
            sandbox.name == name,
            "host reserved name {:?} instead of {name:?}",
            sandbox.name
        );
        self.check_sandbox_host(&sandbox)?;
        ensure!(
            sandbox.runtime == self.config.runtime.mode(),
            "host reserved runtime {} ({:?}), not the requested {}",
            Runtime::observed(&sandbox.runtime),
            sandbox.runtime,
            self.config.runtime.name()
        );
        if sandbox.host_id.is_empty() || sandbox.image.reference.is_empty() {
            bail!("host returned an incomplete creation reservation");
        }
        // An existing reservation keeps its spec; never save a network it lacks.
        let reserved = Network::name(&sandbox.spec.network);
        let requested = Network::name(&self.config.network.mode().into());
        ensure!(
            reserved == requested,
            "host reserved network {reserved}, not the requested {requested}"
        );
        let docker = &sandbox.spec.docker;
        let storage = self.config.docker_storage_bytes.unwrap_or(0);
        ensure!(
            docker.enabled == self.config.docker
                && (!docker.enabled || docker.storage_bytes == storage),
            "host reserved a different Docker engine setting than requested"
        );
        let mut frozen = self.config.clone();
        frozen.image = sandbox.image.reference.clone();
        frozen.host_id = Some(sandbox.host_id.clone());
        frozen.reserved = true;
        frozen.effective_resources = effective_resources(&sandbox);
        ensure!(
            !sandbox.effective_resources.is_set() || frozen.effective_resources.is_some(),
            "host returned invalid or incomplete effective resource metadata"
        );
        if let Some(saved) = self.config.effective_resources {
            ensure!(
                matches_saved(frozen.effective_resources, saved),
                "host resource requests or limits conflict with the saved reservation"
            );
        }
        ensure!(
            !self.config.has_resource_requests() || sandbox.effective_resources.is_set(),
            "host returned no effective_resources for explicit resource requests"
        );
        ensure!(
            self.config.disk_bytes.is_none()
                || frozen
                    .effective_resources
                    .and_then(|r| r.disk_bytes)
                    .is_some(),
            "host returned no effective disk_bytes for explicit disk request"
        );
        frozen.validate()?;
        Ok(frozen)
    }

    /// Passive runtime discovery: no readiness probe, reservation or provisioning.
    /// An empty offer is not interpreted as permission to fall back to gvisor.
    pub async fn offered_runtimes(&self) -> Result<Vec<String>> {
        Ok(self.offers().await?.runtimes)
    }

    /// Runtime, baseline-admission support and pool status from one passive call.
    pub async fn offers(&self) -> Result<HostOffers> {
        let host = self.host(false).await?;
        if let Some(expected) = &self.config.host_id {
            ensure!(
                *expected == host.id,
                "sandbox host identity {} does not match the configured {expected}",
                host.id
            );
        }
        Ok(HostOffers {
            runtimes: Runtime::offers(&host),
            resource_requests: host.capabilities.resource_requests,
            disk_size: host.capabilities.disk_size,
            resource_pool: resource_pool(&host),
        })
    }

    /// The host's identity, capacity and readiness probe.
    pub async fn check(&self) -> Result<Value> {
        let host = self.host(true).await?;
        if !host.check_error.is_empty() {
            bail!("sandbox host is not ready: {}", host.check_error);
        }
        if let Some(expected) = &self.config.host_id
            && *expected != host.id
        {
            bail!(
                "sandbox host identity {} does not match the configured {expected}",
                host.id
            );
        }
        let runtimes = Runtime::offers(&host);
        self.config.runtime.require_offered(&runtimes)?;
        self.config
            .require_resource_requests(host.capabilities.resource_requests)?;
        self.config.require_disk_size(host.capabilities.disk_size)?;
        let capabilities = &host.capabilities;
        let networks: Vec<_> = capabilities
            .network_modes
            .iter()
            .map(Network::name)
            .collect();
        if !self.config.network.is_none() && !networks.contains(&"full") {
            bail!(
                "sandbox host does not offer network full; its operator must enable it in the host config"
            );
        }
        if self.config.docker && !capabilities.docker {
            bail!(
                "sandbox host does not offer Docker inside sandboxes; its operator must enable it in the host config"
            );
        }
        Ok(json!({
            "host_id": host.id,
            "version": host.version,
            "runtime": host.runtime,
            "selected_runtime": self.config.runtime,
            "runtimes": runtimes,
            "filesystem_profile": host.filesystem_profile,
            "sandboxes": host.sandboxes,
            "max_sandboxes": host.max_sandboxes,
            "free_bytes": host.free_bytes,
            "resource_pool": resource_pool(&host),
            "capabilities": {
                "pause": capabilities.pause,
                "suspend_filesystem": capabilities.suspend_filesystem,
                "suspend_memory": capabilities.suspend_memory,
                "snapshots": capabilities.snapshots,
                "archive": capabilities.archive,
                "interactive_exec": capabilities.interactive_exec,
                "network_modes": networks,
                "docker": capabilities.docker,
                "live_snapshots": capabilities.live_snapshots,
                "runtimes": runtimes,
                "resource_requests": capabilities.resource_requests,
                "disk_size": capabilities.disk_size,
            },
        }))
    }
    async fn host(&self, check: bool) -> Result<pb::Host> {
        let client = self.channel()?.hosts();
        host_call(client.get_host(pb::GetHostRequest {
            check,
            ..Default::default()
        }))
        .await?
        .into_owned()
        .host
        .into_option()
        .context("host returned no identity")
    }
    /// Before any mutation: the socket must still be served by the host the
    /// saved record was frozen against. The API carries no host ID per call.
    async fn verify_host(&self) -> Result<()> {
        if let Some(expected) = &self.config.host_id {
            let host = self.host(false).await?;
            if host.id != *expected {
                bail!(
                    "sandbox host at {} is {}, not the saved host {expected}; refusing to act on another host's sandboxes",
                    self.config.endpoint,
                    host.id
                );
            }
        }
        Ok(())
    }
    fn check_sandbox_host(&self, sandbox: &pb::Sandbox) -> Result<()> {
        if let Some(expected) = &self.config.host_id
            && !sandbox.host_id.is_empty()
            && sandbox.host_id != *expected
        {
            bail!(
                "sandbox {} belongs to host {}, not the saved host {expected}",
                sandbox.id,
                sandbox.host_id
            );
        }
        Ok(())
    }
    async fn get(&self, id: &str) -> Result<Option<pb::Sandbox>> {
        validate_id(id)?;
        let client = self.channel()?.sandboxes();
        let response = host_call_optional(client.get_sandbox(pb::GetSandboxRequest {
            sandbox: id.into(),
            ..Default::default()
        }))
        .await?;
        let Some(sandbox) = response.and_then(|r| r.into_owned().sandbox.into_option()) else {
            return Ok(None);
        };
        self.check_sandbox_host(&sandbox)?;
        if self.config.is_prepared() {
            ensure!(
                sandbox.runtime == self.config.runtime.mode(),
                "sandbox runtime {} ({:?}) conflicts with the saved {} reservation",
                Runtime::observed(&sandbox.runtime),
                sandbox.runtime,
                self.config.runtime.name()
            );
            if let Some(frozen) = self.config.effective_resources {
                ensure!(
                    matches_saved(effective_resources(&sandbox), frozen),
                    "sandbox resource requests or limits conflict with the saved reservation"
                );
            }
        }
        Ok(Some(sandbox))
    }
    async fn mutation(
        &self,
        action: Action,
        target: &str,
        context: &MutationContext,
    ) -> Result<Operation> {
        validate_id(target)?;
        validate_id(&context.operation_id)?;
        self.verify_host().await?;
        let client = self.channel()?.sandboxes();
        let (sandbox, request_id, expected_revision) = (
            target.to_owned(),
            context.operation_id.clone(),
            context.expected_revision,
        );
        let result = match action {
            Action::Pause => host_call(client.pause_sandbox(pb::PauseSandboxRequest {
                sandbox,
                request_id,
                expected_revision,
                ..Default::default()
            }))
            .await
            .map(|r| {
                let r = r.into_owned();
                (r.sandbox, r.operation)
            }),
            Action::Start => host_call(client.start_sandbox(pb::StartSandboxRequest {
                sandbox,
                request_id,
                expected_revision,
                ..Default::default()
            }))
            .await
            .map(|r| {
                let r = r.into_owned();
                (r.sandbox, r.operation)
            }),
            Action::Suspend => host_call(client.suspend_sandbox(pb::SuspendSandboxRequest {
                sandbox,
                request_id,
                expected_revision,
                mode: pb::SuspendMode::SUSPEND_MODE_FILESYSTEM.into(),
                ..Default::default()
            }))
            .await
            .map(|r| {
                let r = r.into_owned();
                (r.sandbox, r.operation)
            }),
        };
        match result {
            Ok((sandbox, recorded)) => {
                let sandbox = sandbox.into_option().context("host returned no sandbox")?;
                self.check_sandbox_host(&sandbox)?;
                if let Some(recorded) = recorded.into_option() {
                    ensure!(recorded.id == context.operation_id && recorded.action == action.name() && recorded.target == target,
                        "host returned a different lifecycle operation identity");
                    return Ok(operation(recorded));
                }
                // Old synchronous hosts had no operation in the response. New
                // structured hosts must supply or retain the exact disposition;
                // a current snapshot cannot prove this request converged.
                if sandbox.generation != 0 || sandbox.status.is_set() {
                    let recorded = self.recorded(&context.operation_id).await?
                        .context("host accepted lifecycle intent but returned no operation disposition")?;
                    ensure!(recorded.id == context.operation_id && recorded.action == action.name() && recorded.target == target,
                        "host returned a different lifecycle operation identity");
                    return Ok(operation(recorded));
                }
                Ok(Operation {
                    id: context.operation_id.clone(),
                    state: "completed".into(),
                    result: Some(lifecycle(&sandbox)),
                    error: None,
                })
            }
            // Even a lost transport reply might have carried a conflicting-CAS
            // refusal. Lookup history exposes no original expected_revision,
            // so it cannot prove this submitted intent was accepted. Only an
            // exact RPC replay lets the host validate the full frozen intent.
            Err(error) if uncertain_reply(&error) => Err(error.context(format!(
                "operation {} has an uncertain outcome; retry only the exact original intent (including expected_revision), or inspect its history separately; do not assume rollback",
                context.operation_id
            ))),
            Err(error) => Err(error),
        }
    }
    /// Create/delete have no accepted-disposition return type in Provider. Wait
    /// on the recorded operation instead of reporting transport acceptance as
    /// completed provisioning or reclamation. Never resubmit intent while waiting.
    async fn wait_converged(
        &self,
        mut recorded: pb::Operation,
        target: &str,
        action: &str,
    ) -> Result<()> {
        let id = recorded.id.clone();
        let (timeout, interval) = (HOST_TIMEOUT, Duration::from_millis(100));
        #[cfg(feature = "testing")]
        let (timeout, interval) = self.wait_limits.unwrap_or((timeout, interval));
        let wait = async {
            loop {
                ensure!(
                    recorded.id == id && recorded.target == target && recorded.action == action,
                    "host returned a different {action} operation identity"
                );
                match bruh_sandbox_api::lifecycle::outcome(&recorded) {
                    pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED => return Ok(()),
                    pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED => {}
                    pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED => bail!(
                        "{action} operation {id} superseded: {}",
                        recorded.error_message
                    ),
                    pb::OperationOutcome::OPERATION_OUTCOME_FAILED => bail!(
                        "{action} operation {id} failed: {}: {}",
                        recorded.error_code,
                        recorded.error_message
                    ),
                    _ => bail!(
                        "{action} operation {id} has an unknown disposition; inspect it before retrying"
                    ),
                }
                tokio::time::sleep(interval).await;
                recorded = self
                    .recorded(&id)
                    .await
                    .with_context(|| {
                        format!(
                            "accepted {action} operation {id} lookup failed; outcome is uncertain"
                        )
                    })?
                    .with_context(|| {
                        format!("accepted {action} operation {id} is missing; outcome is uncertain")
                    })?;
            }
        };
        tokio::time::timeout(timeout, wait).await
            .with_context(|| format!("{action} operation {id} remains accepted; inspect operation/status; do not assume rollback"))?
    }
    async fn recorded(&self, id: &str) -> Result<Option<pb::Operation>> {
        validate_id(id)?;
        let client = self.channel()?.operations();
        Ok(
            host_call_optional(client.get_operation(pb::GetOperationRequest {
                operation_id: id.into(),
                ..Default::default()
            }))
            .await?
            .and_then(|r| r.into_owned().operation.into_option()),
        )
    }
}

#[derive(Clone, Copy)]
enum Action {
    Pause,
    Start,
    Suspend,
}
impl Action {
    /// The host's recorded action name.
    fn name(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Start => "start",
            Self::Suspend => "suspend",
        }
    }
}

#[async_trait]
impl Provider for SandboxHost {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            snapshot: true,
            // The host captures running sandboxes live.
            snapshot_connected: true,
            list_snapshots: true,
            create_from_snapshot: true,
            delete_snapshot: true,
        }
    }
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
    async fn list(&self) -> Result<Vec<Instance>> {
        let client = self.channel()?.sandboxes();
        let sandboxes = host_call(
            client.list_sandboxes(pb::ListSandboxesRequest {
                labels: [(PROVIDER_LABEL.to_owned(), self.name.clone())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
        )
        .await?
        .into_owned()
        .sandboxes;
        sandboxes
            .iter()
            .map(|sandbox| {
                self.check_sandbox_host(sandbox)?;
                Ok(instance(sandbox))
            })
            .collect()
    }
    async fn inspect(&self, id: &str) -> Result<Option<Instance>> {
        Ok(self.get(id).await?.as_ref().map(instance))
    }
    async fn create(&self, id: &str) -> Result<Instance> {
        validate_id(id)?;
        if !self.config.is_prepared() {
            bail!("sandbox_host create requires a prepared, persisted host reservation");
        }
        if self.config.has_resource_requests() || self.config.disk_bytes.is_some() {
            let offered = self.offers().await?;
            self.config
                .require_resource_requests(offered.resource_requests)?;
            self.config.require_disk_size(offered.disk_size)?;
        } else {
            self.verify_host().await?;
        }
        let reserved = self.get(id).await?; // Refuse a runtime/resource mismatch before provisioning.
        if let Some(disk) = self.config.disk_bytes {
            ensure!(
                reserved
                    .as_ref()
                    .and_then(effective_resources)
                    .and_then(|r| r.disk_bytes)
                    == Some(disk),
                "reserved disk_bytes is unknown or conflicts with the saved creation spec"
            );
        }
        // The reservation holds the frozen spec; an empty one here means "as
        // reserved", so a retry can never resize or repoint it.
        let client = self.channel()?.sandboxes();
        let response = host_call(client.create_sandbox(pb::CreateSandboxRequest {
            sandbox_id: id.into(),
            ..Default::default()
        }))
        .await?
        .into_owned();
        let mut sandbox = response
            .sandbox
            .into_option()
            .context("host returned no sandbox")?;
        if let Some(recorded) = response.operation.into_option() {
            self.wait_converged(recorded, id, "create").await?;
            sandbox = self.get(id).await?.context("created sandbox is missing")?;
        } else if sandbox.generation != 0 || sandbox.status.is_set() {
            bail!(
                "sandbox {id} creation accepted without an operation disposition; inspect lifecycle status"
            );
        }
        ensure!(
            ready(&sandbox) == "true",
            "sandbox {id} create is not ready ({}); inspect lifecycle/operation status; no implicit start",
            ready(&sandbox)
        );
        ensure!(
            sandbox.id == id,
            "host created {} instead of {id}",
            sandbox.id
        );
        self.check_sandbox_host(&sandbox)?;
        Ok(instance(&sandbox))
    }
    async fn delete(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        self.verify_host().await?;
        let client = self.channel()?.sandboxes();
        let response = host_call_optional(client.delete_sandbox(pb::DeleteSandboxRequest {
            sandbox: id.into(),
            ..Default::default()
        }))
        .await?;
        if let Some(response) = response {
            if let Some(recorded) = response.into_owned().operation.into_option() {
                self.wait_converged(recorded, id, "delete").await?;
            } else if self
                .get(id)
                .await?
                .is_some_and(|s| s.generation != 0 || s.status.is_set())
            {
                bail!(
                    "sandbox {id} deletion accepted without an operation disposition; inspect lifecycle status"
                );
            }
        }
        Ok(())
    }
    async fn connect(&self, id: &str) -> Result<Arc<dyn Computer>> {
        // The host's GuestService proxy, routed by the sandbox header. Every
        // call is one HTTP/2 stream on the provider's shared connection;
        // dropping a call resets it and the guest kills the process group.
        Ok(Arc::new(GuestComputer::new(self.guest(id).await?)))
    }
    async fn snapshot(&self, id: &str, name: &str) -> Result<Snapshot> {
        validate_id(id)?;
        self.verify_host().await?;
        let client = self.channel()?.snapshots();
        let snapshot = host_call(client.create_snapshot(pb::CreateSnapshotRequest {
            sandbox: id.into(),
            name: name.into(),
            ..Default::default()
        }))
        .await?
        .into_owned()
        .snapshot
        .into_option()
        .context("host returned no snapshot")?;
        Ok(snapshot_record(&snapshot))
    }
    async fn list_snapshots(&self) -> Result<Vec<Snapshot>> {
        let client = self.channel()?.snapshots();
        Ok(
            host_call(client.list_snapshots(pb::ListSnapshotsRequest::default()))
                .await?
                .into_owned()
                .snapshots
                .iter()
                .map(snapshot_record)
                .collect(),
        )
    }
    async fn create_from_snapshot(&self, id: &str, snapshot: &str) -> Result<Instance> {
        if self.config.snapshot.as_deref() != Some(snapshot) {
            bail!("snapshot conflicts with the saved sandbox_host reservation");
        }
        self.create(id).await
    }
    async fn delete_snapshot(&self, id: &str) -> Result<()> {
        validate_id(id)?;
        self.verify_host().await?;
        let client = self.channel()?.snapshots();
        host_call_optional(client.delete_snapshot(pb::DeleteSnapshotRequest {
            snapshot: id.into(),
            ..Default::default()
        }))
        .await?;
        Ok(())
    }
    async fn pause(&self, id: &str, c: &MutationContext) -> Result<Operation> {
        self.mutation(Action::Pause, id, c).await
    }
    async fn start(&self, id: &str, c: &MutationContext) -> Result<Operation> {
        self.mutation(Action::Start, id, c).await
    }
    async fn suspend_filesystem(&self, id: &str, c: &MutationContext) -> Result<Operation> {
        self.mutation(Action::Suspend, id, c).await
    }
    async fn operation(&self, id: &str) -> Result<Option<Operation>> {
        Ok(self.recorded(id).await?.map(operation))
    }
    async fn inspect_snapshot(&self, id: &str) -> Result<Option<Value>> {
        validate_id(id)?;
        let client = self.channel()?.snapshots();
        let Some(snapshot) = host_call_optional(client.get_snapshot(pb::GetSnapshotRequest {
            snapshot: id.into(),
            ..Default::default()
        }))
        .await?
        .and_then(|r| r.into_owned().snapshot.into_option()) else {
            return Ok(None);
        };
        Ok(Some(snapshot_value(&snapshot)))
    }
    async fn inspect_lifecycle(&self, id: &str) -> Result<Option<Value>> {
        Ok(self.get(id).await?.as_ref().map(lifecycle))
    }
}

/// One host call, bounded. A timeout is not proof that nothing happened.
async fn host_call<T>(call: impl Future<Output = Result<T, ConnectError>>) -> Result<T> {
    tokio::time::timeout(HOST_TIMEOUT, call)
        .await
        .context(
            "sandbox host call timed out; the outcome may be uncertain; inspect its operation ID",
        )?
        .map_err(|error| anyhow::Error::new(error).context("sandbox host"))
}
/// As [`host_call`], with `not_found` as `None`.
async fn host_call_optional<T>(
    call: impl Future<Output = Result<T, ConnectError>>,
) -> Result<Option<T>> {
    match host_call(call).await {
        Ok(value) => Ok(Some(value)),
        Err(error) if code(&error) == Some(ErrorCode::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}
fn code(error: &anyhow::Error) -> Option<ErrorCode> {
    error.downcast_ref::<ConnectError>().map(|e| e.code)
}

fn uncertain_reply(error: &anyhow::Error) -> bool {
    if error
        .downcast_ref::<tokio::time::error::Elapsed>()
        .is_some()
    {
        return true;
    }
    error.downcast_ref::<ConnectError>().is_some_and(|error| {
        // The retained cause is local-only; server error responses cannot
        // serialize it. Do not confuse explicit server Unavailable with a
        // broken connection, or Aborted with a lost successful reply.
        matches!(
            error.code,
            ErrorCode::Unavailable | ErrorCode::DeadlineExceeded | ErrorCode::Canceled
        ) && error.source_arc().is_some()
    })
}

fn state(sandbox: &pb::Sandbox) -> &'static str {
    let phase = phase(sandbox);
    if phase == "running" && ready(sandbox) != "true" {
        "not_ready"
    } else {
        phase
    }
}
fn phase(sandbox: &pb::Sandbox) -> &'static str {
    use pb::SandboxState as S;
    let observed = sandbox
        .status
        .as_option()
        .map(|s| &s.phase)
        .unwrap_or(&sandbox.state);
    match observed.as_known() {
        Some(S::SANDBOX_STATE_RESERVED) => "reserved",
        Some(S::SANDBOX_STATE_CREATING) => "creating",
        Some(S::SANDBOX_STATE_RUNNING) => "running",
        Some(S::SANDBOX_STATE_PAUSED) => "paused",
        Some(S::SANDBOX_STATE_SUSPENDED) => "suspended",
        Some(S::SANDBOX_STATE_RECOVERY_REQUIRED) => "recovery_required",
        Some(S::SANDBOX_STATE_DELETING) => "deleting",
        Some(S::SANDBOX_STATE_DELETED) => "deleted",
        Some(S::SANDBOX_STATE_UNSATISFIED) => "unsatisfied",
        _ => "unknown",
    }
}
fn residency(value: &buffa::EnumValue<pb::Residency>) -> Option<&'static str> {
    use pb::Residency as R;
    match value.as_known() {
        Some(R::RESIDENCY_LOCAL) => Some("local"),
        Some(R::RESIDENCY_LOCAL_REMOTE) => Some("local_remote"),
        Some(R::RESIDENCY_REMOTE) => Some("remote"),
        _ => None,
    }
}
fn present(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}
fn resource_pool(host: &pb::Host) -> Option<Value> {
    let pool = host.resource_pool.as_option()?;
    Some(json!({
        "cpu_millis": pool.cpu_millis, "memory_bytes": pool.memory_bytes,
        "minimum_available_bytes": pool.minimum_available_bytes,
        "cpu_request_millis": pool.cpu_request_millis, "memory_request_bytes": pool.memory_request_bytes,
        "cpu_limit_millis": pool.cpu_limit_millis, "memory_limit_bytes": pool.memory_limit_bytes,
    }))
}
fn effective_resources(sandbox: &pb::Sandbox) -> Option<Resources> {
    sandbox
        .effective_resources
        .as_option()
        .and_then(Resources::observed)
}
/// Whether observed metadata still matches a saved reservation. A reservation
/// saved before hosts reported disk capacity has no disk size; the capacity a
/// host reports later is that same disk, so only a recorded size must match.
fn matches_saved(observed: Option<Resources>, saved: Resources) -> bool {
    observed.is_some_and(|observed| {
        Resources {
            disk_bytes: saved.disk_bytes.or(observed.disk_bytes),
            ..saved
        } == observed
    })
}
fn suspension_kind(mode: &buffa::EnumValue<pb::SuspendMode>) -> Option<&'static str> {
    match mode.as_known() {
        Some(pb::SuspendMode::SUSPEND_MODE_MEMORY) => Some("memory"),
        Some(pb::SuspendMode::SUSPEND_MODE_FILESYSTEM) => Some("filesystem"),
        _ => None,
    }
}
fn ready(sandbox: &pb::Sandbox) -> &'static str {
    match bruh_sandbox_api::lifecycle::readiness(sandbox) {
        pb::ConditionStatus::CONDITION_STATUS_TRUE => "true",
        pb::ConditionStatus::CONDITION_STATUS_FALSE => "false",
        _ => "unknown",
    }
}
fn desired_execution(sandbox: &pb::Sandbox) -> &'static str {
    use pb::SandboxExecution as E;
    match sandbox.spec.execution.as_known() {
        Some(E::SANDBOX_EXECUTION_RESERVED) => "reserved",
        Some(E::SANDBOX_EXECUTION_RUNNING) => "running",
        Some(E::SANDBOX_EXECUTION_PAUSED) => "paused",
        Some(E::SANDBOX_EXECUTION_SUSPENDED) => "suspended",
        Some(E::SANDBOX_EXECUTION_DELETED) => "deleted",
        _ => "unknown",
    }
}
/// Structured observed lifecycle, never a desired-Running health projection.
fn lifecycle(sandbox: &pb::Sandbox) -> Value {
    let status = sandbox.status.as_option();
    json!({
        "execution": phase(sandbox),
        "desired_execution": desired_execution(sandbox),
        "ready": ready(sandbox),
        "generation": sandbox.generation,
        "observed_generation": status.map(|s| s.observed_generation),
        "status_version": status.map(|s| s.status_version),
        "observed_at": status.and_then(|s| present(&s.observed_at)),
        "conditions": status.map(|s| &s.conditions),
        "runtime": Runtime::observed(&sandbox.runtime),
        "effective_resources": effective_resources(sandbox),
        "revision": sandbox.revision,
        "incarnation": status.and_then(|s| present(&s.incarnation_id)).or(present(&sandbox.incarnation_id)),
        "suspension_kind": suspension_kind(&sandbox.suspend_mode),
        "checkpoint": present(&sandbox.checkpoint_id),
        "residency": present(&sandbox.checkpoint_id).and(residency(&sandbox.checkpoint_residency)),
        "operation": present(&sandbox.operation_id),
        "error": present(&sandbox.error),
    })
}
fn instance(sandbox: &pb::Sandbox) -> Instance {
    Instance {
        id: sandbox.id.clone(),
        request_id: sandbox.id.clone(),
        state: state(sandbox).into(),
        workspace: "/workspace".into(),
        filesystem: json!({
            "type": "btrfs_snapshot",
            "base_image": present(&sandbox.image.reference),
            "runtime": Runtime::observed(&sandbox.runtime),
            "effective_resources": effective_resources(sandbox),
            "network": Network::name(&sandbox.spec.network),
            "docker": sandbox.spec.docker.enabled,
            "lifecycle": lifecycle(sandbox),
        }),
    }
}
fn snapshot_record(snapshot: &pb::Snapshot) -> Snapshot {
    Snapshot {
        id: snapshot.id.clone(),
        name: snapshot.name.clone(),
        source_request_id: snapshot.source_sandbox_id.clone(),
        created_at: snapshot.create_time.clone(),
    }
}
fn snapshot_value(snapshot: &pb::Snapshot) -> Value {
    json!({
        "snapshot": snapshot_record(snapshot),
        "generation": snapshot.generation_id,
        "runtime": Runtime::observed(&snapshot.runtime),
        "mode": suspension_kind(&snapshot.mode),
        "residency": residency(&snapshot.residency),
        // A snapshot is immutable: its revision never advances.
        "revision": 1,
        "references": snapshot.referenced_by,
    })
}
fn operation(recorded: pb::Operation) -> Operation {
    use pb::OperationState as O;
    let state = match recorded.outcome.as_known() {
        Some(pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED) => "accepted",
        Some(pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED) => "converged",
        Some(pb::OperationOutcome::OPERATION_OUTCOME_FAILED) => "failed",
        Some(pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED) => "superseded",
        None => "unknown",
        Some(pb::OperationOutcome::OPERATION_OUTCOME_UNSPECIFIED) => {
            match recorded.state.as_known() {
                Some(O::OPERATION_STATE_PENDING) => "pending",
                Some(O::OPERATION_STATE_COMPLETED) => "completed",
                Some(O::OPERATION_STATE_FAILED) => "failed",
                Some(O::OPERATION_STATE_RECOVERY_REQUIRED) => "recovery_required",
                _ => "unknown",
            }
        }
    };
    use pb::__buffa::oneof::operation::Result as R;
    let mut result = recorded.result.as_ref().map(|result| match result {
        R::Sandbox(sandbox) => lifecycle(sandbox),
        R::Snapshot(snapshot) => snapshot_value(snapshot),
    });
    if recorded.generation != 0 {
        let value = result.get_or_insert_with(|| json!({}));
        value["operation_generation"] = recorded.generation.into();
    }
    let error = match (
        present(&recorded.error_code),
        present(&recorded.error_message),
    ) {
        (None, None) => None,
        (Some(code), None) => Some(code.to_owned()),
        (None, Some(message)) => Some(message.to_owned()),
        (Some(code), Some(message)) => Some(format!("{code}: {message}")),
    };
    Operation {
        id: recorded.id,
        state: state.into(),
        result,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        serde_json::from_value(
            json!({"endpoint":"unix:///run/bruh-sandbox/hostd.sock","image":"ubuntu:24.04"}),
        )
        .unwrap()
    }
    #[test]
    fn runtime_defaults_are_explicit_and_frozen_in_serialized_configuration() {
        let mut selected = config();
        assert_eq!(selected.runtime, Runtime::Gvisor);
        assert_eq!(selected.spec().runtime, pb::Runtime::RUNTIME_GVISOR);
        assert_eq!(
            serde_json::to_value(&selected).unwrap()["runtime"],
            "gvisor"
        );
        selected.runtime = Runtime::Firecracker;
        assert_eq!(selected.spec().runtime, pb::Runtime::RUNTIME_FIRECRACKER);
        let saved = serde_json::to_value(&selected).unwrap();
        assert_eq!(saved["runtime"], "firecracker");
        assert_eq!(
            serde_json::from_value::<Config>(saved).unwrap().runtime,
            Runtime::Firecracker
        );
        for runtime in ["auto", "runsc", "unknown"] {
            let mut value = serde_json::to_value(config()).unwrap();
            value["runtime"] = runtime.into();
            assert!(
                serde_json::from_value::<Config>(value).is_err(),
                "{runtime}"
            );
        }
    }

    #[test]
    fn suspension_and_snapshot_modes_are_reported_from_explicit_host_metadata() {
        let mut sandbox = pb::Sandbox {
            state: pb::SandboxState::SANDBOX_STATE_SUSPENDED.into(),
            runtime: pb::Runtime::RUNTIME_FIRECRACKER.into(),
            ..Default::default()
        };
        assert!(
            lifecycle(&sandbox)["suspension_kind"].is_null(),
            "state alone must not invent a mode"
        );
        sandbox.suspend_mode = pb::SuspendMode::SUSPEND_MODE_MEMORY.into();
        assert_eq!(lifecycle(&sandbox)["suspension_kind"], "memory");
        sandbox.state = pb::SandboxState::SANDBOX_STATE_RECOVERY_REQUIRED.into();
        assert_eq!(lifecycle(&sandbox)["suspension_kind"], "memory");
        sandbox.suspend_mode = pb::SuspendMode::SUSPEND_MODE_FILESYSTEM.into();
        assert_eq!(lifecycle(&sandbox)["suspension_kind"], "filesystem");
        let snapshot = pb::Snapshot {
            runtime: pb::Runtime::RUNTIME_FIRECRACKER.into(),
            mode: pb::SuspendMode::SUSPEND_MODE_MEMORY.into(),
            ..Default::default()
        };
        assert_eq!(snapshot_value(&snapshot)["runtime"], "firecracker");
        assert_eq!(snapshot_value(&snapshot)["mode"], "memory");
    }

    #[test]
    fn resource_requests_are_optional_positive_bounded_intent_not_effective_metadata() {
        let mut selected = config();
        assert!(
            serde_json::to_value(&selected)
                .unwrap()
                .get("cpu_request_millis")
                .is_none()
        );
        assert_eq!(selected.spec().resources.cpu_request_millis, 0);
        assert_eq!(selected.spec().resources.memory_request_bytes, 0);
        selected.cpu_millis = Some(4000);
        selected.memory_bytes = Some(4 * 1024 * 1024 * 1024);
        selected.cpu_request_millis = Some(500);
        selected.memory_request_bytes = Some(512 * 1024 * 1024);
        selected.validate().unwrap();
        assert_eq!(selected.spec().resources.cpu_request_millis, 500);
        assert_eq!(
            selected.spec().resources.memory_request_bytes,
            512 * 1024 * 1024
        );
        let saved = serde_json::to_value(&selected).unwrap();
        assert_eq!(serde_json::from_value::<Config>(saved).unwrap(), selected);
        for (cpu, memory) in [
            (Some(0), None),
            (None, Some(0)),
            (Some(4001), None),
            (None, Some(5 * 1024 * 1024 * 1024)),
        ] {
            let mut invalid = selected.clone();
            invalid.cpu_request_millis = cpu;
            invalid.memory_request_bytes = memory;
            assert!(invalid.validate().is_err());
        }
        selected.cpu_millis = None;
        selected.memory_bytes = None;
        selected.validate().unwrap(); // The host validates resolved default limits.
        selected.effective_resources = Some(Resources {
            cpu_millis: 4000,
            memory_bytes: 4 * 1024 * 1024 * 1024,
            pids_limit: 4096,
            cpu_request_millis: 500,
            memory_request_bytes: 512 * 1024 * 1024,
            disk_bytes: None,
        });
        assert!(
            selected.validate().is_err(),
            "templates cannot provide effective metadata"
        );
    }

    #[test]
    fn only_bounded_safe_unix_configuration_is_accepted() {
        config().validate().unwrap();
        let mut bare = config();
        bare.endpoint = "/run/bruh-sandbox/hostd.sock".into();
        bare.validate().unwrap();
        for endpoint in [
            "tcp://localhost:80",
            "relative",
            "unix:///bad\0path",
            "unix://relative",
        ] {
            let mut c = config();
            c.endpoint = endpoint.into();
            assert!(c.validate().is_err(), "{endpoint}");
        }
        let mut c = config();
        c.pids_limit = 0;
        assert!(c.validate().is_err());
        let mut c = config();
        c.image = "--danger".into();
        assert!(c.validate().is_err());
        let mut c = config();
        c.snapshot = Some("base".into());
        assert!(c.validate().is_err());
        let mut c = config();
        c.host_id = Some("has space".into());
        assert!(c.validate().is_err());
        // The RFC 0025 reservation field is gone; the sandbox ID is the key now.
        assert!(
            serde_json::from_value::<Config>(json!({
                "endpoint":"unix:///run/bruh-sandbox/hostd.sock","image":"ubuntu:24.04",
                "reservation":"00000000-0000-4000-8000-000000000004"
            }))
            .is_err()
        );
    }
    #[test]
    fn construction_needs_no_runtime() {
        // Configuration validation builds providers outside any Tokio runtime.
        SandboxHost::new("test".into(), config()).unwrap();
    }
    #[test]
    fn the_reserved_spec_is_loopback_only_and_carries_the_origin() {
        let mut c = config();
        c.snapshot = Some("00000000-0000-4000-8000-000000000001".into());
        c.cpu_millis = Some(2000);
        let spec = c.spec();
        assert_eq!(spec.network, pb::NetworkMode::NETWORK_MODE_NONE);
        assert_eq!(spec.snapshot, "00000000-0000-4000-8000-000000000001");
        assert_eq!(spec.resources.cpu_millis, 2000);
        assert_eq!(spec.resources.memory_bytes, 0);
        assert_eq!(spec.resources.pids_limit, 4096);
    }
    #[test]
    fn ssh_endpoints_and_remote_commands_are_accepted_only_when_well_formed() {
        for endpoint in [
            "ssh://laptop",
            "ssh://user@vm-host",
            "ssh://user@vm-host:2222",
        ] {
            let mut c = config();
            c.endpoint = endpoint.into();
            c.validate().unwrap();
            assert!(
                matches!(c.endpoint().unwrap(), Endpoint::Ssh { .. }),
                "{endpoint}"
            );
            c.remote_command = Some("/home/user/bin/bruh-sandbox".into());
            c.validate().unwrap();
        }
        for endpoint in [
            "ssh://-oProxyCommand=x",
            "ssh://",
            "ssh://host/path",
            "http://host",
        ] {
            let mut c = config();
            c.endpoint = endpoint.into();
            assert!(c.validate().is_err(), "{endpoint}");
        }
        let mut c = config();
        c.endpoint = "ssh://host".into();
        for command in ["", "-oFoo", "bruh-sandbox\nrm -rf /"] {
            c.remote_command = Some(command.into());
            assert!(c.validate().is_err(), "{command:?}");
        }
        // remote_command means nothing for a local socket.
        let mut c = config();
        c.remote_command = Some("bruh-sandbox".into());
        assert!(c.validate().is_err());
    }
    #[test]
    fn docker_requires_full_network_and_is_omitted_when_off() {
        let mut c = config();
        assert!(serde_json::to_value(&c).unwrap().get("docker").is_none());
        assert!(c.spec().docker.is_unset());
        c.docker = true;
        assert!(c.validate().is_err(), "docker without network full");
        c.network = Network::Full;
        c.validate().unwrap();
        c.docker_storage_bytes = Some(8 << 30);
        c.validate().unwrap();
        let spec = c.spec();
        assert!(spec.docker.enabled);
        assert_eq!(spec.docker.storage_bytes, 8 << 30);
        let encoded = serde_json::to_value(&c).unwrap();
        assert_eq!(
            (
                encoded["docker"].clone(),
                encoded["docker_storage_bytes"].clone()
            ),
            (json!(true), json!(8u64 << 30))
        );
        c.docker_storage_bytes = Some(0);
        assert!(c.validate().is_err());
        c.docker = false;
        c.docker_storage_bytes = Some(1 << 30);
        assert!(c.validate().is_err(), "storage without docker");
    }
    #[test]
    fn network_defaults_to_none_and_is_omitted_when_none() {
        let c = config();
        assert_eq!(c.network, Network::None);
        assert!(serde_json::to_value(&c).unwrap().get("network").is_none());
        let full: Config = serde_json::from_value(json!({
            "endpoint":"unix:///run/bruh-sandbox/hostd.sock","image":"ubuntu:24.04","network":"full"
        }))
        .unwrap();
        assert_eq!(full.spec().network, pb::NetworkMode::NETWORK_MODE_FULL);
        assert_eq!(serde_json::to_value(&full).unwrap()["network"], "full");
        for bad in ["FULL", "bridge", ""] {
            assert!(
                serde_json::from_value::<Config>(json!({
                    "endpoint":"unix:///run/bruh-sandbox/hostd.sock","image":"ubuntu:24.04","network":bad
                }))
                .is_err()
            );
        }
    }
}
