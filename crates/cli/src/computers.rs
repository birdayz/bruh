use anyhow::Result;
use bruh_tui::computers::{Control, Entry};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

/// The Computers panel: what this session uses. It disconnects; agents attach.
pub struct Management {
    pub catalog: Arc<bruh_computers::Catalog>,
}
impl Control for Management {
    fn entries(&self) -> Vec<Entry> {
        self.catalog
            .session()
            .into_iter()
            .map(|entry| Entry {
                id: entry.id,
                endpoint: entry.endpoint,
                cwd: entry.cwd,
                active: entry.connected,
                connecting: entry.connecting,
                capabilities: entry.capabilities,
                agents: entry.agents,
                error: entry.error,
            })
            .collect()
    }
    fn subscribe(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.catalog.subscribe())
    }
    fn set_local_cwd(&self, cwd: &std::path::Path) {
        self.catalog.set_local_cwd(cwd);
    }
    fn set_active(
        &self,
        id: String,
        active: bool,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send>> {
        let catalog = self.catalog.clone();
        Box::pin(async move {
            if id == "local" {
                catalog.set_local_enabled(active);
                return Ok(());
            }
            anyhow::ensure!(
                !active,
                "agents attach computers with compute.attach; this panel only disconnects them"
            );
            catalog.revoke(&id);
            Ok(())
        })
    }
}

/// Where a daemon conversation's agents run, for its watchers' indicators
/// (`docs/specs/computers.md#indicator`).
pub struct Execution {
    catalog: Arc<bruh_computers::Catalog>,
}
impl Execution {
    pub fn of(
        catalog: Option<Arc<bruh_computers::Catalog>>,
    ) -> Option<Arc<dyn bruh_web::Computers>> {
        catalog.map(|catalog| Arc::new(Self { catalog }) as Arc<dyn bruh_web::Computers>)
    }
}
impl Execution {
    /// The computers panel's control over the catalog behind `computers`,
    /// when it is this process's (an embedded host's, RFC 0037).
    pub(crate) fn management(computers: &dyn bruh_web::Computers) -> Option<Management> {
        let execution = computers.host()?.downcast_ref::<Execution>()?;
        Some(Management {
            catalog: execution.catalog.clone(),
        })
    }
}
impl bruh_web::Computers for Execution {
    fn host(&self) -> Option<&(dyn std::any::Any + Send + Sync)> {
        Some(self)
    }
    fn targets(
        &self,
    ) -> std::collections::HashMap<String, bruh_web::proto::bruh::web::v1::ExecutionTarget> {
        use bruh_web::proto::bruh::web::v1::{ExecutionTarget, execution_target::Connection};
        let mut targets = std::collections::HashMap::new();
        for entry in self.catalog.session() {
            if entry.id == "local" {
                continue;
            }
            // Connecting means there is no live connection yet to serve calls.
            let connection = if entry.connecting {
                Connection::CONNECTION_CONNECTING
            } else if entry.connected {
                Connection::CONNECTION_CONNECTED
            } else {
                Connection::CONNECTION_DISCONNECTED
            };
            for agent in entry.agents {
                targets.insert(
                    agent,
                    ExecutionTarget {
                        computer: entry.id.clone(),
                        endpoint: entry.endpoint.clone(),
                        cwd: entry.cwd.clone(),
                        connection: connection.into(),
                        error: entry.error.clone().unwrap_or_default(),
                        ..Default::default()
                    },
                );
            }
        }
        targets
    }
    fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.catalog.subscribe()
    }
}

/// Applies SSH provider changes: one owned consumer of the existing config
/// hub, not another filesystem watcher.
pub struct Runtime {
    #[cfg(test)]
    config_runtime: Option<bruh_config::runtime::Runtime<bruh_config::Config>>,
    stop: tokio::sync::oneshot::Sender<()>,
    ready: Option<tokio::sync::oneshot::Receiver<()>>,
    worker: tokio::task::JoinHandle<()>,
}
type Providers = std::collections::BTreeMap<String, bruh_computers::ConfiguredProvider>;
impl Runtime {
    #[cfg(test)]
    pub fn start(
        catalog: Arc<bruh_computers::Catalog>,
        config: bruh_config::ConfigHandle<bruh_config::Config>,
    ) -> Self {
        let mut owner = bruh_config::runtime::Runtime::new(
            (*config.current().value).clone(),
            ["computer_providers"],
        );
        let section = owner
            .reconciled(
                "computer_providers",
                |config| config.computer_providers.clone(),
                bruh_config::runtime::Retirement::Revoke,
            )
            .unwrap();
        owner.attach(config).unwrap();
        let mut runtime = Self::start_section(catalog, section);
        runtime.config_runtime = Some(owner);
        runtime
    }
    pub fn start_section(
        catalog: Arc<bruh_computers::Catalog>,
        providers: bruh_config::runtime::Section<Providers>,
    ) -> Self {
        assert_eq!(
            providers.retirement(),
            bruh_config::runtime::Retirement::Revoke,
            "a removed SSH provider must revoke its computer"
        );
        let (stop, mut stopping) = tokio::sync::oneshot::channel();
        let (ready_tx, ready) = tokio::sync::oneshot::channel();
        let mut updates = providers.subscribe();
        let worker = tokio::spawn(async move {
            let mut ready = Some(ready_tx);
            loop {
                let desired = updates.borrow_and_update().value.clone();
                catalog.set_providers(&desired);
                if let Some(ready) = ready.take() {
                    let _ = ready.send(());
                }
                tokio::select! {
                    _ = &mut stopping => break,
                    changed = updates.changed() => if changed.is_err() { break },
                }
            }
            catalog.close();
        });
        Self {
            #[cfg(test)]
            config_runtime: None,
            stop,
            ready: Some(ready),
            worker,
        }
    }
    pub async fn settle(&mut self) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.await;
        }
    }
    pub async fn close(self) {
        let _ = self.stop.send(());
        let _ = self.worker.await;
        #[cfg(test)]
        if let Some(runtime) = self.config_runtime {
            runtime.close().await;
        }
    }
}

/// Controller-owned intent survives cancellation, lost replies and config-save
/// uncertainty. The host remains authoritative for operation disposition/state.
#[derive(Clone, Default, serde::Serialize)]
struct ComputeJournal {
    creations: std::collections::BTreeMap<String, CreationIntent>,
    operations: std::collections::BTreeMap<String, OperationIntent>,
    /// Entries this build cannot read, such as RFC 0025 `runsc` intents. They
    /// are ignored, so they never block another provider, and written back
    /// verbatim unless a readable entry replaces them.
    #[serde(skip)]
    unreadable: RawJournal,
}
/// The journal file's shape, entry by entry.
#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJournal {
    #[serde(default)]
    creations: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    operations: std::collections::BTreeMap<String, serde_json::Value>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreationIntent {
    provider: String,
    request_id: String,
    requested: bruh_computers::ConfiguredProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared: Option<bruh_computers::ConfiguredProvider>,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct OperationIntent {
    provider: String,
    definition: bruh_computers::ConfiguredProvider,
    action: String,
    target: String,
    expected_revision: u64,
}
fn journal_path(config: &std::path::Path) -> PathBuf {
    let mut path = config.as_os_str().to_os_string();
    path.push(".compute-operations.json");
    path.into()
}
fn load_journal(config: &std::path::Path) -> Result<ComputeJournal> {
    use anyhow::Context;
    let path = journal_path(config);
    let raw: RawJournal = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("unreadable compute journal {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => RawJournal::default(),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let mut journal = ComputeJournal::default();
    for (key, value) in raw.creations {
        let mut cleaned = value.clone();
        if let Some(map) = cleaned.as_object_mut() {
            // RFC 0025 phase operation IDs; read and dropped.
            map.remove("prepare_operation_id");
            map.remove("create_operation_id");
        }
        match serde_json::from_value(cleaned) {
            Ok(intent) => {
                journal.creations.insert(key, intent);
            }
            Err(_) => {
                journal.unreadable.creations.insert(key, value);
            }
        }
    }
    for (key, value) in raw.operations {
        match serde_json::from_value(value.clone()) {
            Ok(intent) => {
                journal.operations.insert(key, intent);
            }
            Err(_) => {
                journal.unreadable.operations.insert(key, value);
            }
        }
    }
    Ok(journal)
}
fn journal_bytes(journal: &ComputeJournal) -> Result<Vec<u8>> {
    let mut raw: RawJournal = serde_json::from_value(serde_json::to_value(journal)?)?;
    for (key, value) in &journal.unreadable.creations {
        raw.creations
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    for (key, value) in &journal.unreadable.operations {
        raw.operations
            .entry(key.clone())
            .or_insert_with(|| value.clone());
    }
    Ok(serde_json::to_vec_pretty(&raw)?)
}
fn save_journal(config: &std::path::Path, journal: &ComputeJournal) -> Result<()> {
    use std::io::Write;
    let path = journal_path(config);
    let parent = path.parent().unwrap_or(std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(&journal_bytes(journal)?)?;
    file.as_file().sync_all()?;
    file.persist(&path)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Keep the lifecycle lock alive even when a canceled caller detaches a queued
/// blocking writer. Its rename must settle before another lifecycle action reads.
async fn lifecycle_writer<T: Send + 'static>(
    lease: &Arc<std::fs::File>,
    write: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let lease = lease.clone();
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        write()
    })
    .await?
}

/// Stable model-facing control plane. Inventory is result data, never schema.
pub struct ComputeTool {
    pub catalog: Arc<bruh_computers::Catalog>,
    pub path: PathBuf,
    pub mounts: access::Mounts,
    pub ports: access::Ports,
}
impl ComputeTool {
    pub fn register(self: &Arc<Self>, registry: &bruh_core::Registry) -> Result<()> {
        script::register(registry, self)
    }

    pub fn definition(&self) -> bruh_core::tool::ToolDef {
        use bruh_core::tool::{Async, Concurrency, ToolDef};
        ToolDef {
            name: "compute".into(),
            description: "Manage computers without moving bruh or its credentials into them. list: inventory, this agent's attachment, session connections, cwd and capabilities. providers: configured provisioning templates and optional capabilities. snapshot: capture managed sandbox state under a new snapshot name; requires provider/storage support, close mounts/forwards first (sandbox_host need not: it captures the running filesystem live, including disk-backed nested Docker data but not memory or nested processes). Docker captures disk only; Substrate captures memory/rootfs/durable directories through suspend/tag/resume. Files containing secrets are retained. Providers advertise snapshot_connected: when supported, an idle computer stays active through capture. Substrate refuses active operations without cancelling them. Legacy Substrate images require every agent to detach. Uncertain failures may leave the source suspended or its checkpoint gate closed. list_snapshots: discover immutable snapshot IDs for a provider. delete_snapshot: delete an owned snapshot ID, refusing saved sandbox references; no global prune. provider_add: check and save a Substrate provider with substrate config, or a Docker provider using host (SSH alias or user@host) or an existing context; optional image, privileged and dind. DinD requires explicit privileged:true and a matching image; it runs a private nested Docker daemon, never mounts the host socket, and substantially weakens host isolation. Only enable for trusted workloads. Returns blockers for host tools to resolve; never silently trusts host keys, authorizes keys, installs software, or provisions a sandbox. provider_check: diagnose a saved provider. provider_remove: remove its template only, refusing saved sandbox references; contexts, keys and remote resources are retained. create: provision/recover a named sandbox using a provider, optionally from an immutable snapshot ID; saves its identity before provisioning and attaches nothing. cpu_millis (1000 = one CPU) and memory_bytes override new-computer burst caps; omitted values keep provider defaults. sandbox_host Firecracker-only disk_bytes sets virtual disk capacity (at least 1 GiB, multiple of 4096 bytes, at most i64::MAX), requiring advertised disk_size; omit for host defaults or snapshot inheritance. Warm clones retain exact disk capacity; filesystem clones may grow, never shrink. sandbox_host-only cpu_request_millis and memory_request_bytes choose admission baselines no greater than caps, requiring advertised resource_requests. Omitted baselines default to caps, or inherit a warm snapshot. CPU requests set relative share under contention; idle capacity permits burst. Memory is allocated on demand; requests are not guaranteed resident RAM or unlimited capacity. sandbox_host runtime may be gvisor (lightweight, fast default) or firecracker (real-kernel microVM for Kubernetes, kernel features and heavier builds). Choose only an offered runtime; no fallback. Runtime is frozen; upgrade via a new Firecracker clone of a gVisor snapshot, never downgrade a Firecracker snapshot. Retries cannot resize saved computers. Substrate resolves sizes through immutable templates; memory-snapshot clones must keep the captured size. filesystem optionally selects storage for create/provider_add; Docker snapshots need type image. Snapshot clones get independent writable state, not shared writable storage. Existing workspaces are never converted. inspect: actual sandbox state. attach: run all of this agent's machine tools on a saved computer (SSH provider or sandbox), with no local fallback; detach: return this agent to local. Both are per agent and session, never implicit provisioning/deletion. forward_port/unforward_port: session-owned controller-loopback TCP access to a sandbox port; remote_port required, local_port optional (0 chooses a free port). Close mounts and forwards before delete; both are cleaned up on session exit. Substrate does not yet support mounts or port forwards. mount/unmount: manage an SSHFS view of a managed Docker, sandbox_host or gce sandbox workspace on the controller (sandbox_host and gce need the image's sftp-server); mountpoint is a controller path, read_only defaults true. Mount survives detach; unmount before delete. Requires controller SSHFS/FUSE, never installs packages or exposes ports. delete: permanently remove a managed sandbox, kill its work, and reclaim owned workspace storage; host bind directories are never deleted. Paths in normal tools belong to their selected computer. sandbox_host uses its configured bruh-sandbox-hostd host and independent Btrfs root filesystems, not Docker storage overrides. provider_add accepts sandbox_host configuration, mutually exclusive with Docker/Substrate options; its endpoint may be ssh://, and docker:true runs a Docker engine inside the selected sandbox runtime (needs network full). pause retains RAM; start explicitly thaws or cold-starts without activating tools; suspend_filesystem is a cold stop, not process continuation. This compute surface exposes only filesystem suspension; the direct bruh sandbox CLI also supports advertised Firecracker memory suspension. Lifecycle mutations require expected_revision from inspect/inspect_snapshot and durably journal an operation_id before submission; retries resubmit the exact original action, target, expected_revision and operation_id for host-side identity validation. Failed or timed-out submissions retain that intent and ID, never imply rollback, and are not converted to success through an ID-only lookup. action operation is a read-only historical lookup, not mutation validation (creation request IDs instead inspect the sandbox's current state). archive, evict and hydrate target an immutable checkpoint ID and require separately advertised capabilities; no implicit hydration or startup. inspect_snapshot reports checkpoint residency/revision independently of its source. GCE (provider_add with gce): one VM per sandbox on a shared network that create makes when absent (never changed or deleted); create accepts cpu_millis (whole vCPUs), memory_bytes (multiple of 256 MiB), disk_bytes and spot. snapshot captures an instant snapshot in seconds while the VM keeps running (snapshot_connected, crash-consistent) and promotes it to a standard snapshot in the background; create from a snapshot ID clones from the instant snapshot in the same zone, else the standard snapshot. pause is GCE suspend, suspend_filesystem is stop, start resumes or starts. gce mounts and forwards run over the VM's SSH with its pinned host keys (IAP when configured); snapshot need not close them. ssh_config (gce only, VM running): writes a controller OpenSSH config for one host with those options and returns host, config_file and ssh/git_ssh_command/rsync_rsh for git push, rsync, scp and tar | ssh, far faster than SSHFS for many small files. No local fallback.".into(),
            parameters: serde_json::json!({
                "type": "object", "properties": {
                    "action": {"type": "string", "enum": ["list", "providers", "provider_add", "provider_check", "provider_remove", "create", "inspect", "attach", "detach", "mount", "unmount", "forward_port", "unforward_port", "ssh_config", "delete", "snapshot", "list_snapshots", "delete_snapshot", "pause", "start", "suspend_filesystem", "archive", "evict", "hydrate", "inspect_snapshot", "operation"]},
                    "computer": {"type": "string", "description": "Computer ID (an SSH provider or saved sandbox); for create, a new name or a previous failed creation to recover. sandbox_host requires a host-unique name: 1–63 lowercase letters, digits or hyphens, starting with a letter."},
                    "provider": {"type": "string", "description": "Provider ID for create or provider actions; a new name for provider_add."},
                    "host": {"type": "string", "description": "provider_add: SSH Docker host, e.g. alex@workstation or ssh://alex@workstation:2222. Uses controller SSH config/agent. Mutually exclusive with context."},
                    "context": {"type": "string", "description": "provider_add: existing controller-side Docker context to adopt without modifying it. Mutually exclusive with host."},
                    "substrate": {"type":"object", "description":"provider_add: direct Substrate API and actor gateway configuration. Mutually exclusive with Docker options. Credential files are controller-owned; never put secret values in arguments.", "properties": {
                        "api_url":{"type":"string"}, "gateway_url":{"type":"string"},
                        "atespace":{"type":"string"}, "template":{"type":"string"},
                        "api_token_file":{"type":"string"}, "sandbox_token_file":{"type":"string"},
                        "ca_file":{"type":"string"}, "allow_http":{"type":"boolean"},
                        "connected_snapshots":{"type":"boolean", "description":"Keep idle computers logically connected during capture. Requires a current bruh-sandbox-guestd image and a read-only projected actor UID file in the template."},
                        "web_egress":{"type":"boolean", "description":"Explicitly install outbound HTTP:80 and TLS-passthrough:443 rules for new actors and clones; no MITM, inbound changes or credential injection. Existing conflicting policy is never overwritten."},
                        "timeout_secs":{"type":"integer","minimum":1,"maximum":1800}
                    }, "required":["api_url","gateway_url","atespace","template","api_token_file","sandbox_token_file"], "additionalProperties":false},
                    "sandbox_host": {"type":"object", "description":"provider_add: bruh-sandbox-hostd host configuration. Mutually exclusive with Docker and Substrate options; no host paths or credentials enter the sandbox.", "properties": {
                        "endpoint":{"type":"string", "description":"unix:///absolute/path (default host: /run/bruh-sandbox/hostd.sock) or ssh://[user@]host[:port], which runs bruh sandbox dial-stdio there with your SSH config and known_hosts."},
                        "runtime":{"type":"string", "enum":["gvisor","firecracker"], "description":"Default runtime for new computers: gvisor is light/fast; firecracker is a real-kernel microVM for Kubernetes, kernel features and heavier builds. Must be offered by the host; no fallback. Frozen at reserve."},
                        "image":{"type":"string", "description":"OCI base image reference; create freezes its resolved digest."},
                        "platform":{"type":"string", "description":"OCI platform, default linux/amd64."},
                        "cpu_millis":{"type":"integer", "minimum":1, "description":"Hard CPU burst cap in millicpus (1000 = one CPU)."},
                        "memory_bytes":{"type":"integer", "minimum":1, "description":"Hard memory cap in bytes; allocation is on demand."},
                        "disk_bytes":{"type":"integer", "minimum":1073741824u64, "maximum":9223372036854775807u64, "multipleOf":4096, "description":"Firecracker-only virtual disk capacity in bytes; requires advertised disk_size. Omit for host defaults or snapshot inheritance. Not RAM or docker_storage_bytes. Frozen at reserve."},
                        "cpu_request_millis":{"type":"integer", "minimum":1, "description":"Optional CPU admission baseline and relative scheduling share, <= CPU cap. Not guaranteed cores. Requires advertised resource_requests; omit to default to cap or warm-snapshot source."},
                        "memory_request_bytes":{"type":"integer", "minimum":1, "description":"Optional memory admission baseline and best-effort reclaim protection, <= memory cap. Not eagerly allocated or guaranteed RAM. Requires advertised resource_requests; omit to default to cap or warm-snapshot source."},
                        "pids_limit":{"type":"integer", "minimum":1},
                        "host_id":{"type":"string", "description":"Optional expected host-service identity."},
                        "network":{"type":"string", "enum":["none","full"], "description":"none (default): loopback only. full: outbound IPv4, if the host offers it. Frozen at create."},
                        "remote_command":{"type":"string", "description":"ssh:// only: remote command prefix instead of bruh sandbox (dial-stdio is appended)."},
                        "docker":{"type":"boolean", "description":"Run a Docker engine inside the selected sandbox runtime (DOCKER_HOST is set); needs network full and host support. Omitted docker_storage_bytes keeps a disk-backed, snapshotted store; explicit size opts into RAM. Frozen at create."},
                        "docker_storage_bytes":{"type":"integer", "minimum":1, "description":"docker: opt into an ephemeral RAM-backed /var/lib/docker of this size (counts against sandbox RAM, excluded from snapshots). Omit for a persistent disk-backed store included in filesystem snapshots."}
                    }, "required":["endpoint","image"], "additionalProperties":false},
                    "gce": {"type":"object", "description":"provider_add: Google Compute Engine provider; each sandbox is one VM. Mutually exclusive with Docker, Substrate and sandbox_host options. Control-plane credentials stay on the controller; VMs get no service account unless service_account is set. Never put secret values in arguments.", "properties": {
                        "project":{"type":"string"}, "zone":{"type":"string"},
                        "machine_type":{"type":"string", "description":"Predefined type, default e2-standard-4. create-time cpu_millis/memory_bytes resolve to <family>-custom-<vcpus>-<mib> of its family."},
                        "image":{"type":"string", "description":"Boot image URL or projects/P/global/images[/family]/NAME; must contain bruh-sandbox-guestd."},
                        "disk_type":{"type":"string", "description":"Default pd-balanced."},
                        "disk_bytes":{"type":"integer", "minimum":1, "description":"Boot disk size in bytes (whole GiB). Omit for the image's size."},
                        "network":{"type":"string", "description":"Shared VPC network name (or global/networks/NAME), default bruh-sandboxes. Created on first create when absent (custom mode); an existing one is used as-is, never modified. delete never touches the network, subnetwork or firewall rule."},
                        "subnetwork":{"type":"string", "description":"Existing subnetwork name or regions/REGION/subnetworks/NAME in the zone's region; never created. Omit to use (and create when absent) subnetwork <network> in the zone's region."},
                        "subnet_range":{"type":"string", "description":"IPv4 range of the subnetwork created when subnetwork is omitted and it is absent; default 10.210.0.0/24."},
                        "ssh_source_ranges":{"type":"array", "items":{"type":"string"}, "description":"Source CIDR ranges of the firewall rule <network>-ssh (INGRESS tcp:22), created only when absent. Empty with iap: 35.235.240.0/20 (IAP). Without iap, required unless that rule already exists."},
                        "external_ip":{"type":"boolean", "description":"Default true. Without it, set iap."},
                        "iap":{"type":"boolean", "description":"Tunnel SSH through Identity-Aware Proxy via gcloud."},
                        "spot":{"type":"boolean", "description":"Default for new VMs: Spot provisioning (cheap, preemptible). create may override."},
                        "spot_termination_action":{"type":"string", "enum":["stop","delete"], "description":"What GCE does to a preempted Spot VM; stop (default) keeps the disk."},
                        "max_run_duration_secs":{"type":"integer", "minimum":30, "maximum":10368000, "description":"Default runtime cap for new VMs; create may override."},
                        "nested_virtualization":{"type":"boolean"},
                        "service_account":{"type":"string", "description":"Explicit opt-in: attach this service account to VMs. Default none."},
                        "network_tags":{"type":"array", "items":{"type":"string"}},
                        "ssh_user":{"type":"string", "description":"Default bruh."},
                        "ssh_private_key_file":{"type":"string", "description":"Absolute controller path; <path>.pub is installed via instance metadata."},
                        "credentials":{"type":"object", "description":"{type:application_default} (default: GOOGLE_APPLICATION_CREDENTIALS, else gcloud's application_default_credentials.json, else the metadata server), {type:gcloud}, {type:service_account_file,path} or {type:metadata}."},
                        "snapshot_storage_location":{"type":"string", "description":"Region or multi-region for standard snapshots; default the zone's region."},
                        "snapshot_promotion":{"type":"string", "enum":["on_delete","eager"], "description":"on_delete (default): snapshots stay zonal instant snapshots; a standard copy is made only before the source VM is deleted. eager: start the standard copy right after each snapshot."},
                        "timeout_secs":{"type":"integer", "minimum":1},
                        "description":{"type":"string", "description":"What this provider's machines are for, so a model can choose between providers."}
                    }, "required":["project","zone","image","ssh_private_key_file"], "additionalProperties":false},
                    "image": {"type": "string", "description": "provider_add: sandbox image already present on the Docker host; defaults to bruh-sandbox:dev for new providers."},
                    "privileged": {"type":"boolean", "description":"provider_add: explicit opt-in to privileged containers, default false. Substantially weakens host isolation; trusted workloads only. Does not install Docker or upgrade existing sandboxes."},
                    "dind": {"type":"boolean", "description":"provider_add: supervised Docker-in-Docker, default false. Requires privileged:true and a dedicated DinD image (defaults to bruh-sandbox-dind:dev when selected). No host socket. Nested data reclaimed on sandbox deletion. Snapshots (filesystem type image) capture the sandbox but not nested images or containers; clones start with an empty nested daemon."},
                    "snapshot": {"type": "string", "description": "snapshot: new provider-scoped name (repeat returns the original capture). create/delete_snapshot: immutable ID returned by snapshot/list_snapshots, not a tag. create without this option recovers any saved origin."},
                    "checkpoint": {"type":"string", "description":"Immutable checkpoint ID for inspect_snapshot/archive/evict/hydrate in provider scope; not a source computer or mutable tag."},
                    "expected_revision": {"type":"integer", "minimum":0, "description":"Lifecycle mutations: exact target revision returned by inspect or inspect_snapshot. Retain it with operation_id on retries."},
                    "operation_id": {"type":"string", "description":"operation: durable mutation UUID for read-only historical lookup, or creation request ID for current sandbox inspection; does not validate mutation intent. Lifecycle mutations: optional UUID for an exact original-action/target/revision retry; otherwise one is journaled and returned."},
                    "runtime": {"type":"string", "enum":["gvisor","firecracker"], "description":"create: sandbox_host-only runtime override for a new computer. gvisor is light/fast; firecracker supplies a real Linux kernel for Kubernetes/kernel features/heavier builds. Omit to keep provider default. Must be advertised; never fallback or change an existing runtime. Firecracker snapshots cannot downgrade."},
                    "cpu_millis": {"type":"integer", "minimum":1, "description":"create: CPU limit in millicpus (1000 = one CPU). MicroVMs require whole vCPUs. Omit to keep the provider default; cannot resize existing computers."},
                    "memory_bytes": {"type":"integer", "minimum":1, "description":"create: memory limit in bytes. MicroVMs require whole MiB, at least 128 MiB. Omit to keep the provider default; cannot resize memory-snapshot clones."},
                    "disk_bytes": {"type":"integer", "minimum":1073741824u64, "maximum":9223372036854775807u64, "multipleOf":4096, "description":"create: sandbox_host Firecracker-only virtual disk capacity in bytes (e.g. 137438953472 for 128 GiB). Requires advertised disk_size. Omit for host default or snapshot inheritance. Existing computers cannot resize; warm clones require exact capacity, filesystem clones may grow but never shrink. Not RAM or docker_storage_bytes."},
                    "spot": {"type":"boolean", "description":"create: gce-only. true provisions a Spot VM (cheaper, may be preempted), false forces on-demand; omit for the provider default. Frozen at create; existing computers cannot change it."},
                    "max_run_duration_secs": {"type":"integer", "minimum":30, "maximum":10368000, "description":"create: gce-only. GCE itself stops the VM after this many seconds of running (30 s to 120 days; deleted instead when the provider's spot_termination_action is delete), even if bruh is gone; the disk is kept and start runs it again with a fresh cap. Set it so forgotten VMs stop costing compute. Omit for the provider default. Frozen at create."},
                    "cpu_request_millis": {"type":"integer", "minimum":1, "description":"create: sandbox_host-only CPU admission baseline/relative share in millicpus, <= effective CPU cap; idle capacity can burst to the cap. Requires advertised resource_requests. Omit for cap (warm clones inherit source). Frozen on retries and warm clones."},
                    "memory_request_bytes": {"type":"integer", "minimum":1, "description":"create: sandbox_host-only memory admission baseline in bytes, <= effective memory cap. Best-effort reclaim protection, not guaranteed resident RAM. Requires advertised resource_requests. Omit for cap (warm clones inherit source). Frozen on retries and warm clones."},
                    "filesystem": {"type": "object", "description": "create/provider_add: optional Docker storage policy. image enables disk snapshots; volume remains the default. create from snapshot selects image unless an incompatible explicit policy is supplied. bind paths belong to the Docker host.", "properties": {
                        "type": {"type":"string", "enum":["image","volume","tmpfs","bind"]},
                        "size_bytes": {"type":"integer", "minimum":1, "description":"Required for tmpfs."},
                        "source": {"type":"string", "description":"Required for bind: absolute Docker-host directory; never deleted."}
                    }, "required":["type"], "additionalProperties":false},
                    "mountpoint": {"type": "string", "description": "mount: absolute controller-local directory; must be empty, or its final directory is created mode 0700. unmount: optional; must match the computer's mount."},
                    "read_only": {"type": "boolean", "description": "mount: default true. Set false explicitly for host-side Git pushes/ref updates. Only use host Git/gh on trusted repository configuration and hooks."},
                    "remote_port": {"type": "integer", "minimum": 1, "maximum": 65535, "description": "forward_port: TCP port on 127.0.0.1 inside the sandbox. Start the Node/Bun/etc service separately using sandbox tools."},
                    "local_port": {"type": "integer", "minimum": 0, "maximum": 65535, "description": "forward_port: controller loopback port, omitted/0 chooses a free port. unforward_port: the returned local_port to close."}
                }, "required": ["action"], "additionalProperties": false
            }),
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
    }
    async fn config(&self) -> Result<bruh_config::Config> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let config = bruh_config::load(&path)?;
            Ok(bruh_config::validate(
                config,
                &bruh_config::ConfigOrigin::rooted(
                    path.parent().unwrap_or(std::path::Path::new(".")),
                ),
            )?)
        })
        .await?
    }
    async fn sandboxes(
        &self,
    ) -> Result<std::collections::BTreeMap<String, bruh_computers::Sandbox>> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || bruh_config::load_sandboxes(&path)).await?
    }
    /// Every computer an agent can attach, read fresh from config and records.
    async fn inventory(
        &self,
        config: &bruh_config::Config,
    ) -> Result<std::collections::BTreeMap<String, bruh_computers::ComputerSpec>> {
        Ok(bruh_computers::inventory(
            &config.computer_providers,
            &self.sandboxes().await?,
        ))
    }
    async fn lifecycle_lock(&self) -> Result<Arc<std::fs::File>> {
        let mut path = self.path.as_os_str().to_os_string();
        path.push(".compute.lock");
        let file = tokio::task::spawn_blocking(move || {
            if let Some(parent) = std::path::Path::new(&path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(false).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            Ok::<_, anyhow::Error>(opts.open(path)?)
        })
        .await??;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Arc::new(file)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    async fn journal(&self) -> Result<ComputeJournal> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || load_journal(&path)).await?
    }
    async fn persist_journal(
        &self,
        journal: &ComputeJournal,
        lease: &Arc<std::fs::File>,
    ) -> Result<()> {
        let path = self.path.clone();
        let journal = journal.clone();
        lifecycle_writer(lease, move || save_journal(&path, &journal)).await
    }
    /// Called under the lifecycle lock. Never release a host reservation after
    /// a failed config save: its rename may already be visible and recoverable.
    async fn reserve_prepared_creation(
        &self,
        computer: &str,
        provider: &str,
        requested: bruh_computers::ConfiguredProvider,
        lease: &Arc<std::fs::File>,
    ) -> Result<bruh_computers::Sandbox> {
        self.reserve_prepared_creation_on(
            computer,
            provider,
            requested,
            |requested, provider, request_id, computer| async move {
                requested.prepare(&provider, &request_id, &computer).await
            },
            lease,
        )
        .await
    }
    #[cfg(test)]
    async fn reserve_prepared_creation_with<P, F>(
        &self,
        computer: &str,
        provider: &str,
        requested: bruh_computers::ConfiguredProvider,
        prepare: P,
    ) -> Result<bruh_computers::Sandbox>
    where
        P: FnOnce(bruh_computers::ConfiguredProvider, String, String, String) -> F,
        F: Future<Output = Result<bruh_computers::ConfiguredProvider>>,
    {
        let lease = self.lifecycle_lock().await?;
        self.reserve_prepared_creation_on(computer, provider, requested, prepare, &lease)
            .await
    }
    async fn reserve_prepared_creation_on<P, F>(
        &self,
        computer: &str,
        provider: &str,
        requested: bruh_computers::ConfiguredProvider,
        prepare: P,
        lease: &Arc<std::fs::File>,
    ) -> Result<bruh_computers::Sandbox>
    where
        P: FnOnce(bruh_computers::ConfiguredProvider, String, String, String) -> F,
        F: Future<Output = Result<bruh_computers::ConfiguredProvider>>,
    {
        use anyhow::{Context, bail};
        let mut journal = self.journal().await?;
        let mut intent = if let Some(intent) = journal.creations.get(computer) {
            if intent.provider != provider || intent.requested != requested {
                bail!("creation retry conflicts with the journaled provider specification");
            }
            intent.clone()
        } else {
            let request_id = uuid::Uuid::new_v4().to_string();
            let intent = CreationIntent {
                provider: provider.into(),
                request_id,
                requested,
                prepared: None,
            };
            journal.creations.insert(computer.into(), intent.clone());
            self.persist_journal(&journal, lease).await?;
            intent
        };
        if intent.prepared.is_none() {
            let prepared = prepare(
                intent.requested.clone(),
                provider.into(),
                intent.request_id.clone(),
                computer.into(),
            )
            .await
            .with_context(|| {
                format!(
                    "creation request {} retained; retry create with the same computer/provider",
                    intent.request_id
                )
            })?;
            intent.prepared = Some(prepared);
            journal.creations.insert(computer.into(), intent.clone());
            self.persist_journal(&journal, lease).await?;
        }
        let path = self.path.clone();
        let name = computer.to_owned();
        let record = intent.clone();
        lifecycle_writer(lease, move || {
            bruh_config::reserve_sandbox_with_spec_and_id(
                &path, &name, &record.provider, record.prepared, &record.request_id,
            )
        }).await.with_context(|| format!(
            "creation request {} and host reservation retained after config-save failure; retry create with the same computer/provider",
            intent.request_id,
        ))
    }
    async fn forget_creation_intent(
        &self,
        computer: &str,
        request_id: &str,
        lease: &Arc<std::fs::File>,
    ) -> Result<()> {
        let mut journal = self.journal().await?;
        if journal
            .creations
            .get(computer)
            .is_some_and(|intent| intent.request_id == request_id)
        {
            journal.creations.remove(computer);
            self.persist_journal(&journal, lease).await?;
        }
        Ok(())
    }
    /// Journal first, resubmit the exact frozen intent on every retry, and keep
    /// it on all failures. A dropped caller never proves rollback.
    async fn lifecycle_mutation(
        &self,
        intent: OperationIntent,
        requested_id: Option<String>,
        lease: &Arc<std::fs::File>,
    ) -> Result<serde_json::Value> {
        let provider = intent.definition.build(&intent.provider)?;
        self.lifecycle_mutation_on_lease(intent, requested_id, provider.as_ref(), lease)
            .await
    }
    /// The `operation` action. `build` makes a provider from its definition
    /// (a fake in tests).
    async fn operation_lookup(
        &self,
        operation_id: String,
        provider: Option<String>,
        build: impl Fn(
            &bruh_computers::ConfiguredProvider,
            &str,
        ) -> Result<Arc<dyn bruh_compute::Provider>>,
    ) -> Result<serde_json::Value> {
        use anyhow::{Context, bail};
        use serde_json::json;
        let journal = self.journal().await?;
        // A creation is keyed by its sandbox ID, not an operation: the host
        // records reserve/create under IDs of its own. Report the sandbox
        // instead; retrying create recovers it.
        if let Some((computer, intent)) = journal
            .creations
            .iter()
            .find(|(_, intent)| intent.request_id == operation_id)
        {
            if provider
                .as_ref()
                .is_some_and(|provider| provider != &intent.provider)
            {
                bail!("creation belongs to another provider");
            }
            let definition = intent.prepared.as_ref().unwrap_or(&intent.requested);
            let provider = build(definition, &intent.provider)?;
            return Ok(
                json!({"provider":intent.provider,"operation_id":operation_id,
                "creation":{"computer":computer,"request_id":intent.request_id,"prepared":intent.prepared.is_some()},
                "instance":provider.inspect(&intent.request_id).await?,
                "next_steps":["Retry create with the same computer and provider to finish or recover this creation, or delete it."]}),
            );
        }
        let saved = journal
            .operations
            .get(&operation_id)
            .map(|intent| (intent.provider.clone(), intent.definition.clone()));
        let (name, definition) = if let Some((name, definition)) = saved {
            if provider.as_ref().is_some_and(|provider| provider != &name) {
                bail!("operation belongs to another provider");
            }
            (name, definition)
        } else {
            let name = provider
                .context("unknown journaled operation; provider is required for host lookup")?;
            let config = self.config().await?;
            let definition = config
                .computer_providers
                .get(&name)
                .context("unknown computer provider")?
                .clone();
            (name, definition)
        };
        let provider = build(&definition, &name)?;
        Ok(json!({"provider":name,"operation_id":operation_id,
            "operation":provider.operation(&operation_id).await?}))
    }
    #[cfg(test)]
    async fn lifecycle_mutation_on(
        &self,
        intent: OperationIntent,
        requested_id: Option<String>,
        provider: &dyn bruh_compute::Provider,
    ) -> Result<serde_json::Value> {
        let lease = self.lifecycle_lock().await?;
        self.lifecycle_mutation_on_lease(intent, requested_id, provider, &lease)
            .await
    }
    async fn lifecycle_mutation_on_lease(
        &self,
        intent: OperationIntent,
        requested_id: Option<String>,
        provider: &dyn bruh_compute::Provider,
        lease: &Arc<std::fs::File>,
    ) -> Result<serde_json::Value> {
        use anyhow::{Context, bail};
        use serde_json::json;
        let capabilities = provider.lifecycle_capabilities();
        let supported = match intent.action.as_str() {
            "pause" => capabilities.pause,
            "start" => capabilities.start,
            "suspend_filesystem" => capabilities.suspend_filesystem,
            "archive" => capabilities.archive,
            "evict" => capabilities.evict,
            "hydrate" => capabilities.hydrate,
            _ => false,
        };
        if !supported || !capabilities.operations {
            bail!("provider does not support durable {}", intent.action);
        }
        let mut journal = self.journal().await?;
        let operation_id = requested_id
            .or_else(|| {
                journal
                    .operations
                    .iter()
                    .find(|(_, saved)| *saved == &intent)
                    .map(|(id, _)| id.clone())
            })
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Some(saved) = journal.operations.get(&operation_id) {
            if saved != &intent {
                bail!("operation ID already belongs to a different frozen intent");
            }
        } else {
            journal
                .operations
                .insert(operation_id.clone(), intent.clone());
            self.persist_journal(&journal, lease).await?;
        }
        let recovery = || {
            format!(
                "operation {operation_id} retained; retry the exact original action, target and expected_revision with this operation_id, or use action operation for read-only historical lookup (not intent validation); do not assume rollback"
            )
        };
        // The journal freezes our intent, not the identity of an existing remote
        // operation. Only the exact mutation submission can validate both; an
        // ID-only lookup cannot safely replace it, even after a submission error.
        let context = bruh_compute::MutationContext {
            operation_id: operation_id.clone(),
            expected_revision: Some(intent.expected_revision),
        };
        let operation = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            match intent.action.as_str() {
                "pause" => provider.pause(&intent.target, &context).await,
                "start" => provider.start(&intent.target, &context).await,
                "suspend_filesystem" => provider.suspend_filesystem(&intent.target, &context).await,
                "archive" => provider.archive(&intent.target, &context).await,
                "evict" => provider.evict(&intent.target, &context).await,
                "hydrate" => provider.hydrate(&intent.target, &context).await,
                _ => unreachable!(),
            }
        })
        .await
        .context("lifecycle submission timed out")
        .and_then(|result| result)
        .with_context(recovery)?;
        if operation.id != operation_id {
            bail!(
                "host returned a different operation identity; {}",
                recovery()
            );
        }
        // The provider response does not distinguish fresh acceptance from
        // deduplication. A local journal is not evidence of remote recovery.
        Ok(
            json!({"provider":intent.provider,"action":intent.action,"target":intent.target,
            "operation_id":operation_id,"operation":operation,"recovered":false}),
        )
    }
    /// Read runtime offers without running the host's provisioning/readiness
    /// probe. Unreachable hosts remain inventory data, never invented offers.
    async fn runtime_offers(config: &bruh_config::Config) -> serde_json::Value {
        let mut offers = serde_json::Map::new();
        for (name, definition) in &config.computer_providers {
            let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = definition
            else {
                continue;
            };
            let result =
                match bruh_compute_sandbox::SandboxHost::new(name.clone(), sandbox_host.clone()) {
                    Ok(host) => {
                        match tokio::time::timeout(std::time::Duration::from_secs(5), host.offers())
                            .await
                        {
                            Ok(result) => result,
                            Err(_) => Err(anyhow::anyhow!("runtime discovery timed out")),
                        }
                    }
                    Err(error) => Err(error),
                };
            let value = match result {
                Ok(offers) => serde_json::json!(offers),
                Err(error) => {
                    serde_json::json!({"runtimes":null,"resource_requests":null,"disk_size":null,"resource_pool":null,
                    "error":bruh_core::diagnostics::model_error(&error)})
                }
            };
            offers.insert(name.clone(), value);
        }
        serde_json::Value::Object(offers)
    }

    /// One action as the root agent.
    #[cfg(test)]
    async fn execute(&self, args: serde_json::Value) -> Result<serde_json::Value> {
        self.execute_as(args, &self.catalog.root()).await
    }

    async fn execute_as(
        &self,
        args: serde_json::Value,
        agent: &bruh_computers::Attachment,
    ) -> Result<serde_json::Value> {
        use anyhow::{Context, bail};
        use serde_json::json;
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            action: String,
            computer: Option<String>,
            provider: Option<String>,
            host: Option<String>,
            context: Option<String>,
            substrate: Option<bruh_compute_substrate::Config>,
            sandbox_host: Option<bruh_compute_sandbox::Config>,
            gce: Option<bruh_compute_gce::Config>,
            image: Option<String>,
            privileged: Option<bool>,
            dind: Option<bool>,
            snapshot: Option<String>,
            checkpoint: Option<String>,
            expected_revision: Option<u64>,
            operation_id: Option<String>,
            filesystem: Option<bruh_compute_docker::Filesystem>,
            cpu_millis: Option<u32>,
            memory_bytes: Option<u64>,
            disk_bytes: Option<u64>,
            spot: Option<bool>,
            max_run_duration_secs: Option<u64>,
            cpu_request_millis: Option<u32>,
            memory_request_bytes: Option<u64>,
            runtime: Option<bruh_compute_sandbox::Runtime>,
            mountpoint: Option<PathBuf>,
            read_only: Option<bool>,
            remote_port: Option<u16>,
            local_port: Option<u16>,
        }
        let args: Args = serde_json::from_value(args)?;
        let lifecycle_mutation = matches!(
            args.action.as_str(),
            "pause" | "start" | "suspend_filesystem" | "archive" | "evict" | "hydrate"
        );
        let checkpoint_action = matches!(
            args.action.as_str(),
            "archive" | "evict" | "hydrate" | "inspect_snapshot"
        );
        if args.checkpoint.is_some() != checkpoint_action {
            bail!("checkpoint is required only for inspect_snapshot, archive, evict and hydrate");
        }
        if args.expected_revision.is_some() != lifecycle_mutation {
            bail!("lifecycle mutations require expected_revision; other actions do not accept it");
        }
        if args.operation_id.is_some() && !lifecycle_mutation && args.action != "operation" {
            bail!("operation_id is only accepted by lifecycle mutations and operation lookup");
        }
        if args.action == "operation" && args.operation_id.is_none() {
            bail!("operation requires operation_id");
        }
        if let Some(id) = &args.operation_id
            && uuid::Uuid::parse_str(id)
                .context("operation_id must be a UUID")?
                .to_string()
                != *id
        {
            bail!("operation_id must be a lowercase canonical UUID");
        }
        if args.snapshot.is_some()
            && !matches!(
                args.action.as_str(),
                "snapshot" | "create" | "delete_snapshot"
            )
        {
            bail!("snapshot is only accepted by snapshot, create and delete_snapshot");
        }
        if matches!(args.action.as_str(), "snapshot" | "delete_snapshot") && args.snapshot.is_none()
        {
            bail!("action requires snapshot (name for capture, immutable ID for deletion)");
        }
        if args.filesystem.is_some() && !matches!(args.action.as_str(), "create" | "provider_add") {
            bail!("filesystem is only accepted by create and provider_add");
        }
        if (args.cpu_millis.is_some() || args.memory_bytes.is_some()) && args.action != "create" {
            bail!("cpu_millis and memory_bytes are only accepted by create");
        }
        if (args.cpu_request_millis.is_some() || args.memory_request_bytes.is_some())
            && args.action != "create"
        {
            bail!(
                "cpu_request_millis and memory_request_bytes are only accepted by create; provider templates set sandbox_host requests"
            );
        }
        if args.disk_bytes.is_some() && args.action != "create" {
            bail!(
                "disk_bytes is only accepted by create; provider templates set sandbox_host.disk_bytes"
            );
        }
        if args.spot.is_some() && args.action != "create" {
            bail!("spot is only accepted by create; provider templates set gce.spot");
        }
        if args.max_run_duration_secs.is_some() && args.action != "create" {
            bail!(
                "max_run_duration_secs is only accepted by create; provider templates set gce.max_run_duration_secs"
            );
        }
        if args.runtime.is_some() && args.action != "create" {
            bail!(
                "runtime is only accepted by create; provider templates set sandbox_host.runtime"
            );
        }
        if args.remote_port.is_some() && args.action != "forward_port" {
            bail!("remote_port is only accepted by forward_port");
        }
        if args.local_port.is_some()
            && !matches!(args.action.as_str(), "forward_port" | "unforward_port")
        {
            bail!("local_port is only accepted by port-forward actions");
        }
        if args.action == "forward_port" && args.remote_port.is_none_or(|p| p == 0) {
            bail!("forward_port requires remote_port between 1 and 65535");
        }
        if args.action == "unforward_port" && args.local_port.is_none_or(|p| p == 0) {
            bail!("unforward_port requires the nonzero local_port returned by forward_port");
        }
        if !matches!(args.action.as_str(), "mount" | "unmount") && args.mountpoint.is_some() {
            bail!("mountpoint is only accepted by mount and unmount");
        }
        if args.action != "mount" && args.read_only.is_some() {
            bail!("read_only is only accepted by mount");
        }
        if args.action == "mount" && args.mountpoint.is_none() {
            bail!("mount requires an absolute controller mountpoint");
        }
        if args.action != "provider_add"
            && (args.substrate.is_some()
                || args.sandbox_host.is_some()
                || args.gce.is_some()
                || args.host.is_some()
                || args.context.is_some()
                || args.image.is_some()
                || args.privileged.is_some()
                || args.dind.is_some())
        {
            bail!(
                "sandbox_host, gce, substrate, host, context, image, privileged and dind are only accepted by provider_add"
            );
        }
        if matches!(
            args.action.as_str(),
            "provider_add" | "provider_check" | "provider_remove"
        ) {
            if args.computer.is_some() {
                bail!("provider actions take provider, not computer");
            }
            let provider = args.provider.context("action requires provider")?;
            let _lock = if args.action != "provider_check" {
                Some(self.lifecycle_lock().await?)
            } else {
                None
            };
            let config = self.config().await?;
            let existing = config.computer_providers.get(&provider);
            if args.action == "provider_remove" {
                let mut referenced: Vec<_> = self
                    .sandboxes()
                    .await?
                    .into_iter()
                    .filter(|(_, sandbox)| sandbox.provider == provider)
                    .map(|(id, _)| id)
                    .collect();
                for (id, intent) in self.journal().await?.creations {
                    if intent.provider == provider && !referenced.contains(&id) {
                        referenced.push(id);
                    }
                }
                if !referenced.is_empty() {
                    return Ok(
                        json!({"provider":provider,"status":"blocked","stage":"sandbox_references","computers":referenced,"next_steps":["Explicitly delete these sandboxes before removing the provider. No remote resources or configuration were removed."]}),
                    );
                }
                if let Some(expected) = existing.cloned() {
                    let path = self.path.clone();
                    let name = provider.clone();
                    lifecycle_writer(_lock.as_ref().unwrap(), move || {
                        bruh_config::remove_computer_provider(&path, &name, &expected)
                    })
                    .await?;
                }
                return Ok(
                    json!({"provider":provider,"status":"removed","contexts_and_keys_retained":true,"remote_resources_untouched":true}),
                );
            }
            let setup = bruh_compute_docker::setup::Setup::default();
            if args.action == "provider_check" {
                let definition = existing.context(
                    "unknown computer provider; use provider_add for initial or incomplete setup",
                )?;
                let check = match definition {
                    bruh_computers::ConfiguredProvider::Ssh { ssh } => {
                        use bruh_computers::Connector;
                        let connected = ssh.connect().await?;
                        json!({"ready":true,"cwd":connected.cwd})
                    }
                    bruh_computers::ConfiguredProvider::Docker { docker } => {
                        serde_json::to_value(setup.check(docker).await?)?
                    }
                    bruh_computers::ConfiguredProvider::Substrate { substrate } => {
                        bruh_compute_substrate::Substrate::new(provider.clone(), substrate.clone())?
                            .check()
                            .await?
                    }
                    bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } => {
                        bruh_compute_sandbox::SandboxHost::new(
                            provider.clone(),
                            sandbox_host.clone(),
                        )?
                        .check()
                        .await?
                    }
                    bruh_computers::ConfiguredProvider::Gce { gce } => {
                        bruh_compute_gce::Gce::new(provider.clone(), gce.clone())?
                            .check()
                            .await?
                    }
                };
                return Ok(json!({"provider":provider,"saved":true,"check":check}));
            }
            if args.gce.is_some()
                || matches!(
                    existing,
                    Some(bruh_computers::ConfiguredProvider::Gce { .. })
                )
            {
                if args.sandbox_host.is_some()
                    || args.substrate.is_some()
                    || args.host.is_some()
                    || args.context.is_some()
                    || args.image.is_some()
                    || args.privileged.is_some()
                    || args.dind.is_some()
                    || args.filesystem.is_some()
                {
                    bail!(
                        "gce configuration cannot be combined with Docker, Substrate or sandbox_host options"
                    );
                }
                let definition = match args.gce {
                    Some(gce) => {
                        if gce.snapshot.is_some() {
                            bail!("snapshot origins belong to create, not provider_add");
                        }
                        if gce.cpu_millis.is_some() || gce.memory_bytes.is_some() {
                            bail!(
                                "cpu_millis and memory_bytes are create-time overrides, not provider template options"
                            );
                        }
                        bruh_computers::ConfiguredProvider::Gce { gce }
                    }
                    None => existing.unwrap().clone(),
                };
                if existing.is_some_and(|old| old != &definition) {
                    bail!(
                        "provider already exists with different settings; refusing to repoint it"
                    );
                }
                let bruh_computers::ConfiguredProvider::Gce { gce } = &definition else {
                    unreachable!()
                };
                let check = bruh_compute_gce::Gce::new(provider.clone(), gce.clone())?
                    .check()
                    .await?;
                let path = self.path.clone();
                let name = provider.clone();
                lifecycle_writer(_lock.as_ref().unwrap(), move || {
                    bruh_config::save_computer_provider(&path, &name, &definition)
                })
                .await?;
                return Ok(json!({"provider":provider,"saved":true,"check":check}));
            }
            if args.sandbox_host.is_some()
                || matches!(
                    existing,
                    Some(bruh_computers::ConfiguredProvider::SandboxHost { .. })
                )
            {
                if args.substrate.is_some()
                    || args.host.is_some()
                    || args.context.is_some()
                    || args.image.is_some()
                    || args.privileged.is_some()
                    || args.dind.is_some()
                    || args.filesystem.is_some()
                {
                    bail!(
                        "sandbox_host configuration cannot be combined with Docker or Substrate options"
                    );
                }
                let definition = match args.sandbox_host {
                    Some(sandbox_host) => {
                        if sandbox_host.snapshot.is_some() {
                            bail!("snapshot origins belong to create, not provider_add");
                        }
                        if sandbox_host.effective_resources.is_some() {
                            bail!(
                                "effective_resources is observed reservation metadata, not a provider template option"
                            );
                        }
                        bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host }
                    }
                    None => existing.unwrap().clone(),
                };
                if existing.is_some_and(|old| old != &definition) {
                    bail!(
                        "provider already exists with different settings; refusing to repoint it"
                    );
                }
                let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &definition
                else {
                    unreachable!()
                };
                let check =
                    bruh_compute_sandbox::SandboxHost::new(provider.clone(), sandbox_host.clone())?
                        .check()
                        .await?;
                let path = self.path.clone();
                let name = provider.clone();
                lifecycle_writer(_lock.as_ref().unwrap(), move || {
                    bruh_config::save_computer_provider(&path, &name, &definition)
                })
                .await?;
                return Ok(json!({"provider":provider,"saved":true,"check":check}));
            }
            if args.substrate.is_some()
                || matches!(
                    existing,
                    Some(bruh_computers::ConfiguredProvider::Substrate { .. })
                )
            {
                if args.host.is_some()
                    || args.context.is_some()
                    || args.image.is_some()
                    || args.privileged.is_some()
                    || args.dind.is_some()
                    || args.filesystem.is_some()
                {
                    bail!("Substrate configuration cannot be combined with Docker options");
                }
                let definition = match args.substrate {
                    Some(substrate) => {
                        if substrate.snapshot.is_some() {
                            bail!("snapshot origins belong to create, not provider_add");
                        }
                        bruh_computers::ConfiguredProvider::Substrate { substrate }
                    }
                    None => existing.unwrap().clone(),
                };
                if existing.is_some_and(|old| old != &definition) {
                    bail!(
                        "provider already exists with different settings; refusing to repoint it"
                    );
                }
                let bruh_computers::ConfiguredProvider::Substrate { substrate } = &definition
                else {
                    unreachable!()
                };
                let check =
                    bruh_compute_substrate::Substrate::new(provider.clone(), substrate.clone())?
                        .check()
                        .await?;
                let path = self.path.clone();
                let name = provider.clone();
                lifecycle_writer(_lock.as_ref().unwrap(), move || {
                    bruh_config::save_computer_provider(&path, &name, &definition)
                })
                .await?;
                return Ok(json!({"provider":provider,"saved":true,"check":check}));
            }
            if args.host.is_some() && args.context.is_some() {
                bail!("provider_add accepts host or context, not both");
            }
            let context = match (&args.host, args.context) {
                (Some(host), None) => bruh_compute_docker::setup::managed_context(&provider, host)?,
                (None, Some(context)) => context,
                (None, None) => existing
                    .context("new provider requires host or context")?
                    .docker()?
                    .context
                    .clone(),
                _ => unreachable!(),
            };
            let mut definition =
                existing
                    .cloned()
                    .unwrap_or(bruh_computers::ConfiguredProvider::Docker {
                        docker: serde_json::from_value(json!({"context":context}))?,
                    });
            definition.docker_mut()?.context = context;
            if let Some(filesystem) = args.filesystem {
                definition.docker_mut()?.filesystem = filesystem;
            }
            *definition.docker_mut()? = definition.docker()?.clone().with_runtime_options(
                args.privileged,
                args.dind,
                args.image,
            )?;
            if existing.is_some_and(|old| old != &definition) {
                bail!("provider already exists with different settings; refusing to repoint it");
            }
            let check = setup
                .add(&provider, definition.docker()?, args.host.as_deref())
                .await?;
            if check.ready() {
                let path = self.path.clone();
                let name = provider.clone();
                lifecycle_writer(_lock.as_ref().unwrap(), move || {
                    bruh_config::save_computer_provider(&path, &name, &definition)
                })
                .await?;
            }
            return Ok(
                json!({"provider":provider,"saved":check.ready() || existing.is_some(),"check":check}),
            );
        }
        match args.action.as_str() {
            "list" => {
                let config = self.config().await?;
                let inventory = self.inventory(&config).await?;
                return Ok(
                    json!({"computers": self.catalog.list(agent, &inventory), "runtime_offers": Self::runtime_offers(&config).await,
                    "mounts": self.mounts.entries().await, "forwards": self.ports.entries().await}),
                );
            }
            "providers" => {
                let config = self.config().await?;
                let mut providers = json!(config.computer_providers);
                let offers = Self::runtime_offers(&config).await;
                for (name, definition) in &config.computer_providers {
                    if let bruh_computers::ConfiguredProvider::Ssh { .. } = definition {
                        // One fixed computer of the same name; it provisions nothing.
                        providers[name]["computer"] = json!(name);
                        continue;
                    }
                    let provider = definition.build(name)?;
                    providers[name]["capabilities"] = json!(provider.capabilities());
                    providers[name]["lifecycle_capabilities"] =
                        json!(provider.lifecycle_capabilities());
                    if let Some(offer) = offers.get(name) {
                        providers[name]["runtimes"] = offer["runtimes"].clone();
                        providers[name]["resource_requests"] = offer["resource_requests"].clone();
                        providers[name]["disk_size"] = offer["disk_size"].clone();
                        providers[name]["resource_pool"] = offer["resource_pool"].clone();
                        if let Some(error) = offer.get("error") {
                            providers[name]["runtime_error"] = error.clone();
                        }
                    }
                }
                return Ok(json!({"providers": providers}));
            }
            _ => {}
        }
        if args.action == "operation" {
            if args.computer.is_some() {
                bail!("operation lookup takes operation_id and optional provider, not computer");
            }
            return self
                .operation_lookup(
                    args.operation_id.unwrap(),
                    args.provider,
                    |definition, name| definition.build(name),
                )
                .await;
        }
        if checkpoint_action {
            if args.computer.is_some() {
                bail!("checkpoint actions take provider and checkpoint, not computer");
            }
            let name = args
                .provider
                .context("checkpoint actions require provider")?;
            let checkpoint = args.checkpoint.unwrap();
            let _lock = if lifecycle_mutation {
                Some(self.lifecycle_lock().await?)
            } else {
                None
            };
            let config = self.config().await?;
            let definition = config
                .computer_providers
                .get(&name)
                .context("unknown computer provider")?;
            if args.action == "inspect_snapshot" {
                let provider = definition.build(&name)?;
                return Ok(json!({"provider":name,"checkpoint":checkpoint,
                    "snapshot":provider.inspect_snapshot(&checkpoint).await?}));
            }
            return self
                .lifecycle_mutation(
                    OperationIntent {
                        provider: name,
                        definition: definition.clone(),
                        action: args.action,
                        target: checkpoint,
                        expected_revision: args.expected_revision.unwrap(),
                    },
                    args.operation_id,
                    _lock.as_ref().unwrap(),
                )
                .await;
        }
        if matches!(args.action.as_str(), "list_snapshots" | "delete_snapshot") {
            if args.computer.is_some() {
                bail!("snapshot inventory/deletion takes provider, not computer");
            }
            let name = args.provider.context("action requires provider")?;
            let _lock = if args.action == "delete_snapshot" {
                Some(self.lifecycle_lock().await?)
            } else {
                None
            };
            let config = self.config().await?;
            let definition = config
                .computer_providers
                .get(&name)
                .context("unknown computer provider")?;
            let provider = definition.build(&name)?;
            if args.action == "list_snapshots" {
                return Ok(json!({"provider":name,"snapshots":provider.list_snapshots().await?}));
            }
            let snapshot = args.snapshot.unwrap();
            let references: Vec<_> = self
                .sandboxes()
                .await?
                .into_iter()
                .filter(|(_, s)| {
                    s.provider == name
                        && s.config.same_snapshot_scope(definition)
                        && s.config.snapshot() == Some(snapshot.as_str())
                })
                .map(|(id, _)| id)
                .collect();
            if !references.is_empty() {
                bail!(
                    "snapshot is referenced by saved sandboxes: {}; delete them explicitly first",
                    references.join(", ")
                );
            }
            provider.delete_snapshot(&snapshot).await?;
            return Ok(json!({"provider":name,"snapshot":snapshot,"deleted":true}));
        }
        if args.action == "detach" {
            if args.computer.is_some() {
                bail!("detach takes no computer; it returns this agent to local");
            }
            self.catalog.detach(agent)?;
            return Ok(json!({"agent": agent.agent(), "attached": "local"}));
        }
        let id = args.computer.context("action requires computer")?;
        if args.action == "attach" {
            if id == "local" {
                self.catalog.detach(agent)?;
                return Ok(json!({"agent": agent.agent(), "attached": "local"}));
            }
            let config = self.config().await?;
            let inventory = self.inventory(&config).await?;
            let spec = inventory.get(&id).with_context(|| {
                format!("unknown computer {id}; compute.list({{}}) shows the inventory")
            })?;
            self.catalog.attach(agent, &id, spec.config()).await?;
            let entry = self
                .catalog
                .list(agent, &inventory)
                .into_iter()
                .find(|entry| entry.id == id);
            return Ok(json!({"agent": agent.agent(), "attached": id, "computer": entry}));
        }
        if args.action == "unforward_port" {
            self.ports.unforward(&id, args.local_port.unwrap()).await?;
            return Ok(json!({"computer":id,"local_port":args.local_port,"closed":true}));
        }
        if args.action == "unmount" {
            // A computer has at most one mount; a mountpoint, when given, must name it.
            if let Some(requested) = &args.mountpoint {
                let entries = self.mounts.entries().await;
                let actual = entries
                    .iter()
                    .find(|entry| entry["computer"] == id.as_str())
                    .and_then(|entry| entry["mountpoint"].as_str());
                if let Some(actual) = actual
                    && std::path::Path::new(actual) != requested
                {
                    bail!("{id} is mounted at {actual}, not {}", requested.display());
                }
            }
            self.mounts.unmount(&id).await?;
            return Ok(json!({"computer":id,"unmounted":true}));
        }
        if args.action == "create" {
            let provider = args.provider.context("create requires provider")?;
            let _lock = self.lifecycle_lock().await?;
            let config = self.config().await?;
            bruh_computers::validate_id(&id)?;
            let sandboxes = self.sandboxes().await?;
            let saved = match sandboxes.get(&id) {
                Some(record) => {
                    if record.provider != provider {
                        bail!("computer already belongs to another provider");
                    }
                    Some(record)
                }
                None if matches!(
                    config.computer_providers.get(&id),
                    Some(bruh_computers::ConfiguredProvider::Ssh { .. })
                ) =>
                {
                    bail!("name belongs to an SSH computer");
                }
                None => None,
            };
            let journal = self.journal().await?;
            let pending = journal.creations.get(&id);
            if pending.is_some_and(|intent| {
                intent.provider != provider
                    || saved.is_some_and(|saved| saved.request_id != intent.request_id)
            }) {
                bail!("creation retry conflicts with the journaled request/provider");
            }
            let base = saved
                .map(|record| record.config.clone())
                .or_else(|| {
                    pending.map(|intent| {
                        intent
                            .prepared
                            .clone()
                            .unwrap_or_else(|| intent.requested.clone())
                    })
                })
                .or_else(|| config.computer_providers.get(&provider).cloned())
                .context("unknown computer provider")?;
            let existing = saved.is_some() || pending.is_some();
            let spec = base
                .with_create_runtime(args.runtime, existing)?
                .with_create_options(&provider, args.filesystem, args.snapshot)?
                .with_create_disk(args.disk_bytes, existing)?
                .with_create_spot(args.spot, existing)?
                .with_create_max_run_duration(args.max_run_duration_secs, existing)?
                .with_create_resources_and_requests(
                    &provider,
                    args.cpu_millis,
                    args.memory_bytes,
                    args.cpu_request_millis,
                    args.memory_request_bytes,
                    existing,
                )
                .await?;
            if existing
                && (args.cpu_request_millis.is_some()
                    || args.memory_request_bytes.is_some()
                    || args.disk_bytes.is_some())
                && let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } = &spec
            {
                let offers =
                    bruh_compute_sandbox::SandboxHost::new(provider.clone(), sandbox_host.clone())?
                        .offers()
                        .await?;
                if (args.cpu_request_millis.is_some() || args.memory_request_bytes.is_some())
                    && !offers.resource_requests
                {
                    bail!(
                        "sandbox host does not advertise resource_requests; explicit resource requests require an operator-configured resource pool"
                    );
                }
                if args.disk_bytes.is_some() && !offers.disk_size {
                    bail!(
                        "sandbox host does not advertise disk_size; explicit disk_bytes requires Firecracker disk sizing support"
                    );
                }
            }
            let record = if saved.is_none()
                && matches!(spec, bruh_computers::ConfiguredProvider::SandboxHost { .. })
            {
                // Validate overrides against prepared effective values above, but
                // retain the original journal intent when recovering its save.
                let requested = pending
                    .map(|intent| intent.requested.clone())
                    .unwrap_or(spec);
                self.reserve_prepared_creation(&id, &provider, requested, &_lock)
                    .await?
            } else {
                let path = self.path.clone();
                let name = id.clone();
                lifecycle_writer(&_lock, move || {
                    bruh_config::reserve_sandbox_with_spec(&path, &name, &provider, Some(spec))
                })
                .await?
            };
            let provider = record.config.build(&record.provider)?;
            let instance = provider.create(&record.request_id).await
                .context("creation record retained; retry create with the same name/provider to recover, or delete to reclaim it")?;
            return Ok(json!({"computer": id, "instance": instance,
                "attached": agent.target() == id,
                "next_steps": [format!("compute.attach({{computer:'{id}'}}) runs this agent's machine tools there")]}));
        }
        if lifecycle_mutation && args.provider.is_some() {
            bail!("computer lifecycle actions use the saved computer's provider; omit provider");
        }
        let _lock = if lifecycle_mutation
            || matches!(
                args.action.as_str(),
                "delete" | "mount" | "forward_port" | "snapshot"
            ) {
            Some(self.lifecycle_lock().await?)
        } else {
            None
        };
        let config = self.config().await?;
        let sandboxes = self.sandboxes().await?;
        if args.action == "delete" && !sandboxes.contains_key(&id) {
            let mut journal = self.journal().await?;
            if let Some(mut intent) = journal.creations.get(&id).cloned() {
                // A lost prepare/config acknowledgement can leave only this
                // durable identity. Recover its exact reservation before delete.
                let prepared = match intent.prepared.clone() {
                    Some(prepared) => prepared,
                    None => {
                        let prepared = intent
                            .requested
                            .clone()
                            .prepare(&intent.provider, &intent.request_id, &id)
                            .await?;
                        intent.prepared = Some(prepared.clone());
                        journal.creations.insert(id.clone(), intent.clone());
                        self.persist_journal(&journal, _lock.as_ref().unwrap())
                            .await?;
                        prepared
                    }
                };
                let provider = prepared.build(&intent.provider)?;
                provider
                    .delete(&intent.request_id)
                    .await
                    .context("deletion incomplete; pending creation identity retained for retry")?;
                self.forget_creation_intent(&id, &intent.request_id, _lock.as_ref().unwrap())
                    .await?;
                return Ok(
                    json!({"computer":id,"request_id":intent.request_id,"deleted":true,"pending_creation":true}),
                );
            }
        }
        let inventory = bruh_computers::inventory(&config.computer_providers, &sandboxes);
        let entry = inventory.get(&id).context("unknown computer")?;
        if lifecycle_mutation {
            let record = entry
                .sandbox()
                .context("lifecycle mutations require a managed sandbox")?;
            return self
                .lifecycle_mutation(
                    OperationIntent {
                        provider: record.provider.clone(),
                        definition: record.config.clone(),
                        action: args.action,
                        target: record.request_id.clone(),
                        expected_revision: args.expected_revision.unwrap(),
                    },
                    args.operation_id,
                    _lock.as_ref().unwrap(),
                )
                .await;
        }
        match args.action.as_str() {
            "forward_port" => {
                let record = entry.sandbox().context(
                    "port forwards require a managed Docker, sandbox_host or gce sandbox",
                )?;
                if let bruh_computers::ConfiguredProvider::Gce { gce } = &record.config {
                    let provider =
                        bruh_compute_gce::Gce::new(record.provider.clone(), gce.clone())?;
                    let path = self.path.clone();
                    let request = record.request_id.clone();
                    let forward = self
                        .ports
                        .gce
                        .forward(
                            &id,
                            &provider,
                            &record.request_id,
                            args.remote_port.unwrap(),
                            args.local_port.unwrap_or(0),
                            move || {
                                Ok(Box::new(bruh_compute_docker::mount::shared_lease(
                                    &path, &request,
                                )?))
                            },
                        )
                        .await?;
                    return Ok(json!({"forward":forward}));
                }
                if let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } =
                    &record.config
                {
                    let host = bruh_compute_sandbox::SandboxHost::new(
                        record.provider.clone(),
                        sandbox_host.clone(),
                    )?;
                    let forward = self
                        .ports
                        .sandbox
                        .forward(
                            &id,
                            &host,
                            &record.request_id,
                            &self.path,
                            args.remote_port.unwrap(),
                            args.local_port.unwrap_or(0),
                        )
                        .await?;
                    return Ok(json!({"forward":forward}));
                }
                let docker = bruh_compute_docker::docker::Docker::new(
                    record.provider.clone(),
                    record.config.docker()?.clone(),
                )?;
                let forward = self
                    .ports
                    .docker
                    .forward(
                        &id,
                        &docker,
                        &record.request_id,
                        &self.path,
                        args.remote_port.unwrap(),
                        args.local_port.unwrap_or(0),
                    )
                    .await?;
                Ok(json!({"forward":forward}))
            }
            "mount" => {
                let record = entry.sandbox().context(
                    "workspace mounts require a managed Docker, sandbox_host or gce sandbox",
                )?;
                if let bruh_computers::ConfiguredProvider::Gce { gce } = &record.config {
                    let provider =
                        bruh_compute_gce::Gce::new(record.provider.clone(), gce.clone())?;
                    let path = self.path.clone();
                    let request = record.request_id.clone();
                    let mounted = self
                        .mounts
                        .gce
                        .mount(
                            &id,
                            &provider,
                            &record.request_id,
                            args.mountpoint.as_deref().unwrap(),
                            args.read_only.unwrap_or(true),
                            move || {
                                Ok(Box::new((
                                    bruh_compute_docker::mount::shared_lease(&path, &request)?,
                                    bruh_compute_docker::mount::mount_slot(&path, &request)?,
                                )))
                            },
                        )
                        .await?;
                    return Ok(json!({"mount":mounted}));
                }
                if let bruh_computers::ConfiguredProvider::SandboxHost { sandbox_host } =
                    &record.config
                {
                    let host = bruh_compute_sandbox::SandboxHost::new(
                        record.provider.clone(),
                        sandbox_host.clone(),
                    )?;
                    let mounted = self
                        .mounts
                        .sandbox
                        .mount(
                            &id,
                            &host,
                            &record.request_id,
                            &self.path,
                            args.mountpoint.as_deref().unwrap(),
                            args.read_only.unwrap_or(true),
                        )
                        .await?;
                    return Ok(json!({"mount":mounted}));
                }
                let docker = bruh_compute_docker::docker::Docker::new(
                    record.provider.clone(),
                    record.config.docker()?.clone(),
                )?;
                let mounted = self
                    .mounts
                    .docker
                    .mount(
                        &id,
                        &docker,
                        &record.request_id,
                        &self.path,
                        args.mountpoint.as_deref().unwrap(),
                        args.read_only.unwrap_or(true),
                    )
                    .await?;
                Ok(json!({"mount":mounted}))
            }
            "ssh_config" => {
                let record = entry
                    .sandbox()
                    .context("ssh_config requires a managed gce sandbox")?;
                let bruh_computers::ConfiguredProvider::Gce { gce } = &record.config else {
                    bail!(
                        "ssh_config is unsupported by this backend; only gce sandboxes have a controller SSH route"
                    );
                };
                let provider = bruh_compute_gce::Gce::new(record.provider.clone(), gce.clone())?;
                let access = provider
                    .ssh_config(
                        &record.request_id,
                        &format!("bruh-{id}"),
                        &iap_proxy_command(&self.path, &record.provider)?,
                    )
                    .await?;
                Ok(json!({"computer": id, "ssh": access}))
            }
            "snapshot" => {
                let record = entry
                    .sandbox()
                    .context("snapshots require a managed sandbox with provider support")?;
                let provider = record.config.build(&record.provider)?;
                if !provider.capabilities().snapshot_connected && self.catalog.is_connected(&id) {
                    bail!(
                        "this provider requires every agent to detach before snapshotting; connected snapshots need a compatible execution service and provider configuration"
                    );
                }
                // sandbox_host and GCE capture a live sandbox in place; open
                // mounts and forwards are ordinary guest connections and may stay.
                let _lease = if matches!(
                    record.config,
                    bruh_computers::ConfiguredProvider::SandboxHost { .. }
                        | bruh_computers::ConfiguredProvider::Gce { .. }
                ) {
                    None
                } else {
                    Some(bruh_compute_docker::mount::lease(
                        &self.path,
                        &record.request_id,
                    )?)
                };
                let snapshot = provider
                    .snapshot(&record.request_id, args.snapshot.as_deref().unwrap())
                    .await?;
                Ok(json!({"computer":id,"provider":record.provider,"snapshot":snapshot}))
            }
            "inspect" => {
                if let Some(record) = entry.sandbox() {
                    let provider = record.config.build(&record.provider)?;
                    let mut result = json!({"computer": id, "instance": provider.inspect(&record.request_id).await?,
                        "capabilities":provider.capabilities(), "lifecycle_capabilities":provider.lifecycle_capabilities(),
                        "snapshot_origin":record.config.snapshot()});
                    if provider.lifecycle_capabilities().inspect_lifecycle
                        && let Some(lifecycle) =
                            provider.inspect_lifecycle(&record.request_id).await?
                    {
                        result["lifecycle"] = lifecycle;
                    }
                    Ok(result)
                } else {
                    Ok(
                        json!({"computer": self.catalog.list(agent, &inventory).into_iter().find(|e| e.id == id)}),
                    )
                }
            }
            "delete" => {
                let record = entry.sandbox().cloned().context(
                    "refusing to delete an SSH computer; remove its provider from config instead",
                )?;
                let request_id = record.request_id.clone();
                let _mount_lease =
                    bruh_compute_docker::mount::lease(&self.path, &record.request_id)?;
                // Every attached agent is refused from here on, never moved elsewhere.
                self.catalog.revoke(&id);
                let provider = record.config.build(&record.provider)?;
                provider
                    .delete(&record.request_id)
                    .await
                    .context("deletion incomplete; record retained for retry")?;
                let path = self.path.clone();
                let name = id.clone();
                lifecycle_writer(_lock.as_ref().unwrap(), move || {
                    bruh_config::forget_sandbox(&path, &name, &record)
                })
                .await?;
                self.forget_creation_intent(&id, &request_id, _lock.as_ref().unwrap())
                    .await?;
                Ok(json!({"computer": id, "deleted": true}))
            }
            _ => bail!("unknown compute action"),
        }
    }
}
#[async_trait::async_trait]
impl bruh_core::tool::Tool for ComputeTool {
    async fn run(&self, args: serde_json::Value, ctx: &bruh_core::ToolCtx) -> bruh_core::ToolOut {
        self.run_as(args, ctx, &self.catalog.root()).await
    }
}
impl ComputeTool {
    /// Run one action for `agent`: attach and detach move only that agent.
    async fn run_as(
        &self,
        args: serde_json::Value,
        ctx: &bruh_core::ToolCtx,
        agent: &bruh_computers::Attachment,
    ) -> bruh_core::ToolOut {
        // The local entry reports where the session is now, after any `:cd`.
        self.catalog.set_local_cwd(&ctx.cwd);
        match self.execute_as(args, agent).await {
            Ok(value) => bruh_core::ToolOut::ok(value.to_string()),
            Err(error) => bruh_core::ToolOut::err(bruh_core::diagnostics::model_error(&error)),
        }
    }
}

#[cfg(test)]
#[path = "computers/sandbox_host_tests.rs"]
mod sandbox_host_tests;

#[path = "computers/access.rs"]
pub mod access;

#[path = "computers/script.rs"]
mod script;

#[path = "computers/iap_proxy.rs"]
pub mod iap_proxy;

/// This binary's `compute iap-proxy` for `provider` in the config at `path`.
fn iap_proxy_command(path: &std::path::Path, provider: &str) -> Result<Vec<String>> {
    use anyhow::Context;
    let exe = std::env::current_exe().context("locate the bruh binary for the IAP ProxyCommand")?;
    let exe = exe.to_str().context("the bruh binary path must be UTF-8")?;
    // An installed binary replaced while this one runs shows as "<path> (deleted)".
    let exe = exe.strip_suffix(" (deleted)").unwrap_or(exe);
    let path = path.to_str().context("the config path must be UTF-8")?;
    Ok([
        exe,
        "compute",
        "iap-proxy",
        "--config",
        path,
        "--provider",
        provider,
    ]
    .map(String::from)
    .to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bruh_config::{Config, ConfigHub, MemoryLoader};
    use std::time::Duration;

    async fn until(mut predicate: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(3), async {
            while !predicate() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    #[test]
    fn the_catalogs_root_is_the_agents_root() {
        assert_eq!(bruh_computers::ROOT_AGENT, bruh_agents::ROOT);
    }
    #[tokio::test]
    async fn watchers_are_told_each_remote_agents_computer_and_never_local() {
        use bruh_web::proto::bruh::web::v1::execution_target::Connection;
        struct Here;
        #[async_trait::async_trait]
        impl bruh_computers::Connector for Here {
            async fn connect(&self) -> Result<bruh_computers::Connected> {
                Ok(bruh_computers::Connected {
                    computer: Arc::new(bruh_core::computer::Local),
                    cwd: "/workspace".into(),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &bruh_core::Registry::new(),
            dir.path().into(),
            true,
        )
        .unwrap();
        let execution = Execution::of(Some(catalog.clone())).unwrap();
        let worker = catalog.agent("worker");
        assert!(execution.targets().is_empty());
        let changes = execution.subscribe();
        catalog
            .attach(
                &worker,
                "devbox",
                bruh_computers::ComputerConfig {
                    endpoint: "sandbox_host devbox".into(),
                    working_directory: "/workspace".into(),
                    identity: None,
                    connector: Arc::new(Here),
                },
            )
            .await
            .unwrap();
        assert!(changes.has_changed().unwrap());
        let targets = execution.targets();
        assert_eq!(targets.len(), 1, "{targets:?}");
        let devbox = &targets["worker"];
        assert_eq!(
            (
                devbox.computer.as_str(),
                devbox.endpoint.as_str(),
                devbox.cwd.as_str()
            ),
            ("devbox", "sandbox_host devbox", "/workspace")
        );
        assert_eq!(
            devbox.connection.as_known(),
            Some(Connection::CONNECTION_CONNECTED)
        );
        catalog.revoke("devbox");
        assert_eq!(
            execution.targets()["worker"].connection.as_known(),
            Some(Connection::CONNECTION_DISCONNECTED)
        );
        catalog.detach(&worker).unwrap();
        assert!(execution.targets().is_empty());
    }
    #[tokio::test]
    async fn lifecycle_lock_waiting_is_cancellable_and_discovery_is_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "computer_providers:\n  fixture:\n    docker: {context: offline}\n",
        )
        .unwrap();
        let registry = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &registry,
            dir.path().into(),
            true,
        )
        .unwrap();
        let tool = Arc::new(ComputeTool {
            catalog: catalog.clone(),
            path,
            mounts: Default::default(),
            ports: Default::default(),
        });
        let definition = tool.definition();
        let list = tool
            .execute(serde_json::json!({"action":"list"}))
            .await
            .unwrap();
        assert_eq!(list["computers"][0]["id"], "local");
        let providers = tool
            .execute(serde_json::json!({"action":"providers"}))
            .await
            .unwrap();
        assert_eq!(
            providers["providers"]["fixture"]["docker"]["context"],
            "offline"
        );
        tool.execute(serde_json::json!({"action":"detach"}))
            .await
            .unwrap();
        assert!(
            tool.execute(serde_json::json!({"action":"detach","computer":"local"}))
                .await
                .is_err()
        );
        let error = tool
            .execute(serde_json::json!({"action":"attach","computer":"missing"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unknown computer"), "{error}");
        tool.execute(serde_json::json!({"action":"attach","computer":"local"}))
            .await
            .unwrap();
        assert_eq!(catalog.root().target(), "local");
        assert_eq!(list["computers"][0]["attached"], true);
        assert_eq!(definition.parameters, tool.definition().parameters);
        let held = tool.lifecycle_lock().await.unwrap();
        let waiting = {
            let tool = tool.clone();
            tokio::spawn(async move { tool.lifecycle_lock().await })
        };
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!waiting.is_finished());
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), tool.lifecycle_lock())
            .await
            .unwrap()
            .unwrap();
    }
    #[tokio::test]
    async fn substrate_discovery_and_guards_do_not_contact_the_network() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let substrate = json!({"api_url":"https://api.invalid", "gateway_url":"https://actors.invalid",
            "atespace":"bruh", "template":"dev", "api_token_file":"/private/api", "sandbox_token_file":"/private/execution"});
        let provider: bruh_computers::ConfiguredProvider =
            serde_json::from_value(json!({"substrate":substrate})).unwrap();
        bruh_config::save_computer_provider(&path, "test", &provider).unwrap();
        let registry = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &registry,
            dir.path().into(),
            true,
        )
        .unwrap();
        let tool = ComputeTool {
            catalog,
            path: path.clone(),
            mounts: Default::default(),
            ports: Default::default(),
        };
        let schema = tool.definition().parameters;
        let providers = tool.execute(json!({"action":"providers"})).await.unwrap();
        assert_eq!(
            providers["providers"]["test"]["substrate"]["api_url"],
            "https://api.invalid"
        );
        assert_eq!(
            providers["providers"]["test"]["capabilities"]["snapshot"],
            true
        );
        assert!(tool.execute(json!({"action":"provider_add","provider":"test","substrate":substrate,"context":"mixed"})).await.is_err());
        let origin = "substrate:bruh:bruh-9f86d081884c-base:00000000-0000-0000-0000-000000000001";
        let spec = provider
            .with_create_options("test", None, Some(origin.into()))
            .unwrap();
        bruh_config::reserve_sandbox_with_spec(&path, "dev", "test", Some(spec)).unwrap();
        for args in [
            json!({"action":"mount","computer":"dev","mountpoint":dir.path().join("mount")}),
            json!({"action":"forward_port","computer":"dev","remote_port":8080}),
            json!({"action":"ssh_config","computer":"dev"}),
        ] {
            assert!(
                format!("{:#}", tool.execute(args).await.unwrap_err())
                    .contains("unsupported by this backend")
            );
        }
        let error = tool
            .execute(json!({"action":"delete_snapshot","provider":"test","snapshot":origin}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("referenced by saved sandboxes"));
        assert_eq!(
            tool.execute(json!({"action":"provider_remove","provider":"test"}))
                .await
                .unwrap()["status"],
            "blocked"
        );
        assert_eq!(schema, tool.definition().parameters);
    }

    // Its mount case needs workspace mounts, which are Linux-only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn gce_discovery_and_guards_do_not_contact_the_network() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let gce = json!({"project":"proj", "zone":"us-central1-a", "image":"projects/proj/global/images/family/bruh",
            "ssh_private_key_file":"/private/id_ed25519"});
        let provider: bruh_computers::ConfiguredProvider =
            serde_json::from_value(json!({"gce":gce})).unwrap();
        bruh_config::save_computer_provider(&path, "test", &provider).unwrap();
        let registry = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &registry,
            dir.path().into(),
            true,
        )
        .unwrap();
        let tool = ComputeTool {
            catalog,
            path: path.clone(),
            mounts: Default::default(),
            ports: Default::default(),
        };
        let schema = tool.definition().parameters;
        assert_eq!(schema["properties"]["spot"]["type"], "boolean");
        assert!(
            schema["properties"]["gce"]["properties"]
                .get("ssh_private_key_file")
                .is_some()
        );
        let providers = tool.execute(json!({"action":"providers"})).await.unwrap();
        assert_eq!(providers["providers"]["test"]["gce"]["project"], "proj");
        for args in [
            json!({"action":"provider_add","provider":"test","gce":gce,"context":"mixed"}),
            json!({"action":"provider_add","provider":"test","gce":gce,"substrate":{}}),
            json!({"action":"provider_add","provider":"test","gce":gce,"sandbox_host":{}}),
            json!({"action":"provider_add","provider":"test","gce":gce,"filesystem":{"type":"volume"}}),
            json!({"action":"provider_add","provider":"other","gce":{"project":"proj","zone":"z","image":"i",
                "ssh_private_key_file":"/k","snapshot":"gce:proj:x:1"}}),
            json!({"action":"provider_add","provider":"other","gce":{"project":"proj","zone":"z","image":"i",
                "ssh_private_key_file":"/k","cpu_millis":2000}}),
            json!({"action":"list","gce":gce}),
            json!({"action":"list","spot":true}),
            json!({"action":"list","max_run_duration_secs":300}),
            json!({"action":"create","computer":"dev","provider":"test","filesystem":{"type":"volume"}}),
        ] {
            assert!(tool.execute(args).await.is_err());
        }
        let docker: bruh_computers::ConfiguredProvider =
            serde_json::from_value(json!({"docker":{"context":"remote"}})).unwrap();
        bruh_config::save_computer_provider(&path, "docker", &docker).unwrap();
        let error = tool
            .execute(json!({"action":"create","computer":"dev","provider":"docker","spot":true}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("spot is only supported by gce"));
        let origin = "gce:proj:bruh-9f86d081884c-s-0123456789abcdef0123456789abcdef:123";
        let spec = provider
            .with_create_options("test", None, Some(origin.into()))
            .unwrap()
            .with_create_spot(Some(true), false)
            .unwrap();
        let saved =
            bruh_config::reserve_sandbox_with_spec(&path, "dev", "test", Some(spec)).unwrap();
        let deleting = bruh_compute_docker::mount::lease(&path, &saved.request_id).unwrap();
        for (args, message) in [
            (
                json!({"action":"mount","computer":"dev","mountpoint":dir.path().join("mount")}),
                "active mount/port-forward or lifecycle lease",
            ),
            (
                json!({"action":"forward_port","computer":"dev","remote_port":8080}),
                "active mount/port-forward or lifecycle lease",
            ),
            (
                json!({"action":"unmount","computer":"dev"}),
                "no mount owned by this session",
            ),
            (
                json!({"action":"unforward_port","computer":"dev","local_port":8080}),
                "no port forward owned by this session",
            ),
            (
                json!({"action":"create","computer":"dev","provider":"test","spot":false}),
                "spot conflicts with the saved creation spec",
            ),
            (
                json!({"action":"create","computer":"dev","provider":"test","max_run_duration_secs":300}),
                "max_run_duration_secs conflicts with the saved creation spec",
            ),
            (
                json!({"action":"delete_snapshot","provider":"test","snapshot":origin}),
                "referenced by saved sandboxes",
            ),
        ] {
            let error = tool.execute(args).await.unwrap_err();
            assert!(format!("{error:#}").contains(message), "{error:#}");
        }
        drop(deleting);
        assert_eq!(
            tool.execute(json!({"action":"provider_remove","provider":"test"}))
                .await
                .unwrap()["status"],
            "blocked"
        );
        assert_eq!(schema, tool.definition().parameters);
    }

    #[tokio::test]
    async fn provider_tool_validates_arguments_and_refuses_referenced_removal() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        std::fs::write(
            &path,
            "computer_providers:\n  fixture:\n    docker: {context: offline}\n",
        )
        .unwrap();
        let registry = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &registry,
            dir.path().into(),
            true,
        )
        .unwrap();
        let tool = ComputeTool {
            catalog,
            path: path.clone(),
            mounts: Default::default(),
            ports: Default::default(),
        };
        let schema = tool.definition().parameters;
        for args in [
            json!({"action":"snapshot","computer":"dev"}),
            json!({"action":"delete_snapshot","provider":"fixture"}),
            json!({"action":"list_snapshots","provider":"fixture","computer":"dev"}),
            json!({"action":"list_snapshots","provider":"missing"}),
            json!({"action":"list","snapshot":"base"}),
            json!({"action":"list","filesystem":{"type":"image"}}),
            json!({"action":"list","cpu_millis":1000}),
            json!({"action":"provider_add","provider":"new","context":"offline","memory_bytes":1024}),
            json!({"action":"create","computer":"dev","provider":"fixture","snapshot":"mutable:tag"}),
            json!({"action":"mount","computer":"dev"}),
            json!({"action":"list","read_only":false}),
            json!({"action":"forward_port","computer":"dev","remote_port":0}),
            json!({"action":"forward_port","computer":"dev","remote_port":65536}),
            json!({"action":"unforward_port","computer":"dev","local_port":0}),
            json!({"action":"unforward_port","computer":"dev","local_port":3000,"remote_port":3000}),
            json!({"action":"list","remote_port":3000}),
            json!({"action":"create","computer":"dev","provider":"fixture","privileged":true}),
            json!({"action":"list","dind":false}),
            json!({"action":"provider_add","provider":"new","context":"offline","dind":true}),
            json!({"action":"provider_add","provider":"fixture","privileged":true}),
            json!({"action":"provider_add","provider":"fixture","host":"host","context":"ctx"}),
            json!({"action":"provider_add","provider":"new"}),
            json!({"action":"provider_add","provider":"fixture","context":"different"}),
            json!({"action":"provider_add","provider":"fixture","image":"different"}),
            json!({"action":"provider_check","computer":"fixture"}),
            json!({"action":"provider_check","provider":"missing"}),
            json!({"action":"provider_remove","provider":"fixture","host":"host"}),
            json!({"action":"create","computer":"dev","provider":"fixture","context":"ctx"}),
        ] {
            assert!(tool.execute(args.clone()).await.is_err(), "{args}");
        }
        let saved = bruh_config::reserve_sandbox(&path, "dev", "fixture").unwrap();
        let held = bruh_compute_docker::mount::lease(&path, &saved.request_id).unwrap();
        let error = tool
            .execute(json!({"action":"delete","computer":"dev"}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("lease"));
        let error = tool
            .execute(json!({"action":"snapshot","computer":"dev","snapshot":"base"}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("lease"));
        assert!(
            bruh_config::load_sandboxes(&path)
                .unwrap()
                .contains_key("dev")
        );
        drop(held);
        let error = tool
            .execute(json!({"action":"snapshot","computer":"dev","snapshot":"base"}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("requires filesystem type image"));
        // An unprovisioned saved origin also blocks deletion; no Docker call is needed.
        let snapshot = format!("sha256:{}", "a".repeat(64));
        let prepared = bruh_compute_docker::docker::Docker::new(
            "fixture".into(),
            saved.config.docker().unwrap().clone(),
        )
        .unwrap()
        .with_create_options(None, Some(snapshot.clone()))
        .unwrap();
        let failed = bruh_config::reserve_sandbox_with_spec(
            &path,
            "failed",
            "fixture",
            Some(bruh_computers::ConfiguredProvider::Docker {
                docker: prepared.config,
            }),
        )
        .unwrap();
        let error = tool
            .execute(json!({"action":"delete_snapshot","provider":"fixture","snapshot":snapshot}))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("referenced"));
        bruh_config::forget_sandbox(&path, "failed", &failed).unwrap();
        let blocked = tool
            .execute(json!({"action":"provider_remove","provider":"fixture"}))
            .await
            .unwrap();
        assert_eq!(blocked["status"], "blocked");
        assert_eq!(blocked["computers"], json!(["dev"]));
        assert!(
            bruh_config::load(&path)
                .unwrap()
                .computer_providers
                .contains_key("fixture")
        );
        bruh_config::forget_sandbox(&path, "dev", &saved).unwrap();
        for _ in 0..2 {
            let result = tool
                .execute(json!({"action":"provider_remove","provider":"fixture"}))
                .await
                .unwrap();
            assert_eq!(result["status"], "removed");
            assert_eq!(result["contexts_and_keys_retained"], true);
            assert_eq!(result["remote_resources_untouched"], true);
        }
        assert!(
            bruh_config::load(&path)
                .unwrap()
                .computer_providers
                .is_empty()
        );
        assert_eq!(tool.definition().parameters, schema);
    }

    #[tokio::test]
    async fn shared_config_hub_revokes_changed_ssh_providers_and_retains_last_good_value() {
        struct Fixture;
        #[async_trait::async_trait]
        impl bruh_computers::Connector for Fixture {
            async fn connect(&self) -> Result<bruh_computers::Connected> {
                Ok(bruh_computers::Connected {
                    computer: Arc::new(bruh_core::computer::Local),
                    cwd: "/".into(),
                })
            }
        }
        async fn attach(catalog: &bruh_computers::Catalog, ssh: &bruh_computers::ssh::SshConfig) {
            let spec = bruh_computers::ComputerSpec::Ssh(ssh.clone());
            let config = bruh_computers::ComputerConfig {
                connector: Arc::new(Fixture),
                ..spec.config()
            };
            // Until the runtime has applied this provider, the attach is refused.
            tokio::time::timeout(Duration::from_secs(3), async {
                while catalog
                    .attach(&catalog.root(), "my-comp", config.clone())
                    .await
                    .is_err()
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        let loader = MemoryLoader::new(Config::default());
        let hub = ConfigHub::start_validated(loader.clone(), bruh_config::validate)
            .await
            .unwrap();
        let registry = bruh_core::Registry::new();
        let catalog = bruh_computers::Catalog::new(
            &bruh_core::tools::builtin(),
            &registry,
            "/local".into(),
            true,
        )
        .unwrap();
        let mut runtime = Runtime::start(catalog.clone(), hub.handle());
        runtime.settle().await;
        let mut ssh = bruh_computers::ssh::SshConfig::destination("user@offline.invalid").unwrap();
        let provider = |ssh: &bruh_computers::ssh::SshConfig| {
            let mut config = Config::default();
            config.computer_providers.insert(
                "my-comp".into(),
                bruh_computers::ConfiguredProvider::Ssh { ssh: ssh.clone() },
            );
            config
        };
        loader.publish(provider(&ssh));
        attach(&catalog, &ssh).await;
        assert!(catalog.is_connected("my-comp"));
        ssh.cwd = Some("/changed".into());
        loader.publish(provider(&ssh));
        until(|| !catalog.is_connected("my-comp")).await;
        attach(&catalog, &ssh).await;
        let mut invalid = ssh.clone();
        invalid.cwd = Some("relative".into());
        let mut diagnostics = hub.handle().diagnostics();
        loader.publish(provider(&invalid));
        tokio::time::timeout(Duration::from_secs(3), diagnostics.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            catalog.is_connected("my-comp"),
            "invalid config keeps the last good value"
        );
        loader.publish(Config::default());
        until(|| !catalog.is_connected("my-comp")).await;
        let old = registry.get("read").unwrap();
        runtime.close().await;
        assert!(registry.get("read").is_none());
        assert!(
            matches!(old.run(serde_json::json!({"path":"anything"}), &bruh_core::ToolCtx { cwd: "/".into() }).await,
            bruh_core::ToolOut::Done(done) if done.is_error)
        );
        hub.close().await;
    }
}
