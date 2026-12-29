//! Computer catalog, tool routing, and transport implementations.
pub mod ssh;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_compute::Provider;
use bruh_core::{
    computer::{Computer, ExecRequest},
    plugin::MachineToolRouter,
    tool::{
        Definitions, Done, Registry, Tool, ToolCtx, ToolDef, ToolOut, ToolRenderer,
        ToolSet,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use ssh::SshConfig;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// Provider configuration variants. Their interpretation lives in each backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ConfiguredProvider {
    /// One fixed computer, named after the provider. It provisions nothing.
    Ssh {
        ssh: SshConfig,
    },
    Docker {
        docker: bruh_compute_docker::DockerConfig,
    },
    Substrate {
        substrate: bruh_compute_substrate::Config,
    },
    SandboxHost {
        sandbox_host: bruh_compute_sandbox::Config,
    },
    Gce {
        gce: bruh_compute_gce::Config,
    },
}
impl ConfiguredProvider {
    pub fn validate(&self, name: &str) -> Result<()> {
        if let Self::Ssh { ssh } = self {
            validate_id(name)?;
            return ssh.validate();
        }
        self.build(name)?;
        Ok(())
    }
    pub fn build(&self, name: &str) -> Result<Arc<dyn Provider>> {
        Ok(match self {
            Self::Ssh { .. } => bail!(
                "{name} is an SSH computer, not a sandbox provider: attach to it with compute.attach; it cannot create, delete or snapshot sandboxes"
            ),
            Self::Docker { docker } => Arc::new(bruh_compute_docker::docker::Docker::new(
                name.into(),
                docker.clone(),
            )?),
            Self::Substrate { substrate } => Arc::new(bruh_compute_substrate::Substrate::new(
                name.into(),
                substrate.clone(),
            )?),
            Self::SandboxHost { sandbox_host } => Arc::new(bruh_compute_sandbox::SandboxHost::new(
                name.into(),
                sandbox_host.clone(),
            )?),
            Self::Gce { gce } => Arc::new(bruh_compute_gce::Gce::new(name.into(), gce.clone())?),
        })
    }
    pub fn docker(&self) -> Result<&bruh_compute_docker::DockerConfig> {
        match self {
            Self::Docker { docker } => Ok(docker),
            _ => bail!("operation requires a Docker provider; unsupported by this backend"),
        }
    }
    pub fn docker_mut(&mut self) -> Result<&mut bruh_compute_docker::DockerConfig> {
        match self {
            Self::Docker { docker } => Ok(docker),
            _ => bail!("operation requires a Docker provider"),
        }
    }
    pub fn with_create_options(
        self,
        name: &str,
        filesystem: Option<bruh_compute_docker::Filesystem>,
        snapshot: Option<String>,
    ) -> Result<Self> {
        Ok(match self {
            Self::Ssh { .. } => bail!("{name} is an SSH computer; it cannot create sandboxes"),
            Self::Docker { docker } => Self::Docker {
                docker: bruh_compute_docker::docker::Docker::new(name.into(), docker)?
                    .with_create_options(filesystem, snapshot)?
                    .config,
            },
            Self::Substrate { substrate } => {
                if filesystem.is_some() {
                    bail!(
                        "filesystem overrides are not supported by Substrate; storage belongs to its actor template"
                    );
                }
                Self::Substrate {
                    substrate: bruh_compute_substrate::Substrate::new(name.into(), substrate)?
                        .with_snapshot(snapshot)?
                        .config,
                }
            }
            Self::SandboxHost { sandbox_host } => {
                if filesystem.is_some() {
                    bail!(
                        "filesystem overrides are not supported by sandbox_host; storage belongs to its host service"
                    );
                }
                Self::SandboxHost {
                    sandbox_host: bruh_compute_sandbox::SandboxHost::new(
                        name.into(),
                        sandbox_host,
                    )?
                    .with_snapshot(snapshot)?
                    .config,
                }
            }
            Self::Gce { gce } => {
                if filesystem.is_some() {
                    bail!(
                        "filesystem overrides are not supported by gce; storage is the VM's boot disk"
                    );
                }
                Self::Gce {
                    gce: bruh_compute_gce::Gce::new(name.into(), gce)?
                        .with_snapshot(snapshot)?
                        .config,
                }
            }
        })
    }
    /// Choose Spot provisioning for a new GCE VM. Existing records may only
    /// repeat their frozen value.
    pub fn with_create_spot(self, spot: Option<bool>, existing: bool) -> Result<Self> {
        let Some(spot) = spot else {
            return Ok(self);
        };
        match self {
            Self::Gce { gce } => {
                if existing {
                    if gce.spot != spot {
                        bail!(
                            "spot conflicts with the saved creation spec; create cannot change an existing computer's provisioning model"
                        );
                    }
                    return Ok(Self::Gce { gce });
                }
                let mut gce = gce;
                gce.spot = spot;
                gce.validate()?;
                Ok(Self::Gce { gce })
            }
            _ => bail!("spot is only supported by gce providers"),
        }
    }
    /// Cap a new GCE VM's running time; GCE stops it server-side. Existing
    /// records may only repeat their frozen value.
    pub fn with_create_max_run_duration(self, secs: Option<u64>, existing: bool) -> Result<Self> {
        let Some(secs) = secs else {
            return Ok(self);
        };
        match self {
            Self::Gce { mut gce } => {
                if existing {
                    if gce.max_run_duration_secs != Some(secs) {
                        bail!(
                            "max_run_duration_secs conflicts with the saved creation spec; create cannot change an existing computer's runtime cap"
                        );
                    }
                    return Ok(Self::Gce { gce });
                }
                gce.max_run_duration_secs = Some(secs);
                gce.validate()?;
                Ok(Self::Gce { gce })
            }
            _ => bail!("max_run_duration_secs is only supported by gce providers"),
        }
    }
    /// Resolve a sandbox-host execution environment before reservation. Existing
    /// saved or journaled creation requests cannot change their frozen runtime.
    pub fn with_create_runtime(
        self,
        runtime: Option<bruh_compute_sandbox::Runtime>,
        existing: bool,
    ) -> Result<Self> {
        let Some(runtime) = runtime else {
            return Ok(self);
        };
        match self {
            Self::SandboxHost { mut sandbox_host } => {
                if (existing || sandbox_host.is_prepared()) && sandbox_host.runtime != runtime {
                    bail!(
                        "runtime override conflicts with the saved creation spec; create cannot change an existing computer's runtime"
                    );
                }
                sandbox_host.runtime = runtime;
                sandbox_host.validate()?;
                Ok(Self::SandboxHost { sandbox_host })
            }
            _ => bail!("runtime overrides are only supported by sandbox_host providers"),
        }
    }
    /// Set a Firecracker disk capacity without converting observed defaults into
    /// creation intent. Existing records can repeat known sizes, never resize.
    pub fn with_create_disk(self, disk_bytes: Option<u64>, existing: bool) -> Result<Self> {
        let Some(disk) = disk_bytes else {
            return Ok(self);
        };
        match self {
            Self::SandboxHost { mut sandbox_host } => {
                if sandbox_host.runtime != bruh_compute_sandbox::Runtime::Firecracker {
                    bail!("disk_bytes is only supported by sandbox_host firecracker");
                }
                if existing || sandbox_host.is_prepared() {
                    let frozen = sandbox_host
                        .effective_resources
                        .and_then(|r| r.disk_bytes)
                        .or(sandbox_host.disk_bytes);
                    if frozen != Some(disk) {
                        bail!(
                            "disk_bytes conflicts with the saved creation spec or its size is unknown; create cannot resize an existing computer"
                        );
                    }
                    return Ok(Self::SandboxHost { sandbox_host });
                }
                sandbox_host.disk_bytes = Some(disk);
                sandbox_host.validate()?;
                Ok(Self::SandboxHost { sandbox_host })
            }
            Self::Gce { gce } => {
                if existing {
                    if gce.disk_bytes != Some(disk) {
                        bail!(
                            "disk_bytes conflicts with the saved creation spec or its size is unknown; create cannot resize an existing computer"
                        );
                    }
                    return Ok(Self::Gce { gce });
                }
                Ok(Self::Gce {
                    gce: bruh_compute_gce::Gce::new("gce".into(), gce)?
                        .with_resources(None, None, Some(disk), None)?
                        .config,
                })
            }
            _ => bail!("disk_bytes is only supported by sandbox_host firecracker and gce"),
        }
    }
    /// Resolve per-create limits in the backend before saving the creation spec.
    /// Existing records may only repeat their frozen overrides, never resize.
    pub async fn with_create_resources(
        self,
        name: &str,
        cpu_millis: Option<u32>,
        memory_bytes: Option<u64>,
        existing: bool,
    ) -> Result<Self> {
        self.with_create_resources_and_requests(
            name,
            cpu_millis,
            memory_bytes,
            None,
            None,
            existing,
        )
        .await
    }
    /// Merge limits and sandbox-host admission baselines atomically. Existing
    /// records compare the host's frozen effective values, never new defaults.
    pub async fn with_create_resources_and_requests(
        self,
        name: &str,
        cpu_millis: Option<u32>,
        memory_bytes: Option<u64>,
        cpu_request_millis: Option<u32>,
        memory_request_bytes: Option<u64>,
        existing: bool,
    ) -> Result<Self> {
        if let Self::Ssh { .. } = self {
            bail!("{name} is an SSH computer; it cannot create sandboxes");
        }
        if (cpu_request_millis.is_some() || memory_request_bytes.is_some())
            && !matches!(self, Self::SandboxHost { .. })
        {
            bail!("resource requests are only supported by sandbox_host providers");
        }
        if !existing
            && matches!(&self, Self::SandboxHost { sandbox_host } if sandbox_host.effective_resources.is_some())
        {
            bail!(
                "effective_resources is observed reservation metadata, not a provider template option"
            );
        }
        let (cpu, memory) = match &self {
            Self::Ssh { .. } => unreachable!("refused above"),
            Self::Docker { docker } => (docker.cpu_millis, docker.memory_bytes),
            Self::Substrate { substrate } => substrate
                .sizing
                .as_ref()
                .map(|s| (s.cpu_millis, s.memory_bytes))
                .unwrap_or_default(),
            Self::SandboxHost { sandbox_host } => sandbox_host
                .effective_resources
                .map(|resources| (Some(resources.cpu_millis), Some(resources.memory_bytes)))
                .unwrap_or((sandbox_host.cpu_millis, sandbox_host.memory_bytes)),
            Self::Gce { gce } => (gce.cpu_millis, gce.memory_bytes),
        };
        let (cpu_request, memory_request, prepared) = match &self {
            Self::SandboxHost { sandbox_host } => {
                let requests = sandbox_host
                    .effective_resources
                    .map(|resources| {
                        (
                            Some(resources.cpu_request_millis),
                            Some(resources.memory_request_bytes),
                        )
                    })
                    .unwrap_or((
                        sandbox_host.cpu_request_millis.or(cpu),
                        sandbox_host.memory_request_bytes.or(memory),
                    ));
                (requests.0, requests.1, sandbox_host.is_prepared())
            }
            _ => (None, None, false),
        };
        if existing || prepared {
            if cpu_millis.is_some_and(|v| Some(v) != cpu)
                || memory_bytes.is_some_and(|v| Some(v) != memory)
                || cpu_request_millis.is_some_and(|v| Some(v) != cpu_request)
                || memory_request_bytes.is_some_and(|v| Some(v) != memory_request)
            {
                bail!(
                    "resource overrides conflict with the saved creation spec; create cannot resize or change resource requests on an existing computer"
                );
            }
            return Ok(self);
        }
        Ok(match self {
            Self::Ssh { .. } => unreachable!("refused above"),
            Self::Docker { mut docker } => {
                docker.cpu_millis = cpu_millis.or(docker.cpu_millis);
                docker.memory_bytes = memory_bytes.or(docker.memory_bytes);
                docker.validate()?;
                Self::Docker { docker }
            }
            Self::Substrate { substrate } => Self::Substrate {
                substrate: bruh_compute_substrate::Substrate::new(name.into(), substrate)?
                    .with_resources(cpu_millis, memory_bytes)
                    .await?
                    .config,
            },
            Self::SandboxHost { mut sandbox_host } => {
                sandbox_host.cpu_millis = cpu_millis.or(sandbox_host.cpu_millis);
                sandbox_host.memory_bytes = memory_bytes.or(sandbox_host.memory_bytes);
                sandbox_host.cpu_request_millis =
                    cpu_request_millis.or(sandbox_host.cpu_request_millis);
                sandbox_host.memory_request_bytes =
                    memory_request_bytes.or(sandbox_host.memory_request_bytes);
                sandbox_host.validate()?;
                Self::SandboxHost { sandbox_host }
            }
            Self::Gce { gce } => Self::Gce {
                gce: bruh_compute_gce::Gce::new(name.into(), gce)?
                    .with_resources(cpu_millis, memory_bytes, None, None)?
                    .config,
            },
        })
    }
    /// Acquire host-side origin/dependency pins before saving a frozen sandbox_host spec.
    /// Providers without durable reservations retain their original creation path.
    pub async fn prepare(self, provider: &str, request_id: &str, computer: &str) -> Result<Self> {
        Ok(match self {
            Self::SandboxHost { sandbox_host } => Self::SandboxHost {
                sandbox_host: bruh_compute_sandbox::SandboxHost::new(
                    provider.into(),
                    sandbox_host,
                )?
                .prepare(request_id, computer)
                .await?,
            },
            other => other,
        })
    }
    pub fn snapshot(&self) -> Option<&str> {
        match self {
            Self::Ssh { .. } => None,
            Self::Docker { docker } => docker.snapshot.as_deref(),
            Self::Substrate { substrate } => substrate.snapshot.as_deref(),
            Self::SandboxHost { sandbox_host } => sandbox_host.snapshot.as_deref(),
            Self::Gce { gce } => gce.snapshot.as_deref(),
        }
    }
    pub fn same_snapshot_scope(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Docker { docker: a }, Self::Docker { docker: b }) => a.context == b.context,
            (Self::Substrate { substrate: a }, Self::Substrate { substrate: b }) => {
                a.same_snapshot_scope(b)
            }
            (Self::SandboxHost { sandbox_host: a }, Self::SandboxHost { sandbox_host: b }) => {
                a.endpoint == b.endpoint
                    && match (&a.host_id, &b.host_id) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    }
            }
            (Self::Gce { gce: a }, Self::Gce { gce: b }) => a.same_snapshot_scope(b),
            _ => false,
        }
    }
    fn endpoint(&self, request: &str) -> String {
        match self {
            Self::Ssh { ssh } => ssh.endpoint(),
            Self::Docker { docker } => format!("docker://{}/{request}", docker.context),
            Self::Substrate { substrate } => format!(
                "substrate:{}/{}/{request}",
                substrate.api_url.trim_end_matches('/'),
                substrate.atespace
            ),
            Self::SandboxHost { sandbox_host } => {
                format!("sandbox_host:{}/{request}", sandbox_host.endpoint)
            }
            Self::Gce { gce } => format!("gce:{}/{}/{request}", gce.project, gce.zone),
        }
    }
}

/// Durable creation record. Freeze the original provider settings so changing a
/// provider default cannot silently point deletion at another endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Sandbox {
    pub provider: String,
    pub request_id: String,
    #[serde(flatten)]
    pub config: ConfiguredProvider,
}
// serde's flatten + deny_unknown_fields cannot deserialize the legacy record
// shape reliably. Decode its explicit alternatives, retaining strict key checks.
impl<'de> Deserialize<'de> for Sandbox {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            provider: String,
            request_id: String,
            docker: Option<bruh_compute_docker::DockerConfig>,
            substrate: Option<bruh_compute_substrate::Config>,
            sandbox_host: Option<bruh_compute_sandbox::Config>,
            gce: Option<bruh_compute_gce::Config>,
        }
        let fields = Fields::deserialize(deserializer)?;
        let config = match (
            fields.docker,
            fields.substrate,
            fields.sandbox_host,
            fields.gce,
        ) {
            (Some(docker), None, None, None) => ConfiguredProvider::Docker { docker },
            (None, Some(substrate), None, None) => ConfiguredProvider::Substrate { substrate },
            (None, None, Some(sandbox_host), None) => {
                ConfiguredProvider::SandboxHost { sandbox_host }
            }
            (None, None, None, Some(gce)) => ConfiguredProvider::Gce { gce },
            _ => {
                return Err(serde::de::Error::custom(
                    "sandbox requires exactly one backend",
                ));
            }
        };
        Ok(Self {
            provider: fields.provider,
            request_id: fields.request_id,
            config,
        })
    }
}
impl Sandbox {
    pub fn validate(&self) -> Result<()> {
        if matches!(self.config, ConfiguredProvider::Ssh { .. }) {
            bail!("an SSH provider cannot back a sandbox record");
        }
        self.config.validate(&self.provider)?;
        if self.request_id.is_empty()
            || self.request_id.len() > 64
            || !self
                .request_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            bail!("invalid sandbox creation request ID");
        }
        Ok(())
    }
}

/// A computer an agent can attach: an SSH provider's one computer or a saved
/// managed sandbox. This is inventory, not configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComputerSpec {
    Ssh(SshConfig),
    Sandbox(Box<Sandbox>),
}
impl ComputerSpec {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Ssh(ssh) => ssh.validate(),
            Self::Sandbox(sandbox) => sandbox.validate(),
        }
    }
    pub fn sandbox(&self) -> Option<&Sandbox> {
        match self {
            Self::Sandbox(sandbox) => Some(sandbox),
            Self::Ssh(_) => None,
        }
    }
    pub fn endpoint(&self) -> String {
        match self {
            Self::Ssh(ssh) => ssh.endpoint(),
            Self::Sandbox(sandbox) => sandbox.config.endpoint(&sandbox.request_id),
        }
    }
    pub fn working_directory(&self) -> String {
        match self {
            Self::Ssh(ssh) => ssh
                .cwd
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "remote home".into()),
            Self::Sandbox(_) => "/workspace".into(),
        }
    }
    /// How to connect it; the spec itself is the connection's identity.
    pub fn config(&self) -> ComputerConfig {
        ComputerConfig {
            endpoint: self.endpoint(),
            working_directory: self.working_directory(),
            identity: Some(self.clone()),
            connector: match self {
                Self::Ssh(ssh) => Arc::new(ssh.clone()),
                Self::Sandbox(sandbox) => Arc::new(SandboxConnector((**sandbox).clone())),
            },
        }
    }
}

/// Everything an agent can attach: each SSH provider's computer and each saved
/// sandbox. Creation refuses an SSH provider's name; should one be added later,
/// the sandbox keeps the name so it can still be managed and deleted.
pub fn inventory(
    providers: &BTreeMap<String, ConfiguredProvider>,
    sandboxes: &BTreeMap<String, Sandbox>,
) -> BTreeMap<String, ComputerSpec> {
    let mut inventory: BTreeMap<_, _> = providers
        .iter()
        .filter_map(|(id, provider)| match provider {
            ConfiguredProvider::Ssh { ssh } => Some((id.clone(), ComputerSpec::Ssh(ssh.clone()))),
            _ => None,
        })
        .collect();
    for (id, sandbox) in sandboxes {
        inventory.insert(id.clone(), ComputerSpec::Sandbox(Box::new(sandbox.clone())));
    }
    inventory
}

struct SandboxConnector(Sandbox);
#[async_trait]
impl Connector for SandboxConnector {
    async fn connect(&self) -> Result<Connected> {
        let provider = self.0.config.build(&self.0.provider)?;
        Ok(Connected {
            computer: provider.connect(&self.0.request_id).await?,
            cwd: "/workspace".into(),
        })
    }
}

/// A provider creates a connection, never a model-visible tool implementation.
/// Docker/cloud providers can implement this without changing routing or file tools.
#[async_trait]
pub trait Connector: Send + Sync {
    async fn connect(&self) -> Result<Connected>;
}
pub struct Connected {
    pub computer: Arc<dyn Computer>,
    pub cwd: PathBuf,
}
/// How to connect one computer. Agents attaching the same ID share one live
/// connection only while its endpoint and identity are unchanged.
#[derive(Clone)]
pub struct ComputerConfig {
    pub endpoint: String,
    pub working_directory: String,
    /// The saved spec it connects, when there is one.
    pub identity: Option<ComputerSpec>,
    pub connector: Arc<dyn Connector>,
}

/// The root agent's name; every other agent is named by its spawn.
pub const ROOT_AGENT: &str = "root";

#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub id: String,
    pub endpoint: String,
    pub cwd: String,
    /// The asking agent's calls run here.
    pub attached: bool,
    /// Live in this session; for `local`, local execution is enabled.
    pub connected: bool,
    pub connecting: bool,
    /// Agents in this session whose calls run here.
    pub agents: Vec<String>,
    pub capabilities: String,
    /// Selected frozen runtime for a managed sandbox-host computer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime: Option<bruh_compute_sandbox::Runtime>,
    /// Host-observed resources saved at reservation; unknown for legacy records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_resources: Option<bruh_compute_sandbox::Resources>,
    pub error: Option<String>,
}

const REMOTE_CAPABILITIES: &str = "bash, read, write, edit";

/// One live connection, shared by every agent attached to its computer. It
/// closes once the last of them lets go; revocation closes it at once, and an
/// agent still holding it is refused rather than moved anywhere else.
struct Link {
    id: String,
    endpoint: String,
    identity: Option<ComputerSpec>,
    cwd: PathBuf,
    computer: Mutex<Option<Arc<dyn Computer>>>,
}
impl Link {
    fn computer(&self) -> Option<Arc<dyn Computer>> {
        self.computer.lock().unwrap().clone()
    }
    fn revoke(&self) {
        self.computer.lock().unwrap().take();
    }
    fn serves(&self, config: &ComputerConfig) -> bool {
        self.endpoint == config.endpoint && self.identity == config.identity
    }
}

/// One agent's execution target: `local` until it attaches a computer.
/// Held by the agent's own routed tools and compute methods, so it goes away
/// with the agent; a later agent of the same name starts on `local`, unless
/// it replays a journal that recorded a computer ([`Attachment::restore`]).
pub struct Attachment {
    agent: String,
    /// A spawn-time pin, fixed for the agent's life.
    pin: Mutex<Option<String>>,
    link: Mutex<Option<Arc<Link>>>,
}
impl Attachment {
    fn new(agent: &str) -> Self {
        Self {
            agent: agent.into(),
            pin: Mutex::new(None),
            link: Mutex::new(None),
        }
    }
    pub fn agent(&self) -> &str {
        &self.agent
    }
    /// The computer this agent's calls go to.
    pub fn target(&self) -> String {
        if let Some(pin) = self.pin.lock().unwrap().clone() {
            return pin;
        }
        self.link
            .lock()
            .unwrap()
            .as_ref()
            .map_or_else(|| "local".into(), |link| link.id.clone())
    }
    fn set(&self, link: Option<Arc<Link>>) {
        // The previous link may be the last reference: drop it unlocked.
        let previous = std::mem::replace(&mut *self.link.lock().unwrap(), link);
        drop(previous);
    }
    /// Back on `id` as a journal recorded, never connecting: a link with no
    /// computer, as a revoked one leaves, unless the agent already holds a
    /// link to `id` or is pinned; `local` detaches. Whether it is now on
    /// `id`, not connected.
    fn restore(&self, id: &str) -> bool {
        if id == "local" {
            if self.pin.lock().unwrap().is_none() {
                self.set(None);
            }
            return false;
        }
        if self.pin.lock().unwrap().is_none() {
            let held = self
                .link
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|link| link.id == id);
            if !held {
                self.set(Some(Arc::new(Link {
                    id: id.to_owned(),
                    endpoint: String::new(),
                    identity: None,
                    cwd: PathBuf::new(),
                    computer: Mutex::new(None),
                })));
            }
        }
        let connected = self
            .link
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|link| link.id == id && link.computer().is_some());
        self.target() == id && !connected
    }
    fn may_change_to(&self, id: &str) -> Result<()> {
        match self.pin.lock().unwrap().as_deref() {
            Some(pin) if pin != id => bail!(
                "agent {} is pinned to computer {pin} by its spawn; it cannot change computers",
                self.agent
            ),
            _ => Ok(()),
        }
    }
}

struct Pending {
    valid: AtomicBool,
    cancelled: tokio::sync::Notify,
    identity: Option<ComputerSpec>,
}
impl Pending {
    fn cancel(&self) {
        self.valid.store(false, Ordering::Release);
        self.cancelled.notify_one();
    }
}

struct State {
    agents: BTreeMap<String, Weak<Attachment>>,
    links: BTreeMap<String, Weak<Link>>,
    pending: BTreeMap<String, Arc<Pending>>,
    /// Serializes attaching one computer, so concurrent agents share a connection.
    gates: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// The last failed connection per computer, model-safe.
    errors: BTreeMap<String, String>,
    /// Current SSH providers, once known. A connection to a superseded one
    /// never publishes.
    ssh: Option<BTreeMap<String, SshConfig>>,
    /// The session's directory, as last reported. Shown as the local entry's
    /// directory; the local target itself runs wherever the session is.
    local_cwd: PathBuf,
    local_enabled: bool,
    closed: bool,
}
impl State {
    fn revoke(&mut self, id: &str) {
        if let Some(link) = self.links.remove(id).and_then(|link| link.upgrade()) {
            link.revoke();
        }
        if let Some(pending) = self.pending.remove(id) {
            pending.cancel();
        }
    }
    fn live(&self, id: &str) -> Option<Arc<Link>> {
        self.links
            .get(id)
            .and_then(Weak::upgrade)
            .filter(|link| link.computer().is_some())
    }
}

struct Inner {
    state: Mutex<State>,
    capabilities: Mutex<BTreeSet<String>>,
    /// Bumped whenever an agent's target or a computer's connection changes.
    changes: tokio::sync::watch::Sender<u64>,
}
impl Inner {
    fn changed(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }
    fn agent(&self, name: &str) -> Arc<Attachment> {
        let mut state = self.state.lock().unwrap();
        state.agents.retain(|_, agent| agent.strong_count() > 0);
        if let Some(agent) = state.agents.get(name).and_then(Weak::upgrade) {
            return agent;
        }
        let agent = Arc::new(Attachment::new(name));
        state.agents.insert(name.into(), Arc::downgrade(&agent));
        agent
    }
    /// A pin attaches to this session's live connection, never connects.
    fn pin(&self, agent: &Attachment, computer: &str) {
        *agent.pin.lock().unwrap() = Some(computer.to_owned());
        if computer != "local" {
            let live = self.state.lock().unwrap().live(computer);
            if let Some(link) = live {
                agent.set(Some(link));
            }
        }
        self.changed();
    }
}

/// Removes an abandoned connection attempt, including when its caller is dropped.
struct Attempt<'a> {
    inner: &'a Inner,
    id: &'a str,
    pending: Arc<Pending>,
}
impl Drop for Attempt<'_> {
    /// Also after the outcome is published: connected, failed or revoked.
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        if state
            .pending
            .get(self.id)
            .is_some_and(|pending| Arc::ptr_eq(pending, &self.pending))
        {
            state.pending.remove(self.id);
        }
        drop(state);
        self.inner.changed();
    }
}

pub fn validate_id(id: &str) -> Result<()> {
    if id == "local"
        || id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    {
        bail!("invalid or reserved computer ID: {id}");
    }
    Ok(())
}

/// Routes every agent's machine tools to the one computer that agent attached.
pub struct Catalog {
    inner: Arc<Inner>,
    root: Arc<Attachment>,
    definitions: Definitions,
}
impl Drop for Catalog {
    fn drop(&mut self) {
        self.close();
    }
}
impl Catalog {
    /// Local-only tools (browser, desktop) are routed too.
    /// Sleep and the core task table are execution-target independent.
    /// Definitions are published once: attachments never change them.
    pub fn new(
        local: &Registry,
        registry: &Registry,
        cwd: PathBuf,
        local_enabled: bool,
    ) -> Result<Arc<Self>> {
        let mut originals = Vec::new();
        for spec in local.all_specs() {
            let tool = local.get(&spec.name).expect("local tool snapshot");
            let def = ToolDef {
                asyncness: local.asyncness(&spec.name).unwrap_or_default(),
                concurrency: local.concurrency(&spec.name),
                name: spec.name,
                description: spec.description,
                parameters: spec.parameters,
            };
            if def.name == "sleep" {
                registry.register(tool, def)?;
            } else {
                originals.push((tool, def));
            }
        }
        let root = Arc::new(Attachment::new(ROOT_AGENT));
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                agents: BTreeMap::from([(ROOT_AGENT.to_owned(), Arc::downgrade(&root))]),
                links: BTreeMap::new(),
                pending: BTreeMap::new(),
                gates: BTreeMap::new(),
                errors: BTreeMap::new(),
                ssh: None,
                local_cwd: cwd,
                local_enabled,
                closed: false,
            }),
            changes: tokio::sync::watch::Sender::new(0),
            capabilities: Mutex::new(originals.iter().map(|(_, def)| def.name.clone()).collect()),
        });
        let mut set = ToolSet::new();
        for (local, def) in originals {
            let (tool, def) = Routed::bind(inner.clone(), root.clone(), None, false, local, def);
            set.push(tool, def);
        }
        let definitions = registry.register_set(set)?;
        Ok(Arc::new(Self {
            inner,
            root,
            definitions,
        }))
    }

    /// Wrap local-only plugin bindings in this agent's existing machine route.
    /// The supplied pin is from its validated spawn spec; it cannot connect to
    /// a new computer or cause a fallback on connection failure.
    pub fn local_tool_router(
        &self,
        agent: &str,
        pinned: Option<(&str, &Path)>,
    ) -> MachineToolRouter {
        let root = agent == ROOT_AGENT;
        let agent = self.agent(agent);
        let inner = self.inner.clone();
        let scope = pinned.map(|(computer, cwd)| Scope {
            computer: computer.to_owned(),
            cwd: cwd.to_path_buf(),
        });
        Arc::new(move |local, def| {
            if root && inner.capabilities.lock().unwrap().insert(def.name.clone()) {
                inner.changed();
            }
            if let Some(scope) = &scope {
                inner.pin(&agent, &scope.computer);
            }
            Routed::bind(
                inner.clone(),
                agent.clone(),
                scope.clone(),
                true,
                local,
                def,
            )
        })
    }

    /// The root agent's attachment.
    pub fn root(&self) -> Arc<Attachment> {
        self.root.clone()
    }
    /// The live attachment of the agent with this name, or a new one on `local`.
    pub fn agent(&self, name: &str) -> Arc<Attachment> {
        self.inner.agent(name)
    }

    /// Bumped whenever an agent attaches, detaches or is pinned, or a
    /// computer starts connecting, connects, fails or is revoked: what
    /// [`Catalog::session`] reports may have changed. For frontends'
    /// indicators; nothing routes by it.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }

    /// Run all of `agent`'s calls on `id` from now on, sharing this session's live
    /// connection while its endpoint and identity are unchanged, or connecting.
    /// A failure leaves the agent where it was.
    pub async fn attach(&self, agent: &Attachment, id: &str, config: ComputerConfig) -> Result<()> {
        validate_id(id)?;
        agent.may_change_to(id)?;
        let gate = {
            let mut state = self.inner.state.lock().unwrap();
            if state.closed {
                bail!("computers are shut down for this session");
            }
            state.gates.entry(id.to_owned()).or_default().clone()
        };
        let _gate = gate.lock().await;
        let attempt = {
            let mut state = self.inner.state.lock().unwrap();
            if state.closed {
                bail!("computers are shut down for this session");
            }
            if let Some(link) = state.links.get(id).and_then(Weak::upgrade) {
                if link.computer().is_some() && link.serves(&config) {
                    drop(state);
                    agent.set(Some(link));
                    self.inner.changed();
                    return Ok(());
                }
                // Another spec under this name replaces the connection for everyone.
                link.revoke();
            }
            state.links.remove(id);
            state.errors.remove(id);
            let pending = Arc::new(Pending {
                valid: AtomicBool::new(true),
                cancelled: tokio::sync::Notify::new(),
                identity: config.identity.clone(),
            });
            if let Some(old) = state.pending.insert(id.to_owned(), pending.clone()) {
                old.cancel();
            }
            Attempt {
                inner: &self.inner,
                id,
                pending,
            }
        };
        self.inner.changed();
        let result = tokio::select! {
            result = config.connector.connect() => result,
            _ = attempt.pending.cancelled.notified() => {
                bail!("computer {id} was revoked while connecting");
            }
        };
        let mut state = self.inner.state.lock().unwrap();
        if !attempt.pending.valid.load(Ordering::Acquire) || state.closed {
            bail!("computer {id} was revoked while connecting");
        }
        let connected = match result.and_then(|connected| {
            anyhow::ensure!(
                connected.cwd.is_absolute(),
                "computer provider returned a non-absolute working directory"
            );
            Ok(connected)
        }) {
            Ok(connected) => connected,
            Err(error) => {
                state
                    .errors
                    .insert(id.to_owned(), bruh_core::diagnostics::model_error(&error));
                return Err(error);
            }
        };
        if let (Some(ComputerSpec::Ssh(ssh)), Some(current)) = (&config.identity, &state.ssh)
            && current.get(id) != Some(ssh)
        {
            bail!("SSH provider {id} changed while connecting; attach again");
        }
        let link = Arc::new(Link {
            id: id.to_owned(),
            endpoint: config.endpoint,
            identity: config.identity,
            cwd: connected.cwd,
            computer: Mutex::new(Some(connected.computer)),
        });
        state.links.insert(id.to_owned(), Arc::downgrade(&link));
        drop(state);
        agent.set(Some(link));
        Ok(())
    }

    /// Return `agent` to `local`. A pinned agent cannot.
    pub fn detach(&self, agent: &Attachment) -> Result<()> {
        agent.may_change_to("local")?;
        agent.set(None);
        self.inner.changed();
        Ok(())
    }

    /// Close a computer's connection for every agent. Agents attached to it
    /// stay attached and are refused until they attach again or detach.
    pub fn revoke(&self, id: &str) {
        self.inner.state.lock().unwrap().revoke(id);
        self.inner.changed();
    }

    /// Apply the current providers: an SSH computer whose provider changed or
    /// was removed is revoked. Unchanged ones keep their connections.
    pub fn set_providers(&self, providers: &BTreeMap<String, ConfiguredProvider>) {
        let ssh: BTreeMap<String, SshConfig> = providers
            .iter()
            .filter_map(|(id, provider)| match provider {
                ConfiguredProvider::Ssh { ssh } => Some((id.clone(), ssh.clone())),
                _ => None,
            })
            .collect();
        let mut state = self.inner.state.lock().unwrap();
        let stale = |id: &String, identity: &Option<ComputerSpec>| matches!(identity, Some(ComputerSpec::Ssh(old)) if ssh.get(id) != Some(old));
        let mut revoked: Vec<String> = state
            .links
            .iter()
            .filter_map(|(id, link)| {
                let link = link.upgrade()?;
                stale(id, &link.identity).then(|| id.clone())
            })
            .collect();
        revoked.extend(
            state
                .pending
                .iter()
                .filter(|(id, pending)| stale(id, &pending.identity))
                .map(|(id, _)| id.clone()),
        );
        let changed = !revoked.is_empty();
        for id in revoked {
            state.revoke(&id);
        }
        state.ssh = Some(ssh);
        drop(state);
        if changed {
            self.inner.changed();
        }
    }

    /// Whether any agent in this session has a live connection to `id`.
    pub fn is_connected(&self, id: &str) -> bool {
        self.inner.state.lock().unwrap().live(id).is_some()
    }

    /// What this session uses: `local`, then every computer an agent is
    /// attached to or connecting to.
    pub fn session(&self) -> Vec<Entry> {
        let state = self.inner.state.lock().unwrap();
        let mut agents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (name, agent) in &state.agents {
            if let Some(agent) = agent.upgrade() {
                agents.entry(agent.target()).or_default().push(name.clone());
            }
        }
        let mut entries = vec![Entry {
            id: "local".into(),
            endpoint: "This computer".into(),
            cwd: state.local_cwd.display().to_string(),
            attached: false,
            connected: state.local_enabled && !state.closed,
            connecting: false,
            agents: agents.remove("local").unwrap_or_default(),
            capabilities: self
                .inner
                .capabilities
                .lock()
                .unwrap()
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            runtime: None,
            effective_resources: None,
            error: None,
        }];
        let ids: std::collections::BTreeSet<String> = state
            .links
            .iter()
            .filter(|(_, link)| link.strong_count() > 0)
            .map(|(id, _)| id.clone())
            .chain(state.pending.keys().cloned())
            .chain(agents.keys().cloned())
            .collect();
        for id in ids {
            let link = state.links.get(&id).and_then(Weak::upgrade);
            let pending = state.pending.get(&id);
            let identity = link
                .as_ref()
                .and_then(|link| link.identity.clone())
                .or_else(|| pending.and_then(|pending| pending.identity.clone()));
            entries.push(Entry {
                endpoint: link.as_ref().map_or_else(
                    || {
                        identity
                            .as_ref()
                            .map(ComputerSpec::endpoint)
                            .unwrap_or_default()
                    },
                    |link| link.endpoint.clone(),
                ),
                cwd: link.as_ref().map_or_else(
                    || {
                        identity
                            .as_ref()
                            .map(ComputerSpec::working_directory)
                            .unwrap_or_default()
                    },
                    |link| link.cwd.display().to_string(),
                ),
                attached: false,
                connected: link.as_ref().is_some_and(|link| link.computer().is_some()),
                connecting: pending.is_some(),
                agents: agents.remove(&id).unwrap_or_default(),
                capabilities: REMOTE_CAPABILITIES.into(),
                runtime: None,
                effective_resources: None,
                error: state.errors.get(&id).cloned(),
                id,
            });
        }
        entries
    }

    /// The inventory as `agent` sees it: `local`, every attachable computer and
    /// anything else in use in this session, marking where its calls run.
    pub fn list(
        &self,
        agent: &Attachment,
        inventory: &BTreeMap<String, ComputerSpec>,
    ) -> Vec<Entry> {
        let target = agent.target();
        let mut entries = self.session();
        for (id, spec) in inventory {
            if !entries.iter().any(|entry| &entry.id == id) {
                entries.push(Entry {
                    id: id.clone(),
                    endpoint: spec.endpoint(),
                    cwd: spec.working_directory(),
                    attached: false,
                    connected: false,
                    connecting: false,
                    agents: Vec::new(),
                    capabilities: REMOTE_CAPABILITIES.into(),
                    runtime: None,
                    effective_resources: None,
                    error: self.inner.state.lock().unwrap().errors.get(id).cloned(),
                });
            }
        }
        entries[1..].sort_by(|a, b| a.id.cmp(&b.id));
        for entry in &mut entries {
            entry.attached = entry.id == target;
            let sandbox_host = inventory
                .get(&entry.id)
                .and_then(ComputerSpec::sandbox)
                .and_then(|sandbox| match &sandbox.config {
                    ConfiguredProvider::SandboxHost { sandbox_host } => Some(sandbox_host),
                    _ => None,
                });
            entry.runtime = sandbox_host.map(|host| host.runtime);
            entry.effective_resources = sandbox_host.and_then(|host| host.effective_resources);
        }
        entries
    }

    /// Resolve an agent's directory on a computer connected in this session.
    /// `creator_cwd` is supplied only when the creator runs on that same target.
    /// Remote paths are normalized lexically, never inspected through the
    /// controller's fs.
    pub fn resolve_cwd(
        &self,
        computer: &str,
        cwd: Option<&Path>,
        creator_cwd: Option<&Path>,
    ) -> Result<PathBuf> {
        let base = {
            let state = self.inner.state.lock().unwrap();
            if computer == "local" {
                anyhow::ensure!(
                    state.local_enabled && !state.closed,
                    "local execution is disabled in this session; no fallback"
                );
                creator_cwd.unwrap_or(&state.local_cwd).to_path_buf()
            } else {
                let link = state.live(computer).with_context(|| {
                    format!("computer `{computer}` is not connected in this session; attach it first with compute.attach; no local fallback")
                })?;
                creator_cwd.unwrap_or(&link.cwd).to_path_buf()
            }
        };
        let mut resolved = PathBuf::new();
        for part in base
            .join(cwd.unwrap_or_else(|| Path::new(".")))
            .components()
        {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                part => resolved.push(part),
            }
        }
        anyhow::ensure!(
            resolved.is_absolute(),
            "computer working directory must be absolute"
        );
        if computer == "local" {
            anyhow::ensure!(
                resolved.is_dir(),
                "{} is not a directory",
                resolved.display()
            );
        }
        Ok(resolved)
    }

    /// Record where the session now is, for the local entry. Routing does not
    /// need it: local calls already run in the session's directory.
    pub fn set_local_cwd(&self, cwd: &Path) {
        self.inner.state.lock().unwrap().local_cwd = cwd.to_path_buf();
    }
    /// Allow or refuse local execution for every agent in this session.
    pub fn set_local_enabled(&self, enabled: bool) {
        self.inner.state.lock().unwrap().local_enabled = enabled;
    }

    pub fn close(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.closed = true;
        let ids: Vec<String> = state
            .links
            .keys()
            .chain(state.pending.keys())
            .cloned()
            .collect();
        for id in ids {
            state.revoke(&id);
        }
        drop(state);
        self.inner.changed();
        self.definitions.close();
    }
}

#[derive(Clone)]
struct Scope {
    computer: String,
    cwd: PathBuf,
}

struct Target {
    id: String,
    cwd: PathBuf,
    computer: Option<Arc<dyn Computer>>,
}

struct Routed {
    name: String,
    local: Arc<dyn Tool>,
    inner: Arc<Inner>,
    agent: Arc<Attachment>,
    scope: Option<Scope>,
    local_only: bool,
}
impl Routed {
    fn bind(
        inner: Arc<Inner>,
        agent: Arc<Attachment>,
        scope: Option<Scope>,
        local_only: bool,
        local: Arc<dyn Tool>,
        mut def: ToolDef,
    ) -> (Arc<dyn Tool>, ToolDef) {
        def.parameters["properties"]["computer"] = json!({"type":"string", "description":"Optional: the computer this agent runs on (local unless it attached one with compute.attach inside script). Naming any other computer is refused; there is no fallback."});
        def.description.push_str(if local_only {
            "\nRuns only when the agent's attached computer is local; remote agents cannot call it."
        } else {
            "\nRuns on this agent's attached computer (local unless compute.attach was called inside script); paths and localhost belong to it."
        });
        (
            Arc::new(Self {
                name: def.name.clone(),
                local,
                inner,
                agent,
                scope,
                local_only,
            }),
            def,
        )
    }

    /// Every entry point (tools, Node fs and Node processes) uses this same
    /// selection: the agent's one computer, never another and never a fallback.
    fn target(&self, requested: Option<&str>) -> std::result::Result<Target, String> {
        let state = self.inner.state.lock().unwrap();
        if state.closed {
            return Err("computers are shut down for this session; no local fallback".into());
        }
        let pin = self.agent.pin.lock().unwrap().clone();
        let link = self.agent.link.lock().unwrap().clone();
        let expected = pin
            .clone()
            .or_else(|| link.as_ref().map(|link| link.id.clone()))
            .unwrap_or_else(|| "local".into());
        if let Some(requested) = requested
            && requested != expected
        {
            return Err(match &pin {
                Some(pin) => format!(
                    "agent is pinned to computer {pin}; explicit different computer refused; no local fallback"
                ),
                None if expected == "local" => format!(
                    "this agent runs on local; to run on {requested}, call compute.attach({{computer:'{requested}'}}) inside script first"
                ),
                None => format!(
                    "this agent is attached to computer {expected} and all its calls run there; naming {requested} is refused (compute.detach({{}}) returns it to local); no local fallback"
                ),
            });
        }
        if expected == "local" {
            if !state.local_enabled {
                return Err("local execution is disabled for this session; no fallback".into());
            }
            return Ok(Target {
                id: expected,
                cwd: state.local_cwd.clone(),
                computer: None,
            });
        }
        let Some(link) = link.filter(|link| link.id == expected) else {
            return Err(format!(
                "computer {expected} is not connected for this agent; call compute.attach({{computer:'{expected}'}}) inside script; no local fallback"
            ));
        };
        let Some(computer) = link.computer() else {
            return Err(format!(
                "computer {expected} was disconnected (revoked, or bruh restarted) and this call did not run; no new calls are accepted until compute.attach({{computer:'{expected}'}}) or compute.detach({{}}); no local fallback"
            ));
        };
        if self.local_only || !matches!(self.name.as_str(), "bash" | "read" | "write" | "edit") {
            return Err(format!(
                "{} runs only on the local computer, and this agent is attached to {expected}; no local fallback",
                self.name
            ));
        }
        Ok(Target {
            id: expected,
            cwd: link.cwd.clone(),
            computer: Some(computer),
        })
    }

    fn context(&self, target: &Target, session: &ToolCtx) -> ToolCtx {
        ToolCtx {
            cwd: if target.computer.is_some() {
                self.scope
                    .as_ref()
                    .map_or_else(|| target.cwd.clone(), |scope| scope.cwd.clone())
            } else {
                // Local agents retain ordinary :cd behavior.
                session.cwd.clone()
            },
        }
    }
}
fn tagged(mut done: Done, id: &str) -> Done {
    done.metadata.computer = Some(id.to_owned());
    done
}
/// The tool's own renderer, shown the result as the tool wrote it.
impl ToolRenderer for Routed {
    fn render(&self, args: &Value, done: &Done) -> Option<bruh_core::tool::ToolPresentation> {
        let renderer = self.local.renderer()?;
        renderer.render(args, done)
    }
}
#[async_trait]
impl Tool for Routed {
    /// Every agent gets its own attachment, so attaching never moves another agent.
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        let attachment = self.inner.agent(agent);
        if let Some(scope) = &self.scope {
            self.inner.pin(&attachment, &scope.computer);
        }
        Some(Arc::new(Self {
            name: self.name.clone(),
            local: self
                .local
                .fork_for_agent(agent)
                .unwrap_or_else(|| self.local.clone()),
            inner: self.inner.clone(),
            agent: attachment,
            scope: self.scope.clone(),
            local_only: self.local_only,
        }))
    }
    fn scoped_to_computer(&self, computer: &str, cwd: &Path) -> Option<Arc<dyn Tool>> {
        self.inner.pin(&self.agent, computer);
        Some(Arc::new(Self {
            name: self.name.clone(),
            local: self.local.clone(),
            inner: self.inner.clone(),
            agent: self.agent.clone(),
            scope: Some(Scope {
                computer: computer.to_owned(),
                cwd: cwd.to_path_buf(),
            }),
            local_only: self.local_only,
        }))
    }
    /// Only a call that runs on this machine can reattach to a supervisor that
    /// outlived bruh; one routed to a computer cannot, so it is effectful.
    fn effect(&self) -> bruh_core::tool::Effect {
        match self.target(None) {
            Ok(target) if target.computer.is_none() => self.local.effect(),
            _ => bruh_core::tool::Effect::Effectful,
        }
    }
    fn attached_computer(&self) -> Option<String> {
        Some(self.agent.target())
    }
    fn restore_attachment(&self, computer: &str) -> bool {
        let restored = self.agent.restore(computer);
        self.inner.changed();
        restored
    }
    /// A supervised command that provably ran here is reattached here,
    /// whatever the agent is attached to now.
    fn local_executor(&self) -> Option<Arc<dyn Tool>> {
        Some(self.local.local_executor().unwrap_or_else(|| self.local.clone()))
    }
    fn output_schema(&self) -> Option<Value> {
        self.local.output_schema()
    }
    fn supports_nested(&self) -> bool {
        self.local.supports_nested()
    }
    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        self.local.renderer()?;
        Some(self)
    }
    fn process(&self) -> Option<&dyn bruh_core::process_run::Runner> {
        self.local.process()?;
        Some(self)
    }
    fn files(&self) -> Option<&dyn bruh_core::fs_op::FileSystem> {
        self.local.files()?;
        Some(self)
    }
    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.local.mcp_origin()
    }
    fn configure(
        &self,
        settings: &bruh_core::tool::BuiltinSettings,
        def: &ToolDef,
    ) -> Option<(Arc<dyn Tool>, ToolDef)> {
        let (local, def) = self.local.configure(settings, def)?;
        Some((
            Arc::new(Self {
                name: self.name.clone(),
                local,
                inner: self.inner.clone(),
                agent: self.agent.clone(),
                scope: self.scope.clone(),
                local_only: self.local_only,
            }),
            def,
        ))
    }
    async fn run(&self, mut args: Value, session: &ToolCtx) -> ToolOut {
        let requested = args.as_object_mut().and_then(|a| a.remove("computer"));
        let requested = match &requested {
            Some(Value::String(id)) => Some(id.as_str()),
            Some(_) => return ToolOut::err("computer must be a string"),
            None => None,
        };
        let target = match self.target(requested) {
            Ok(target) => target,
            Err(error) => return ToolOut::err(error),
        };
        let ctx = self.context(&target, session);
        let out = if let Some(computer) = &target.computer {
            match self.name.as_str() {
                "bash" => remote_bash(args, &ctx, computer.clone()).await,
                _ => self
                    .local
                    .run_on_computer(args, &ctx, computer.as_ref())
                    .await
                    .unwrap_or_else(|| ToolOut::err("unsupported computer capability")),
            }
        } else {
            self.local.run(args, &ctx).await
        };
        let id = target.id.clone();
        match out {
            ToolOut::Done(done) => ToolOut::Done(tagged(done, &id)),
            ToolOut::Deferred(work) => {
                ToolOut::Deferred(work.map(move |done| async move { tagged(done, &id) }))
            }
        }
    }
}

/// Structured child processes go where `bash` without a `computer` argument
/// would go. Remote transports merge streams and lack stdin and signals, so a
/// remote target refuses rather than running elsewhere or degrading output.
#[async_trait]
impl bruh_core::process_run::Runner for Routed {
    async fn run_process(
        &self,
        request: bruh_core::process_run::Request,
        session: &ToolCtx,
    ) -> std::result::Result<bruh_core::process_run::Output, String> {
        let target = self.target(None)?;
        if target.computer.is_some() {
            return Err(format!(
                "child processes are not supported on remote computer {}; use the bash tool there",
                target.id
            ));
        }
        let runner = self
            .local
            .process()
            .ok_or("local bash cannot run structured child processes")?;
        // The local target runs in the session's directory, which `:cd` moves.
        let ctx = self.context(&target, session);
        runner.run_process(request, &ctx).await
    }

    async fn spawn_process(
        &self,
        request: bruh_core::process_run::Request,
        pipes: bruh_core::process_run::Pipes,
        session: &ToolCtx,
    ) -> std::result::Result<std::result::Result<bruh_core::process_run::Spawned, i32>, String>
    {
        let target = self.target(None)?;
        if target.computer.is_some() {
            return Err(format!(
                "child processes are not supported on remote computer {}; use the bash tool there",
                target.id
            ));
        }
        let runner = self
            .local
            .process()
            .ok_or("local bash cannot run structured child processes")?;
        let ctx = self.context(&target, session);
        runner.spawn_process(request, pipes, &ctx).await
    }
}

#[async_trait]
impl bruh_core::fs_op::FileSystem for Routed {
    fn uses_local_paths(&self) -> bool {
        self.target(None)
            .is_ok_and(|target| target.computer.is_none())
            && self.local.files().is_some_and(|fs| fs.uses_local_paths())
    }

    async fn run(
        &self,
        request: bruh_core::fs_op::Request,
        session: &ToolCtx,
        files: &bruh_core::fs_op::Files,
    ) -> std::result::Result<bruh_core::fs_op::Response, bruh_core::fs_op::Error> {
        use bruh_core::fs_op::Error;
        let target = self.target(None).map_err(Error::Denied)?;
        if target.computer.is_some() {
            return Err(Error::Denied(format!(
                "filesystem operations from scripts are not supported on remote computer {}; use the {} tool there",
                target.id, self.name
            )));
        }
        let fs = self.local.files().ok_or_else(|| {
            Error::Denied(format!(
                "local {} cannot serve filesystem operations",
                self.name
            ))
        })?;
        let ctx = self.context(&target, session);
        fs.run(request, &ctx, files).await
    }
}


async fn remote_bash(args: Value, ctx: &ToolCtx, computer: Arc<dyn Computer>) -> ToolOut {
    #[derive(serde::Deserialize)]
    struct Args {
        command: String,
        timeout_ms: Option<u64>,
        #[serde(default)]
        background: bool,
        #[serde(default)]
        detach: bool,
        #[serde(default)]
        service: bool,
        #[serde(default)]
        sudo: bool,
    }
    let args: Args = match serde_json::from_value(args) {
        Ok(args) => args,
        Err(e) => return ToolOut::err(format!("bad arguments: {e}")),
    };
    if args.detach {
        return ToolOut::err("detached launch is only supported on the local computer");
    }
    if args.service {
        return ToolOut::err("service launch is only supported on the local computer");
    }
    if args.sudo {
        return ToolOut::err("native sudo authentication is not supported on remote computers");
    }
    let command = args.command.clone();
    let cwd = ctx.cwd.clone();
    let request = ExecRequest {
        command: args.command,
        cwd: ctx.cwd.clone(),
        timeout: Duration::from_millis(args.timeout_ms.unwrap_or(120_000)),
    };
    let work = async move {
        // What the repository looked like before, when the command's git can
        // commit or push: through the same transport, as `describe` asks.
        use bruh_core::tools::commit;
        let ask = |script: String, left: Duration| {
            let computer = computer.clone();
            let cwd = cwd.clone();
            async move {
                let request = ExecRequest {
                    command: script,
                    cwd,
                    timeout: left,
                };
                match computer.exec(request).await {
                    Ok(out) if out.exit_code == 0 && !out.truncated => {
                        Some(String::from_utf8_lossy(&out.output).into_owned())
                    }
                    _ => None,
                }
            }
        };
        let watch = commit::watch(&command, ask).await;
        let done = match computer.exec(request).await {
            Ok(out) => {
                let mut text = String::from_utf8_lossy(&out.output).into_owned();
                let truncated = out.truncated || text.len() > 60_000;
                if text.len() > 60_000 {
                    let mut end = 60_000;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                }
                // The transport brings one interleaved stream: code gets it
                // as stdout. A launcher's nonzero status (SSH reports its
                // supervisor's) is no shell result: a failure for code.
                let mut stdout = text.clone();
                if text.trim().is_empty() {
                    text = "(no output)".into();
                }
                if truncated {
                    text.push_str("\n[output truncated at 60000 bytes]");
                    stdout.push_str("\n[output truncated at 60000 bytes]");
                }
                let done = if out.exit_code != 0 {
                    Done::err(format!("{text}\n(exit {})", out.exit_code))
                } else {
                    Done::ok(text)
                };
                if out.shell_exited || out.exit_code == 0 {
                    done.with_shell_result(out.exit_code, stdout, String::new())
                } else {
                    done
                }
            }
            Err(error) => Done::err(bruh_core::diagnostics::model_error(&error)),
        };
        // Commits it made and pushes it sent, described by the same read-only
        // scripts the local shell runs, through this computer's transport and
        // shell (which expands its own `~`). Cut-off output is no description.
        let git = commit::describe(watch, &command, &done.text, ask).await;
        let done = done.with_commits(git.commits).with_pushes(git.pushes);
        // Tests it ran, read from what came back (only as much as the
        // transport kept).
        match bruh_core::tools::test_report::of_text(&command, &done.text) {
            Some(report) => done.with_tests(vec![report]),
            None => done,
        }
    };
    if args.background {
        ToolOut::deferred(work)
    } else {
        ToolOut::foreground(work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_core::computer::ExecOutput;
    use bruh_core::computer::Local;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    mod commits;
    mod diagnostics;
    mod recovery;
    mod scopes;

    struct Memory(Mutex<BTreeMap<PathBuf, Vec<u8>>>);
    impl Memory {
        fn new() -> Arc<Self> {
            Arc::new(Self(Mutex::new(BTreeMap::new())))
        }
    }
    #[async_trait]
    impl Computer for Memory {
        async fn read(&self, path: &Path) -> Result<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .context("not found")
        }
        async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
            self.0.lock().unwrap().insert(path.into(), bytes.into());
            Ok(())
        }
        async fn create_dir_all(&self, _: &Path) -> Result<()> {
            Ok(())
        }
        async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
            Ok(ExecOutput {
                output: format!("{}: {}", request.cwd.display(), request.command).into_bytes(),
                exit_code: 0,
                shell_exited: true,
                truncated: false,
            })
        }
    }

    /// Connects to one in-memory computer, counting connections.
    struct Fixed {
        computer: Arc<Memory>,
        cwd: PathBuf,
        connects: Arc<AtomicUsize>,
    }
    #[async_trait]
    impl Connector for Fixed {
        async fn connect(&self) -> Result<Connected> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            Ok(Connected {
                computer: self.computer.clone(),
                cwd: self.cwd.clone(),
            })
        }
    }
    fn config(computer: &Arc<Memory>, connects: &Arc<AtomicUsize>) -> ComputerConfig {
        ComputerConfig {
            endpoint: "fixture".into(),
            working_directory: "/remote".into(),
            identity: None,
            connector: Arc::new(Fixed {
                computer: computer.clone(),
                cwd: "/remote".into(),
                connects: connects.clone(),
            }),
        }
    }
    /// Remote targets must ignore the session's directory, so the session
    /// is somewhere no remote path could be.
    async fn run(tool: Arc<dyn Tool>, args: Value) -> Done {
        run_in(tool, args, Path::new("/wrong/controller/directory")).await
    }
    async fn run_in(tool: Arc<dyn Tool>, args: Value, session: &Path) -> Done {
        match tool
            .run(
                args,
                &ToolCtx {
                    cwd: session.into(),
                },
            )
            .await
        {
            ToolOut::Done(done) => done,
            ToolOut::Deferred(work) => work.await,
        }
    }
    fn fixture(local_enabled: bool) -> (tempfile::TempDir, Registry, Arc<Catalog>) {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new();
        let local = bruh_core::mock::tools();
        let catalog = Catalog::new(&local, &registry, dir.path().into(), local_enabled).unwrap();
        (dir, registry, catalog)
    }
    /// Attach the root agent to a fresh in-memory computer named `remote`.
    async fn remote(catalog: &Catalog) -> Arc<Memory> {
        let computer = Memory::new();
        catalog
            .attach(
                &catalog.root(),
                "remote",
                config(&computer, &Arc::default()),
            )
            .await
            .unwrap();
        computer
    }
    struct LocalProbe(Arc<AtomicUsize>);

    #[async_trait]
    impl Tool for LocalProbe {
        async fn run(&self, args: Value, _: &ToolCtx) -> ToolOut {
            assert_eq!(args, json!({}), "the route consumes the computer argument");
            self.0.fetch_add(1, Ordering::SeqCst);
            ToolOut::ok("local")
        }
    }

    #[tokio::test]
    async fn machine_plugin_tool_uses_its_own_attachment_and_never_falls_back() {
        let (dir, registry, catalog) = fixture(true);
        let calls = Arc::new(AtomicUsize::new(0));
        let install = |tools: &Registry, agent, pin| {
            let provider = Arc::new(bruh_core::mock::Mock::new(
                serde_json::from_value(json!({"steps": []})).unwrap(),
            ));
            bruh_core::Agent::new(
                provider,
                tools.clone(),
                ToolCtx {
                    cwd: dir.path().into(),
                },
            )
            .with_plugin_tool_routing(
                "test-machine",
                Some(catalog.local_tool_router(agent, pin)),
                |host| {
                    host.machine_tool(
                        Arc::new(LocalProbe(calls.clone())),
                        ToolDef {
                            name: "local_probe".into(),
                            description: "Return whether the executor ran".into(),
                            parameters: json!({"type":"object"}),
                            asyncness: Default::default(),
                            concurrency: Default::default(),
                        },
                    )
                },
            )
            .unwrap()
        };
        let _root = install(&registry, ROOT_AGENT, None);
        let def = registry
            .specs()
            .into_iter()
            .find(|spec| spec.name == "local_probe")
            .unwrap();
        assert_eq!(def.parameters["properties"]["computer"]["type"], "string");
        assert!(catalog.session()[0].capabilities.contains("local_probe"));
        let tool = registry.get("local_probe").unwrap();
        let output = run(tool.clone(), json!({"computer": "local"})).await;
        assert!(!output.is_error);
        assert_eq!(output.metadata.computer.as_deref(), Some("local"));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _remote = remote(&catalog).await;
        let child = Registry::new();
        let _child = install(
            &child,
            "child",
            Some(("remote", Path::new("/remote/workspace"))),
        );
        for routed in [tool.clone(), child.get("local_probe").unwrap()] {
            let output = run(routed.clone(), json!({})).await;
            assert!(output.is_error && output.text.contains("runs only on the local computer"));
            let output = run(routed, json!({"computer": "local"})).await;
            assert!(output.is_error && output.text.contains("no local fallback"));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no remote call ran locally"
        );

        catalog.detach(&catalog.root()).unwrap();
        assert!(!run(tool, json!({})).await.is_error);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// Indicators reread the catalog when it says so: every move of an
    /// agent's target, and every connection outcome, is announced.
    #[tokio::test]
    async fn attachment_and_connection_changes_are_announced() {
        let (_dir, _registry, catalog) = fixture(true);
        let mut changes = catalog.subscribe();
        let attached = |catalog: &Catalog| {
            catalog
                .session()
                .into_iter()
                .find(|entry| entry.agents.iter().any(|agent| agent == ROOT_AGENT))
                .map(|entry| (entry.id, entry.connected))
        };
        assert_eq!(attached(&catalog), Some(("local".into(), true)));

        remote(&catalog).await;
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(attached(&catalog), Some(("remote".into(), true)));

        catalog.revoke("remote");
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(attached(&catalog), Some(("remote".into(), false)));

        let failing = ComputerConfig {
            connector: Arc::new(Failing),
            ..config(&Memory::new(), &Arc::default())
        };
        assert!(
            catalog
                .attach(&catalog.root(), "other", failing)
                .await
                .is_err()
        );
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(attached(&catalog), Some(("remote".into(), false)));

        catalog.detach(&catalog.root()).unwrap();
        assert!(changes.has_changed().unwrap());
        assert_eq!(attached(&catalog), Some(("local".into(), true)));
    }
    struct Failing;
    #[async_trait]
    impl Connector for Failing {
        async fn connect(&self) -> Result<Connected> {
            bail!("unreachable")
        }
    }

    #[test]
    fn runtime_overrides_are_sandbox_host_only_and_cannot_retarget_frozen_records() {
        use bruh_compute_sandbox::Runtime;
        let base: ConfiguredProvider = serde_json::from_value(json!({"sandbox_host":{
            "endpoint":"unix:///tmp/offline-host.sock", "image":"example.invalid/dev"
        }}))
        .unwrap();
        let selected = base
            .clone()
            .with_create_runtime(Some(Runtime::Firecracker), false)
            .unwrap();
        let ConfiguredProvider::SandboxHost { sandbox_host } = &selected else {
            panic!()
        };
        assert_eq!(sandbox_host.runtime, Runtime::Firecracker);
        assert_eq!(
            selected.clone().with_create_runtime(None, true).unwrap(),
            selected
        );
        assert!(
            base.with_create_runtime(Some(Runtime::Firecracker), true)
                .is_err()
        );
        let mut frozen = selected.clone();
        let ConfiguredProvider::SandboxHost { sandbox_host } = &mut frozen else {
            panic!()
        };
        sandbox_host.reserved = true;
        assert!(
            frozen
                .with_create_runtime(Some(Runtime::Gvisor), false)
                .is_err()
        );
        let docker: ConfiguredProvider =
            serde_json::from_value(json!({"docker":{"context":"offline","image":"image"}}))
                .unwrap();
        assert!(
            docker
                .with_create_runtime(Some(Runtime::Firecracker), false)
                .is_err()
        );
    }

    #[test]
    fn ssh_providers_are_one_computer_and_never_provision() {
        let provider: ConfiguredProvider =
            serde_json::from_value(json!({"ssh":{"host":"laptop","user":"alex","cwd":"/work"}}))
                .unwrap();
        provider.validate("laptop").unwrap();
        assert!(provider.validate("local").is_err());
        let Err(error) = provider.build("laptop") else {
            panic!("an SSH provider builds no sandbox provider")
        };
        assert!(error.to_string().contains("SSH computer"));
        assert!(
            provider
                .clone()
                .with_create_options("laptop", None, None)
                .is_err()
        );
        let docker: ConfiguredProvider =
            serde_json::from_value(json!({"docker":{"context":"offline"}})).unwrap();
        let inventory = inventory(
            &BTreeMap::from([("laptop".into(), provider), ("workstation".into(), docker)]),
            &BTreeMap::new(),
        );
        assert_eq!(inventory.keys().collect::<Vec<_>>(), ["laptop"]);
        assert_eq!(inventory["laptop"].endpoint(), "ssh://alex@laptop:22");
        assert_eq!(inventory["laptop"].working_directory(), "/work");
    }

    #[test]
    fn list_entries_report_the_saved_sandbox_runtime_without_connecting() {
        let sandbox: Sandbox = serde_json::from_value(json!({
            "provider":"vm", "request_id":"00000000-0000-4000-8000-000000000001",
            "sandbox_host":{"endpoint":"unix:///tmp/offline-host.sock", "image":"example.invalid/dev", "runtime":"firecracker", "reserved":true,
                "effective_resources":{"cpu_millis":4000,"memory_bytes":4294967296u64,"pids_limit":4096,
                    "cpu_request_millis":500,"memory_request_bytes":1073741824}}
        })).unwrap();
        let (_dir, _registry, catalog) = fixture(true);
        let inventory = BTreeMap::from([("vm".into(), ComputerSpec::Sandbox(Box::new(sandbox)))]);
        let entries = catalog.list(&catalog.root(), &inventory);
        assert_eq!(entries[0].id, "local");
        assert!(entries[0].attached && entries[0].connected);
        let entry = entries.iter().find(|entry| entry.id == "vm").unwrap();
        assert!(!entry.attached && !entry.connected && !entry.connecting);
        assert_eq!(
            entry.runtime,
            Some(bruh_compute_sandbox::Runtime::Firecracker)
        );
        assert_eq!(
            serde_json::to_value(entry).unwrap()["runtime"],
            "firecracker"
        );
        assert_eq!(entry.effective_resources.unwrap().cpu_request_millis, 500);
        assert_eq!(
            serde_json::to_value(entry).unwrap()["effective_resources"]["memory_bytes"],
            4294967296u64
        );
        assert_eq!(
            catalog.session().len(),
            1,
            "an unattached sandbox is not in use"
        );
    }

    #[tokio::test]
    async fn routed_forks_isolate_local_state_and_attachments() {
        struct Counter {
            /// The agents it was forked for, in order.
            forks: Arc<std::sync::Mutex<Vec<String>>>,
            calls: std::sync::atomic::AtomicUsize,
        }
        #[async_trait]
        impl Tool for Counter {
            fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
                self.forks.lock().unwrap().push(agent.to_string());
                Some(Arc::new(Self {
                    forks: self.forks.clone(),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                }))
            }
            async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
                ToolOut::ok(self.calls.fetch_add(1, Ordering::SeqCst).to_string())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let forks = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let local = Registry::new();
        local
            .register(
                Arc::new(Counter {
                    forks: forks.clone(),
                    calls: std::sync::atomic::AtomicUsize::new(0),
                }),
                ToolDef {
                    name: "browser".into(),
                    description: "fixture".into(),
                    parameters: json!({"type":"object", "properties":{}}),
                    asyncness: Default::default(),
                    concurrency: Default::default(),
                },
            )
            .unwrap();
        let registry = Registry::new();
        let catalog = Catalog::new(&local, &registry, dir.path().into(), true).unwrap();
        let root = registry.get("browser").unwrap();
        assert!(forks.lock().unwrap().is_empty());
        let child = root
            .fork_for_agent("child")
            .expect("routed local tool can fork");
        let nested = child
            .fork_for_agent("nested")
            .expect("forked route still forwards");
        assert_eq!(
            *forks.lock().unwrap(),
            ["child", "nested"],
            "names are passed on"
        );
        assert_eq!(run(root.clone(), json!({})).await.text, "0");
        let done = run(child.clone(), json!({"computer":"local"})).await;
        assert_eq!(done.text, "0");
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
        assert_eq!(run(nested, json!({})).await.text, "0");
        assert_eq!(run(child.clone(), json!({})).await.text, "1");
        // Attaching the root moves neither the child nor its executor.
        remote(&catalog).await;
        assert_eq!(forks.lock().unwrap().len(), 2);
        let refused = run(root.clone(), json!({})).await;
        assert!(
            refused.is_error && refused.text.contains("runs only on the local computer"),
            "{}",
            refused.text
        );
        assert_eq!(run(child.clone(), json!({})).await.text, "2");
        let refused = run(child.clone(), json!({"computer":"remote"})).await;
        assert!(
            refused.is_error && refused.text.contains("compute.attach"),
            "{}",
            refused.text
        );
        catalog.set_local_enabled(false);
        let revoked = run(child, json!({})).await;
        assert!(
            revoked.is_error && revoked.text.contains("disabled"),
            "{}",
            revoked.text
        );
        // Every routed tool forks, so each agent has its own attachment.
        let (_dir, plain, _catalog) = fixture(true);
        assert!(plain.get("read").unwrap().fork_for_agent("child").is_some());
    }

    #[tokio::test]
    async fn only_a_local_bash_is_detached() {
        use bruh_core::tool::Effect;
        let (_dir, _registry, catalog) = fixture(true);
        let routed = |agent| Routed {
            name: "bash".into(),
            local: Arc::new(bruh_core::tools::Bash::default()),
            inner: catalog.inner.clone(),
            agent,
            scope: None,
            local_only: false,
        };
        assert_eq!(routed(catalog.root()).effect(), Effect::Detached);
        let _remote = remote(&catalog).await;
        assert_eq!(routed(catalog.root()).effect(), Effect::Effectful);
    }

    #[test]
    fn a_routed_tool_keeps_the_effect_of_its_local_tool() {
        let (_dir, _registry, catalog) = fixture(true);
        let routed = |local: Arc<dyn Tool>| Routed {
            name: "tool".into(),
            local,
            inner: catalog.inner.clone(),
            agent: catalog.root(),
            scope: None,
            local_only: false,
        };
        assert_eq!(
            routed(Arc::new(bruh_core::tools::Read::default())).effect(),
            bruh_core::tool::Effect::ReadOnly
        );
        assert_eq!(
            routed(Arc::new(bruh_core::tools::Write::default())).effect(),
            bruh_core::tool::Effect::Idempotent
        );
        assert_eq!(
            routed(Arc::new(bruh_core::tools::Edit::default())).effect(),
            bruh_core::tool::Effect::Effectful
        );
    }

    #[test]
    fn a_routed_renderer_sees_the_text_its_tool_wrote() {
        let (_dir, _registry, catalog) = fixture(true);
        let routed = Routed {
            name: "bash".into(),
            local: Arc::new(bruh_core::tools::Bash::default()),
            inner: catalog.inner.clone(),
            agent: catalog.root(),
            scope: None,
            local_only: false,
        };
        let args = serde_json::json!({ "command": "rg -n foo src", "computer": "local" });
        let done = tagged(Done::err("src/a.rs:1:foo\n(exit 2)"), "local");
        let Some(bruh_core::tool::ToolPresentation::Command(shown)) =
            routed.renderer().unwrap().render(&args, &done)
        else {
            panic!("bash is presented through its route");
        };
        assert_eq!((shown.output_lines, shown.exit), (1, Some(2)));
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
        assert_eq!(done.text, "src/a.rs:1:foo\n(exit 2)");
        let mut raw = tagged(Done::ok("[computer: local]\nactual file\n"), "remote");
        raw.output_kind = bruh_core::tool::OutputKind::RawText;
        let Some(bruh_core::tool::ToolPresentation::Command(shown)) =
            routed.renderer().unwrap().render(&args, &raw)
        else {
            panic!("renderer accepts the unchanged result");
        };
        assert_eq!(shown.output_lines, 2);
        assert_eq!(raw.text, "[computer: local]\nactual file\n");
    }

    #[tokio::test]
    async fn raw_read_prefix_is_data_on_both_targets() {
        let (dir, registry, catalog) = fixture(true);
        let worker = registry
            .get("read")
            .unwrap()
            .fork_for_agent("worker")
            .unwrap();
        let remote = Memory::new();
        catalog
            .attach(
                &catalog.agent("worker"),
                "remote",
                config(&remote, &Arc::default()),
            )
            .await
            .unwrap();
        let literal = b"[computer: local]\nactual file\n";
        std::fs::write(dir.path().join("literal.txt"), literal).unwrap();
        remote
            .write(Path::new("/remote/literal.txt"), literal)
            .await
            .unwrap();
        for (tool, computer) in [(registry.get("read").unwrap(), "local"), (worker, "remote")] {
            let done = run_in(
                tool,
                json!({"computer": computer, "path": "literal.txt"}),
                dir.path(),
            )
            .await;
            assert_eq!(done.text.as_bytes(), literal);
            assert_eq!(done.output_kind, bruh_core::tool::OutputKind::RawText);
            assert_eq!(done.metadata.computer.as_deref(), Some(computer));
            assert!(done.metadata.read.is_some());
        }
    }

    #[tokio::test]
    async fn file_semantics_route_to_remote_not_local() {
        let (dir, registry, catalog) = fixture(true);
        let remote = remote(&catalog).await;
        let write = run(
            registry.get("write").unwrap(),
            json!({"path":"nested/a.txt","content":"hello world\n"}),
        )
        .await;
        assert!(!write.is_error, "{}", write.text);
        assert_eq!(write.metadata.computer.as_deref(), Some("remote"));
        assert!(!dir.path().join("nested/a.txt").exists());
        let edit = run(registry.get("edit").unwrap(), json!({"path":"nested/a.txt","edits":[{"old":"hello","new":"hi"},{"old":"world","new":"remote"}]})).await;
        assert!(!edit.is_error, "{}", edit.text);
        assert_eq!(
            remote
                .read(Path::new("/remote/nested/a.txt"))
                .await
                .unwrap(),
            b"hi remote\n"
        );
        let refused = run(registry.get("edit").unwrap(), json!({"path":"nested/a.txt","edits":[{"old":"hi","new":"oops"},{"old":"missing","new":"x"}]})).await;
        assert!(refused.is_error);
        let read = run(
            registry.get("read").unwrap(),
            json!({"path":"nested/a.txt"}),
        )
        .await;
        assert_eq!(read.text, "hi remote\n");
        assert_eq!(read.metadata.computer.as_deref(), Some("remote"));
        remote
            .write(Path::new("/remote/image"), b"\x89PNG\r\n\x1a\nbytes")
            .await
            .unwrap();
        let image = run(registry.get("read").unwrap(), json!({"path":"image"})).await;
        assert_eq!(image.images.len(), 1);
    }

    #[tokio::test]
    async fn an_attached_agent_runs_everything_there_and_never_elsewhere() {
        let (dir, registry, catalog) = fixture(true);
        remote(&catalog).await;
        let write = registry.get("write").unwrap();
        for computer in [json!("local"), json!("missing"), json!(true)] {
            let refused = run_in(
                write.clone(),
                json!({"computer":computer,"path":"a","content":"x"}),
                dir.path(),
            )
            .await;
            assert!(refused.is_error, "{computer}");
        }
        assert!(!dir.path().join("a").exists(), "nothing ran locally");
        for args in [
            json!({"path":"a","content":"x"}),
            json!({"computer":"remote","path":"a","content":"x"}),
        ] {
            let done = run_in(write.clone(), args, dir.path()).await;
            assert!(!done.is_error, "{}", done.text);
            assert_eq!(done.metadata.computer.as_deref(), Some("remote"));
        }
        assert!(!dir.path().join("a").exists());
        catalog.detach(&catalog.root()).unwrap();
        let done = run_in(write, json!({"path":"a","content":"x"}), dir.path()).await;
        assert!(!done.is_error, "{}", done.text);
        assert!(dir.path().join("a").exists());
    }

    #[tokio::test]
    async fn revocation_refuses_attached_agents_instead_of_falling_back() {
        let (dir, registry, catalog) = fixture(true);
        let old = registry.get("write").unwrap();
        remote(&catalog).await;
        catalog.revoke("remote");
        assert!(!catalog.is_connected("remote"));
        for tool in [old.clone(), registry.get("write").unwrap()] {
            let done = run_in(tool, json!({"path":"escaped","content":"no"}), dir.path()).await;
            assert!(
                done.is_error && done.text.contains("was disconnected"),
                "{}",
                done.text
            );
        }
        assert!(!dir.path().join("escaped").exists());
        let session = catalog.session();
        let entry = session.iter().find(|entry| entry.id == "remote").unwrap();
        assert!(!entry.connected && entry.agents == ["root"]);
        // Attaching again restores it; detaching returns to local.
        remote(&catalog).await;
        assert!(
            !run(old.clone(), json!({"path":"x","content":"yes"}))
                .await
                .is_error
        );
        catalog.detach(&catalog.root()).unwrap();
        catalog.set_local_enabled(false);
        let done = run_in(old.clone(), json!({"path":"x","content":"no"}), dir.path()).await;
        assert!(
            done.is_error && done.text.contains("disabled"),
            "{}",
            done.text
        );
        catalog.set_local_enabled(true);
        assert!(
            !run_in(old, json!({"path":"x","content":"yes"}), dir.path())
                .await
                .is_error
        );
        assert!(registry.get("sleep").is_some());
    }

    #[tokio::test]
    async fn agents_attach_independently_and_share_one_connection() {
        let (dir, registry, catalog) = fixture(true);
        let computer = Memory::new();
        let connects = Arc::new(AtomicUsize::new(0));
        let first = registry
            .get("bash")
            .unwrap()
            .fork_for_agent("first")
            .unwrap();
        let second = registry
            .get("bash")
            .unwrap()
            .fork_for_agent("second")
            .unwrap();
        catalog
            .attach(&catalog.agent("first"), "box", config(&computer, &connects))
            .await
            .unwrap();
        let done = run_in(first.clone(), json!({"command":"pwd"}), dir.path()).await;
        assert_eq!(done.text, "/remote: pwd");
        // The second agent and the root are untouched by the first's attachment.
        let done = run_in(second.clone(), json!({"command":"pwd"}), dir.path()).await;
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
        let done = run_in(
            registry.get("bash").unwrap(),
            json!({"command":"pwd"}),
            dir.path(),
        )
        .await;
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
        catalog
            .attach(
                &catalog.agent("second"),
                "box",
                config(&computer, &connects),
            )
            .await
            .unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 1, "one shared connection");
        let session = catalog.session();
        let entry = session.iter().find(|entry| entry.id == "box").unwrap();
        assert!(entry.connected);
        assert_eq!(entry.agents, ["first", "second"]);
        assert_eq!(session[0].agents, ["root"]);
        catalog.detach(&catalog.agent("first")).unwrap();
        assert_eq!(
            run(second.clone(), json!({"command":"pwd"})).await.text,
            "/remote: pwd"
        );
        assert!(catalog.is_connected("box"));
        // The connection closes with its last agent.
        drop(second);
        assert!(!catalog.is_connected("box"));
        let entries = catalog.list(&catalog.agent("first"), &BTreeMap::new());
        assert!(entries.iter().all(|entry| entry.id != "box"));
        assert!(entries[0].attached);
    }

    #[tokio::test]
    async fn the_local_computer_runs_in_the_sessions_directory_wherever_it_moved() {
        let (dir, registry, _catalog) = fixture(true);
        let moved = dir.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        let done = run_in(
            registry.get("bash").unwrap(),
            json!({"command":"pwd"}),
            &moved,
        )
        .await;
        assert_eq!(done.text.trim(), moved.display().to_string());
    }
    #[tokio::test]
    async fn accepted_work_remains_bound_after_revocation() {
        for background in [false, true] {
            let (_dir, registry, catalog) = fixture(false);
            remote(&catalog).await;
            let out = registry
                .get("bash")
                .unwrap()
                .run(
                    json!({"command":"hello","background":background}),
                    &ToolCtx {
                        cwd: "/local".into(),
                    },
                )
                .await;
            let ToolOut::Deferred(work) = out else {
                panic!("remote execution must be owned before observation")
            };
            catalog.revoke("remote");
            let done = work.await;
            assert_eq!(done.text, "/remote: hello");
            assert_eq!(done.metadata.computer.as_deref(), Some("remote"));
        }
    }
    #[tokio::test]
    async fn child_processes_follow_bash_routing_and_never_fall_back_to_local() {
        let request = || bruh_core::process_run::Request {
            file: "/bin/sh".into(),
            args: vec!["-c".into(), "pwd".into()],
            cwd: None,
            env: None,
            input: None,
            timeout: None,
            kill_signal: 15,
            max_buffer: 1024,
        };
        let (dir, registry, catalog) = fixture(true);
        let moved = dir.path().join("moved");
        std::fs::create_dir(&moved).unwrap();
        let bash = registry.get("bash").unwrap();
        let ctx = ToolCtx { cwd: moved.clone() };
        let output = bash
            .process()
            .unwrap()
            .run_process(request(), &ctx)
            .await
            .unwrap();
        assert_eq!(output.stdout, format!("{}\n", moved.display()).as_bytes());

        // Attached remotely: refused, not run locally with merged output.
        remote(&catalog).await;
        let error = bash
            .process()
            .unwrap()
            .run_process(request(), &ctx)
            .await
            .unwrap_err();
        assert!(error.contains("remote computer remote"), "{error}");
        // Only bash offers the capability.
        assert!(registry.get("read").unwrap().process().is_none());
    }
    #[tokio::test]
    async fn local_foreground_work_is_tagged_without_running_inline() {
        let (dir, registry, _catalog) = fixture(true);
        let out = registry
            .get("bash")
            .unwrap()
            .run(
                json!({"command":"printf local"}),
                &ToolCtx {
                    cwd: dir.path().into(),
                },
            )
            .await;
        let ToolOut::Deferred(work) = out else {
            panic!("local execution must be owned before observation")
        };
        let done = work.await;
        assert_eq!(done.text, "local");
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
    }
    #[tokio::test]
    async fn local_only_tools_refuse_while_a_remote_computer_is_attached() {
        let local = bruh_core::mock::tools();
        let mut def = bruh_core::tools::Read::default().definition();
        def.name = "browser".into();
        local
            .register(Arc::new(bruh_core::tools::Read::default()), def)
            .unwrap();
        let registry = Registry::new();
        let catalog = Catalog::new(&local, &registry, "/local".into(), true).unwrap();
        remote(&catalog).await;
        for args in [
            json!({"path":"secret"}),
            json!({"computer":"remote","path":"secret"}),
        ] {
            let done = run(registry.get("browser").unwrap(), args).await;
            assert!(
                done.is_error && done.text.contains("no local fallback"),
                "{}",
                done.text
            );
        }
    }
    #[tokio::test]
    async fn allowlist_survives_attachment_and_sudo_is_refused_remotely() {
        let (_dir, registry, catalog) = fixture(true);
        registry.retain(&["bash".into()]);
        remote(&catalog).await;
        assert!(registry.get("write").is_none());
        assert!(
            run(
                registry.get("bash").unwrap(),
                json!({"computer":"remote","command":"true","sudo":true})
            )
            .await
            .is_error
        );
    }
    #[tokio::test]
    async fn detached_spawn_is_refused_remotely() {
        let (_dir, registry, catalog) = fixture(true);
        remote(&catalog).await;
        let done = run(
            registry.get("bash").unwrap(),
            json!({"command":"true","detach":true}),
        )
        .await;
        assert!(done.is_error && done.text.contains("only supported on the local computer"));
    }

    #[tokio::test]
    async fn local_computer_preserves_exit_code_and_caps_output() {
        let out = Local
            .exec(ExecRequest {
                command: "printf hi; exit 7".into(),
                cwd: "/tmp".into(),
                timeout: Duration::from_secs(5),
            })
            .await
            .unwrap();
        assert_eq!(out.exit_code, 7);
        assert_eq!(out.output, b"hi");
    }
    #[tokio::test]
    async fn a_failed_connection_leaves_the_agent_where_it_was() {
        struct Refused;
        #[async_trait]
        impl Connector for Refused {
            async fn connect(&self) -> Result<Connected> {
                bail!("fixture connection refused")
            }
        }
        let (dir, registry, catalog) = fixture(true);
        let failing = ComputerConfig {
            endpoint: "test transport".into(),
            working_directory: "fixture cwd".into(),
            identity: None,
            connector: Arc::new(Refused),
        };
        assert!(
            catalog
                .attach(&catalog.root(), "failed", failing)
                .await
                .is_err()
        );
        let spec =
            ComputerSpec::Ssh(ssh::SshConfig::destination("fixture@offline.invalid").unwrap());
        let entries = catalog.list(&catalog.root(), &BTreeMap::from([("failed".into(), spec)]));
        let failed = entries.iter().find(|entry| entry.id == "failed").unwrap();
        assert!(!failed.attached && !failed.connected);
        assert!(
            failed
                .error
                .as_ref()
                .unwrap()
                .contains("connection refused")
        );
        assert!(entries[0].attached);
        let done = run_in(
            registry.get("bash").unwrap(),
            json!({"command":"pwd"}),
            dir.path(),
        )
        .await;
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
        let computer = Memory::new();
        catalog
            .attach(
                &catalog.root(),
                "failed",
                config(&computer, &Arc::default()),
            )
            .await
            .unwrap();
        let done = run(registry.get("bash").unwrap(), json!({"command":"hello"})).await;
        assert_eq!(done.text, "/remote: hello");
        assert_eq!(done.metadata.computer.as_deref(), Some("failed"));
        assert!(
            catalog
                .list(&catalog.root(), &BTreeMap::new())
                .iter()
                .all(|entry| entry.error.is_none())
        );
    }

    #[tokio::test]
    async fn definitions_are_stable_across_inventory_and_attachment_changes() {
        let (_dir, registry, catalog) = fixture(false);
        let snapshot = || {
            registry
                .specs()
                .into_iter()
                .map(|s| (s.name, s.description, s.parameters))
                .collect::<Vec<_>>()
        };
        let original = snapshot();
        catalog.set_local_enabled(true);
        assert_eq!(original, snapshot());
        remote(&catalog).await;
        assert_eq!(original, snapshot());
        catalog.revoke("remote");
        assert_eq!(original, snapshot());
        catalog.detach(&catalog.root()).unwrap();
        assert_eq!(original, snapshot());
        assert!(
            original
                .iter()
                .filter(|(name, _, _)| name != "sleep")
                .all(|(_, _, params)| params["properties"]["computer"].get("enum").is_none())
        );
    }
    fn ssh_provider(cwd: Option<&str>) -> (ConfiguredProvider, ComputerSpec) {
        let mut ssh = ssh::SshConfig::destination("fixture@offline.invalid").unwrap();
        ssh.cwd = cwd.map(Into::into);
        (
            ConfiguredProvider::Ssh { ssh: ssh.clone() },
            ComputerSpec::Ssh(ssh),
        )
    }

    #[tokio::test]
    async fn provider_changes_revoke_changed_and_removed_ssh_computers_only() {
        let (dir, registry, catalog) = fixture(true);
        let (provider, spec) = ssh_provider(None);
        let providers = BTreeMap::from([("remote".into(), provider)]);
        catalog.set_providers(&providers);
        let config = ComputerConfig {
            identity: Some(spec),
            ..config(&Memory::new(), &Arc::default())
        };
        catalog
            .attach(&catalog.root(), "remote", config)
            .await
            .unwrap();
        let write = registry.get("write").unwrap();
        catalog.set_providers(&providers);
        assert!(
            !run(
                write.clone(),
                json!({"path":"x","content":"unchanged stays"})
            )
            .await
            .is_error
        );
        let (changed, _) = ssh_provider(Some("/changed"));
        catalog.set_providers(&BTreeMap::from([("remote".into(), changed)]));
        let done = run_in(
            write.clone(),
            json!({"path":"x","content":"stale"}),
            dir.path(),
        )
        .await;
        assert!(
            done.is_error && done.text.contains("was disconnected"),
            "{}",
            done.text
        );
        assert!(!dir.path().join("x").exists());
        catalog.set_providers(&BTreeMap::new());
        assert!(!catalog.is_connected("remote"));
    }

    #[tokio::test]
    async fn revocation_cancels_pending_connections() {
        struct Waiting(Arc<AtomicBool>);
        struct Running(Arc<AtomicBool>);
        impl Drop for Running {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        #[async_trait]
        impl Connector for Waiting {
            async fn connect(&self) -> Result<Connected> {
                self.0.store(true, Ordering::Release);
                let _running = Running(self.0.clone());
                std::future::pending().await
            }
        }
        let (_dir, registry, catalog) = fixture(true);
        let (provider, spec) = ssh_provider(None);
        catalog.set_providers(&BTreeMap::from([("remote".into(), provider)]));
        let running = Arc::new(AtomicBool::new(false));
        let task = {
            let catalog = catalog.clone();
            let config = ComputerConfig {
                endpoint: spec.endpoint(),
                working_directory: spec.working_directory(),
                identity: Some(spec),
                connector: Arc::new(Waiting(running.clone())),
            };
            tokio::spawn(async move { catalog.attach(&catalog.root(), "remote", config).await })
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while !running.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            catalog
                .session()
                .iter()
                .any(|entry| entry.id == "remote" && entry.connecting)
        );
        catalog.set_providers(&BTreeMap::new());
        assert!(
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        assert!(!running.load(Ordering::Acquire));
        assert!(catalog.session().iter().all(|entry| entry.id != "remote"));
        let done = run(registry.get("bash").unwrap(), json!({"command":"true"})).await;
        assert_eq!(done.metadata.computer.as_deref(), Some("local"));
    }
}
