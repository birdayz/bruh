//! Rootful, allowlisted runsc execution. Image code is only ever executed by
//! runsc, never by a host shell. Durable admission and lifecycle intent belong to
//! hostd: callers fence an incarnation (close admission, Hold the guest) before
//! stop and before a lifecycle pause. The one unfenced pause is a live
//! snapshot's freeze: `pause`, snapshot the working set, `resume`, serialized
//! with that sandbox's effects on an independent Host fork, without holding the
//! global Host mutex across awaits. Admission stays open (calls stall, nothing
//! is refused or held); its caller must resume on every path.
//!
//! Every profile uses the gofer (`directfs=false`), no second writable overlay
//! and the flags in `command_with`, which no caller can change. Per incarnation,
//! hostd chooses one of three profiles, each gated by the host config
//! (README "Networking", "Docker inside a sandbox"):
//!
//! - `runsc-gofer-none-v1`: `--network=none`, init as UID 1000 without
//!   capabilities.
//! - `runsc-gofer-sandbox-v1` (FULL): `--network=sandbox` in a namespace the
//!   host prepared, the DNS settings bind-mounted read-only.
//! - `runsc-gofer-docker-v1` (FULL with a Docker engine): additionally
//!   `--net-raw` and `--allow-packet-socket-write`, init as root inside gVisor
//!   with Docker's capability set, gVisor's cgroups and a tmpfs `/run`.
//!
//! A delegated cgroup-v2 subtree is mandatory.
//! Detached sentries/gofers are adopted by this process as a child subreaper;
//! teardown kills the identity-checked cgroup and reaps only its captured pidfds,
//! never `waitpid(-1)` (which would steal unrelated Tokio children). gVisor's
//! fd-parking helper is adopted too but lives outside that cgroup: launch
//! claims it by name as a pidfd, and teardown reaps it once the sandbox is
//! gone (`capture_sidecars`).

use crate::backend::{IdentityMismatch, RuntimeExit, RuntimeObservation};
use crate::network::Attachment;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex as StdMutex, Weak},
    time::Duration,
};
use tokio::{
    process::{Child, Command},
    sync::{Mutex, broadcast},
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

pub const RUNSC_VERSION: &str = "release-20261026.0";
pub const SECURITY_PROFILE: &str = "runsc-gofer-none-v1";
pub const SECURITY_PROFILE_FULL: &str = "runsc-gofer-sandbox-v1";
pub const SECURITY_PROFILE_DOCKER: &str = "runsc-gofer-docker-v1";

fn none_profile() -> String {
    SECURITY_PROFILE.into()
}
pub const DEFAULT_CPU_MILLIS: u32 = 1000;
pub const DEFAULT_MEMORY_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const CGROUP2_MAGIC: libc::c_long = 0x6367_7270;
/// The guest daemon's file name in the sealed asset directory, which is
/// mounted read-only at /opt/bruh.
pub(crate) const GUESTD_NAME: &str = "bruh-sandbox-guestd";
const GUESTD: &str = "/opt/bruh/bruh-sandbox-guestd";
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest the runtime's part of a live snapshot's freeze can last:
/// `pause` (its command, then a state check that may also list), after a
/// failed pause `recover_pause`'s state check, and `resume`'s command, each
/// bounded by `COMMAND_TIMEOUT`. A freeze ends by the end of `resume`, or it
/// failed (the sandbox then requires recovery).
pub const FREEZE_COMMANDS: Duration = Duration::from_secs(6 * COMMAND_TIMEOUT.as_secs());
pub(crate) const TERM_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const KILL_TIMEOUT: Duration = Duration::from_secs(5);
/// gVisor's fd-parking helper as the kernel names it (`comm`: the executable's
/// name cut to 15 bytes). `runsc run` starts it in its own cgroup, which is
/// hostd's and not the sandbox's, and exits, so this subreaper adopts it. It
/// holds a pidfd of the sentry and exits after it.
const FD_PARKING: &str = "runsc-fd-parkin";
const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// guestd waits up to 60 s for dockerd; its failure is reported first.
pub(crate) const DOCKER_READY_TIMEOUT: Duration = Duration::from_secs(90);
/// The capabilities gVisor's Docker-in-gVisor guide grants, inside the sandbox.
const DOCKER_CAPABILITIES: [&str; 17] = [
    "CAP_AUDIT_WRITE",
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_MKNOD",
    "CAP_NET_ADMIN",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_RAW",
    "CAP_SETFCAP",
    "CAP_SETGID",
    "CAP_SETPCAP",
    "CAP_SETUID",
    "CAP_SYS_ADMIN",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
];

/// runsc flags that differ per incarnation, for its `run`.
#[derive(Clone, Copy, Default)]
struct RunFlags {
    full_network: bool,
    docker: bool,
}
/// While awaiting readiness, re-check the cgroup and ask runsc whether the
/// container is still running this often (sentry exit wakes the wait at once).
const READY_STATE_INTERVAL: Duration = Duration::from_millis(100);
const PID_FILE: &str = "sandbox.pid";
/// A FULL incarnation's DNS settings, bind-mounted at /etc/resolv.conf.
const RESOLV_CONF: &str = "resolv.conf";
/// Disk-backed, incarnation-owned /tmp; deliberately outside the rootfs.
const TEMPORARY: &str = "tmp";
/// Host descriptor in the runsc child and guest descriptor in init for the
/// readiness pipe's write end (`runsc --pass-fd 3:3`).
const READY_FD: i32 = 3;
const OUTPUT_LIMIT: usize = 1024 * 1024;
const ASSET_LIMIT: u64 = 128 * 1024 * 1024;
const CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub runsc: PathBuf,
    pub state_dir: PathBuf,
    pub bundles_dir: PathBuf,
    pub assets_dir: PathBuf,
    /// The static `bruh-sandbox-guestd` to seal into the asset directory.
    pub guestd: PathBuf,
    /// An already delegated, empty, controller-enabled cgroup-v2 subtree.
    /// This is a host path, NOT an OCI cgroupsPath (which is cgroup-root relative).
    pub cgroup_parent: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeResources {
    /// None selects the bounded provider default, not unlimited CPU.
    pub cpu_millis: Option<u32>,
    /// None selects the bounded provider default, not unlimited memory.
    pub memory_bytes: Option<u64>,
    /// Firecracker root disk capacity; None preserves an existing disk's size.
    /// runsc does not support an explicit disk capacity.
    #[serde(default)]
    pub disk_bytes: Option<u64>,
    pub pids_limit: u32,
    #[serde(default)]
    pub cpu_request_millis: u32,
    #[serde(default)]
    pub memory_request_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RuntimeHandle {
    pub id: String,
    pub bundle: PathBuf,
    pub cgroup: PathBuf,
    pub asset_id: String,
    pub bundle_inode: u64,
    pub cgroup_inode: u64,
    /// Which security profile it runs (module doc).
    #[serde(default = "none_profile")]
    pub profile: String,
}

struct Inner {
    config: RuntimeConfig,
    asset_id: String,
    _lock: File,
    operations: OperationLocks,
    /// pidfds pin process identity across exit/PID reuse. Recovery also captures
    /// the current cgroup members before signalling anything.
    reapers: StdMutex<BTreeMap<String, Vec<OwnedFd>>>,
    /// Adopted helpers outside an incarnation's cgroup (`FD_PARKING`), claimed
    /// at launch and reaped by `stop` after the cgroup's processes.
    sidecars: StdMutex<BTreeMap<String, Vec<Sidecar>>>,
    verified: StdMutex<Verified>,
    /// Runtimes `stop` proved gone (no runsc state, no cgroup) under the
    /// operation lock. Incarnations are never reused, and only this service
    /// drives runsc on its exclusively locked state root, so `delete` may trust
    /// this instead of asking runsc again.
    stopped: StdMutex<BTreeSet<String>>,
    /// Runtimes last proven running by `launch` or `resume`; cleared before
    /// any pause or stop.
    running: StdMutex<BTreeSet<String>>,
    watches: StdMutex<BTreeMap<String, ExitWatch>>,
    exits: broadcast::Sender<RuntimeExit>,
    #[cfg(test)]
    observation_fixture: Option<Arc<ObservationFixture>>,
}

/// Trusted files whose full verification is cached by `Stamp`.
#[derive(Default)]
struct Verified {
    runsc: Option<Stamp>,
    asset: Option<Stamp>,
}

#[derive(Clone)]
pub struct Runtime {
    inner: Arc<Inner>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    cpu_millis: u32,
    memory_bytes: u64,
    pids: u32,
    cpu_request_millis: u32,
    memory_request_bytes: u64,
}
impl RuntimeResources {
    pub fn effective_cpu_request(&self) -> u32 {
        if self.cpu_request_millis == 0 {
            self.cpu_millis.unwrap_or(DEFAULT_CPU_MILLIS)
        } else {
            self.cpu_request_millis
        }
    }
    pub fn effective_memory_request(&self) -> u64 {
        if self.memory_request_bytes == 0 {
            self.memory_bytes.unwrap_or(DEFAULT_MEMORY_BYTES)
        } else {
            self.memory_request_bytes
        }
    }
    fn limits(&self) -> Result<Limits> {
        ensure!(
            self.disk_bytes.is_none(),
            "runsc does not support disk_bytes"
        );
        let limits = Limits {
            cpu_millis: self.cpu_millis.unwrap_or(DEFAULT_CPU_MILLIS),
            memory_bytes: self.memory_bytes.unwrap_or(DEFAULT_MEMORY_BYTES),
            pids: self.pids_limit,
            cpu_request_millis: self.effective_cpu_request(),
            memory_request_bytes: self.effective_memory_request(),
        };
        ensure!(limits.cpu_millis > 0, "CPU limit must be positive");
        ensure!(
            (16 * 1024 * 1024..=i64::MAX as u64).contains(&limits.memory_bytes),
            "memory limit must be at least 16 MiB and fit in signed OCI limits"
        );
        ensure!(limits.pids > 0, "PID limit must be positive");
        ensure!(
            limits.cpu_request_millis > 0 && limits.cpu_request_millis <= limits.cpu_millis,
            "CPU request must not exceed limit"
        );
        ensure!(
            limits.memory_request_bytes > 0 && limits.memory_request_bytes <= limits.memory_bytes,
            "memory request must not exceed limit"
        );
        Ok(limits)
    }
}

impl Runtime {
    /// Constructed only by the privileged service, after delegation setup. This
    /// validates trusted host paths, seals a content-addressed static asset, and
    /// takes an exclusive runtime-state lock. No image code is run here.
    pub fn new(mut config: RuntimeConfig) -> Result<Self> {
        require_root()?;
        // A distribution-installed runsc symlink is allowed; execute only its
        // resolved, root-controlled target, with a scrubbed host environment.
        config.runsc = fs::canonicalize(&config.runsc).context("resolve installed runsc")?;
        trusted_file(&config.runsc, true)?;
        validate_sidecars(&config.runsc)?;
        for directory in [&config.state_dir, &config.bundles_dir, &config.assets_dir] {
            private_directory(directory)?;
        }
        ensure!(
            config.state_dir != config.bundles_dir
                && config.state_dir != config.assets_dir
                && config.bundles_dir != config.assets_dir,
            "runtime state, bundles, and assets need distinct directories"
        );
        validate_cgroup_parent(&config.cgroup_parent)?;
        let lock = lock_state(&config.state_dir)?;
        let asset_id = install_asset(&config.guestd, &config.assets_dir)?;
        // Child adoption is process-wide and intentionally never undone while
        // runtimes may still exist. Tokio remains responsible for its own CLIs.
        ensure!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0,
            "enable runtime child subreaper: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                asset_id,
                _lock: lock,
                operations: OperationLocks::default(),
                reapers: StdMutex::new(BTreeMap::new()),
                sidecars: StdMutex::new(BTreeMap::new()),
                verified: StdMutex::new(Verified::default()),
                stopped: StdMutex::new(BTreeSet::new()),
                running: StdMutex::new(BTreeSet::new()),
                watches: StdMutex::default(),
                exits: broadcast::channel(128).0,
                #[cfg(test)]
                observation_fixture: None,
            }),
        })
    }

    #[cfg(test)]
    fn for_test(config: RuntimeConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                config,
                asset_id: "0".repeat(64),
                _lock: tempfile::tempfile().unwrap(),
                operations: OperationLocks::default(),
                reapers: StdMutex::new(BTreeMap::new()),
                sidecars: StdMutex::new(BTreeMap::new()),
                verified: StdMutex::new(Verified::default()),
                stopped: StdMutex::new(BTreeSet::new()),
                running: StdMutex::new(BTreeSet::new()),
                watches: StdMutex::default(),
                exits: broadcast::channel(128).0,
                #[cfg(test)]
                observation_fixture: None,
            }),
        }
    }

    /// Probe the real host, never part of the ordinary offline test suite.
    pub async fn check(&self) -> Result<()> {
        let _operation = self.inner.operations.lock("").await;
        validate_cgroup_parent(&self.inner.config.cgroup_parent)?;
        validate_sidecars(&self.inner.config.runsc)?;
        let asset = verify_asset_stamped(&self.asset_path(), &self.inner.asset_id, None)?;
        self.inner.verified.lock().unwrap().asset = Some(asset);
        self.verify_version(true).await?;
        let probe = self
            .inner
            .config
            .cgroup_parent
            .join(format!("bruh-probe-{}", Uuid::new_v4()));
        let limits = RuntimeResources {
            cpu_millis: None,
            memory_bytes: None,
            disk_bytes: None,
            pids_limit: 512,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        }
        .limits()?;
        fs::create_dir(&probe).context("create cgroup delegation probe")?;
        let result = configure_cgroup(&probe, limits).and_then(|()| verify_limits(&probe, limits));
        let cleanup = fs::remove_dir(&probe).context("remove cgroup delegation probe");
        result?;
        cleanup?;
        Ok(())
    }

    /// The caller persists the incarnation before calling. An error after bundle
    /// creation retains that identity for recovery; it must not be interpreted as
    /// rollback. Never pass a still-running/shared rootfs here.
    pub async fn launch(
        &self,
        incarnation: &str,
        rootfs: &Path,
        resources: &RuntimeResources,
        image_env: &[String],
        network: Option<&Attachment>,
        docker: Option<u64>,
    ) -> Result<RuntimeHandle> {
        self.launch_timed(
            incarnation,
            rootfs,
            resources,
            image_env,
            network,
            docker,
            &mut Steps::default(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch_timed(
        &self,
        incarnation: &str,
        rootfs: &Path,
        resources: &RuntimeResources,
        image_env: &[String],
        network: Option<&Attachment>,
        docker: Option<u64>,
        steps: &mut Steps,
    ) -> Result<RuntimeHandle> {
        validate_id(incarnation)?;
        ensure!(
            docker.is_none() || network.is_some(),
            "a Docker engine needs NETWORK_MODE_FULL"
        );
        if let Some(bytes) = docker {
            ensure!(
                bytes == 0 || bytes <= resources.limits()?.memory_bytes,
                "RAM-backed Docker storage must be within the memory limit"
            );
        }
        if let Some(network) = network {
            ensure!(
                network.netns == crate::network::netns_path(incarnation),
                "network namespace does not belong to incarnation {incarnation}"
            );
        }
        let limits = resources.limits()?;
        let _operation = self.inner.operations.lock(incarnation).await;
        validate_cgroup_parent(&self.inner.config.cgroup_parent)?;
        self.verify_asset_cached()?;
        steps.mark("validate parent+asset");
        self.verify_version(false).await?;
        steps.mark("version");
        let root = open_directory(rootfs)?;
        let identity = workload_identity(&root)?;
        let environment = environment(image_env, &identity)?;
        prepare_rootfs(&root, &identity)?;
        steps.mark("prepare_rootfs");
        let bundle = self.bundle(incarnation);
        let cgroup = self.cgroup(incarnation);
        for parent in crate::resources::cgroup_parents(&self.inner.config.cgroup_parent) {
            ensure!(
                !parent.join(format!("bruh-{incarnation}")).try_exists()?,
                "incarnation cgroup already exists in original or pool placement"
            );
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&bundle)
            .with_context(|| {
                format!(
                    "reserve new runtime bundle {} (incarnations are not reused)",
                    bundle.display()
                )
            })?;
        fs::create_dir(&cgroup).with_context(|| {
            format!(
                "create runtime {incarnation} cgroup; retained bundle {}",
                bundle.display()
            )
        })?;
        let handle = RuntimeHandle {
            id: incarnation.into(),
            bundle: bundle.clone(),
            cgroup: cgroup.clone(),
            asset_id: self.inner.asset_id.clone(),
            bundle_inode: fs::symlink_metadata(&bundle)?.ino(),
            cgroup_inode: fs::symlink_metadata(&cgroup)?.ino(),
            profile: match (network.is_some(), docker.is_some()) {
                (_, true) => SECURITY_PROFILE_DOCKER,
                (true, false) => SECURITY_PROFILE_FULL,
                (false, false) => SECURITY_PROFILE,
            }
            .into(),
        };
        // Bundle files are deliberately not fsynced: a runtime never outlives the
        // host's boot (or hostd's delegated cgroup), so after a crash that loses
        // page cache nothing they describe can be alive. Recovery classifies an
        // undecodable identity as torn; see `unfinished_reservation`.
        write_json(
            &bundle.join("identity.json"),
            &serde_json::to_value(&handle)?,
        )?;
        steps.mark("identity");
        let before = last_pid();
        let result = async {
            configure_cgroup(&cgroup, limits)?;
            steps.mark("cgroup");
            let resolv = bundle.join(RESOLV_CONF);
            if let Some(network) = network {
                // Root-owned and outside the rootfs: bind-mounted read-only,
                // so DNS settings never become part of a checkpoint.
                write_file(&resolv, network.resolv_conf.as_bytes(), 0o644)?;
            }
            let temporary = bundle.join(TEMPORARY);
            fs::create_dir(&temporary).context("create incarnation temporary directory")?;
            fs::set_permissions(&temporary, fs::Permissions::from_mode(0o1777))?;
            let spec = oci_spec(
                incarnation,
                rootfs,
                &self.asset_path(),
                &temporary,
                &oci_cgroup_path(&cgroup)?,
                limits,
                environment,
                network.map(|n| (n.netns.as_path(), resolv.as_path())),
                docker,
            );
            write_json(&bundle.join("config.json"), &spec)?;
            write_json(
                &bundle.join("bridge.json"),
                &guest_process(
                    vec![
                        GUESTD.into(),
                        "connect".into(),
                        bruh_sandbox_api::GUEST_SOCKET.into(),
                    ],
                    base_environment(),
                ),
            )?;
            steps.mark("bundle files");
            // One `runsc run --detach` replaces create + start + state. Capture
            // whatever it left in the cgroup even when it failed.
            let flags = RunFlags {
                full_network: network.is_some(),
                docker: docker.is_some(),
            };
            let ran = self.create(&bundle, incarnation, flags).await;
            self.capture_reapers(incarnation, &cgroup)?;
            // runsc started its helper in this service's own cgroup.
            self.capture_sidecars(incarnation, &own_cgroup_pids()?)?;
            let ready = ran?;
            steps.mark("runsc run");
            verify_limits(&cgroup, limits)?;
            let sentry = self.sentry(incarnation, &bundle, &cgroup)?;
            steps.mark("verify sentry");
            let limit = if docker.is_some() {
                DOCKER_READY_TIMEOUT
            } else {
                READY_TIMEOUT
            };
            self.await_ready(incarnation, &cgroup, &sentry, ready, limit)
                .await?;
            steps.mark("ready");
            self.watch_exit(&handle, sentry)?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            // A failed launch's helper may have exited already, which takes it
            // out of its cgroup: look at every process started since.
            if let Err(error) =
                pids_since(before).and_then(|pids| self.capture_sidecars(incarnation, &pids))
            {
                eprintln!("runtime {incarnation}: capture runsc helpers: {error:#}");
            }
        }
        result.with_context(|| {
            format!("launch runtime {incarnation}; bundle and cgroup retained for fenced recovery")
        })?;
        self.inner
            .running
            .lock()
            .unwrap()
            .insert(incarnation.into());
        Ok(handle)
    }

    fn verify_asset_cached(&self) -> Result<()> {
        let verified = self.inner.verified.lock().unwrap().asset;
        let stamp = verify_asset_stamped(&self.asset_path(), &self.inner.asset_id, verified)?;
        self.inner.verified.lock().unwrap().asset = Some(stamp);
        Ok(())
    }

    /// `runsc --version` runs again whenever the installed binary's `Stamp`
    /// differs from the one last verified (or when forced).
    async fn verify_version(&self, force: bool) -> Result<()> {
        let stamp = Stamp::of(&trusted_file(&self.inner.config.runsc, true)?.metadata()?);
        if !force && self.inner.verified.lock().unwrap().runsc == Some(stamp) {
            return Ok(());
        }
        let output = self
            .run_raw([OsStr::new("--version")], COMMAND_TIMEOUT)
            .await?;
        successful(&output, "version")?;
        let version = std::str::from_utf8(&output.stdout).context("runsc version is not UTF-8")?;
        validate_version(version)?;
        let after = Stamp::of(&trusted_file(&self.inner.config.runsc, true)?.metadata()?);
        ensure!(after == stamp, "runsc changed during version verification");
        self.inner.verified.lock().unwrap().runsc = Some(stamp);
        Ok(())
    }

    pub fn subscribe_exits(&self) -> broadcast::Receiver<RuntimeExit> {
        self.inner.exits.subscribe()
    }

    fn watch_exit(&self, handle: &RuntimeHandle, process: OwnedFd) -> Result<()> {
        let owner = Arc::downgrade(&self.inner);
        let id = handle.id.clone();
        let watch = ExitWatch::new(
            handle.clone(),
            process,
            self.inner.exits.clone(),
            async move {
                if let Some(owner) = owner.upgrade() {
                    owner.running.lock().unwrap().remove(&id);
                }
            },
        )?;
        self.inner
            .watches
            .lock()
            .unwrap()
            .insert(handle.id.clone(), watch);
        Ok(())
    }

    /// Never interpret a control error as absence. The checked cgroup contains
    /// every filesystem writer (sentry and gofers), including descendants.
    /// A pidfd alone proves only that one process died, not that all writers did.
    pub async fn observe(&self, id: &str) -> Result<RuntimeObservation> {
        let Ok(_operation) = self.inner.operations.try_lock(id) else {
            return Ok(RuntimeObservation::Unknown {
                reason: "runtime lifecycle operation in progress".into(),
            });
        };
        Ok(self
            .observe_locked(id)
            .await
            .unwrap_or_else(RuntimeObservation::failed))
    }

    async fn observe_locked(&self, id: &str) -> Result<RuntimeObservation> {
        validate_id(id)?;
        let bundle = self.bundle(id);
        if !owned_bundle_present(&bundle)? {
            ensure!(
                !self.existing_cgroup(id)?.try_exists()? && !self.list_contains(id).await?,
                IdentityMismatch(format!("unowned runtime resources for {id}"))
            );
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned sentry is still alive"
            );
            return Ok(RuntimeObservation::Absent);
        }
        let handle = self.load_handle(id)?;
        let gone =
            self.watched_process_exited(id, Some(&handle))? && writer_cgroup_empty(&handle.cgroup)?;
        if gone {
            // Runtime bookkeeping may lag process exit. The exact owned empty
            // cgroup plus the pinned sentry's exit proves writer exclusion;
            // stale CLI status is neither needed nor trusted for this proof.
            ensure!(
                self.load_handle(id)? == handle,
                IdentityMismatch(format!("runtime identity changed during observation: {id}"))
            );
            self.inner.running.lock().unwrap().remove(id);
            return Ok(RuntimeObservation::Absent);
        }
        ensure!(
            writer_cgroup_populated(&handle.cgroup)?,
            "runtime writer cgroup is empty"
        );
        if !self.inner.watches.lock().unwrap().contains_key(id) {
            self.watch_exit(&handle, self.sentry(id, &handle.bundle, &handle.cgroup)?)?;
        }
        ensure!(
            !self.watched_process_exited(id, Some(&handle))?,
            "sentry exited with remaining writers"
        );
        self.inner
            .watches
            .lock()
            .unwrap()
            .get(id)
            .context("missing sentry watch")?
            .verify_cgroup()?;
        let state = self.state(id).await?;
        let observation = match state["status"].as_str() {
            Some("running") => RuntimeObservation::Running,
            Some("paused") => RuntimeObservation::Paused,
            _ => bail!("runtime is not running or paused; writers remain"),
        };
        // Revalidate after the await: neither a stale CLI reply nor a PID-file
        // replacement may turn a concurrent exit into a proof of running.
        ensure!(
            self.load_handle(id)? == handle,
            IdentityMismatch(format!("runtime identity changed during observation: {id}"))
        );
        ensure!(
            writer_cgroup_populated(&handle.cgroup)?
                && !self.watched_process_exited(id, Some(&handle))?,
            "runtime exited during observation"
        );
        self.inner
            .watches
            .lock()
            .unwrap()
            .get(id)
            .context("missing sentry watch")?
            .verify_cgroup()?;
        Ok(observation)
    }

    fn watched_process_exited(&self, id: &str, handle: Option<&RuntimeHandle>) -> Result<bool> {
        {
            let watches = self.inner.watches.lock().unwrap();
            if let Some(watch) = watches.get(id) {
                if let Some(handle) = handle {
                    watch.verify_identity(handle)?;
                }
                if !watch.exited()? {
                    return Ok(false);
                }
            }
        }
        // Include every captured writer, not only the sentry: an escaped
        // gofer must not be hidden by its old cgroup becoming empty.
        let reapers = self.inner.reapers.lock().unwrap();
        if let Some(processes) = reapers.get(id) {
            for process in processes {
                if !exited(process)? {
                    return Ok(false);
                }
            }
        }
        // After daemon restart the exact owned cgroup proves writer exclusion;
        // the controller intentionally tears down instead of adopting guests.
        Ok(true)
    }

    /// A missing runtime is an observation, not proof of suspension or cleanup.
    pub async fn inspect(&self, id: &str) -> Result<Value> {
        validate_id(id)?;
        if !self.bundle(id).try_exists()? {
            ensure!(
                !self.existing_cgroup(id)?.try_exists()?,
                "orphan runtime cgroup requires recovery: {id}"
            );
            ensure!(
                !self.list_contains(id).await?,
                "unowned runsc state requires recovery: {id}"
            );
            return Ok(json!({"id": id, "status": "missing"}));
        }
        let handle = self.load_handle(id)?;
        let mut state = self.state(id).await?;
        state["runtime_handle"] = serde_json::to_value(&handle)?;
        state["security_profile"] = handle.profile.clone().into();
        Ok(state)
    }

    pub async fn pause(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        self.inner.running.lock().unwrap().remove(id);
        self.run(["pause", id], COMMAND_TIMEOUT).await?;
        ensure!(
            self.state(id).await?["status"] == "paused",
            "runtime did not pause"
        );
        Ok(())
    }

    pub async fn resume(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        self.run(["resume", id], COMMAND_TIMEOUT).await?;
        ensure!(
            self.state(id).await?["status"] == "running",
            "runtime did not resume"
        );
        self.inner.running.lock().unwrap().insert(id.into());
        Ok(())
    }

    /// After a failed `pause`, which may have frozen the sentry anyway (the
    /// CLI timed out, or the state check after it failed): thaw it if it is
    /// paused, and count it as running again.
    pub async fn recover_pause(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        self.recover_pause_loaded(id).await
    }

    async fn recover_pause_loaded(&self, id: &str) -> Result<()> {
        let status = self.state(id).await?["status"].clone();
        if status == "paused" {
            self.run(["resume", id], COMMAND_TIMEOUT).await?;
            ensure!(
                self.state(id).await?["status"] == "running",
                "runtime did not resume"
            );
        } else {
            ensure!(
                status == "running",
                "runtime is {status} after a failed pause"
            );
        }
        self.inner.running.lock().unwrap().insert(id.into());
        Ok(())
    }

    /// Bounded init TERM, then guest KILL, runtime deletion, host cgroup KILL,
    /// reap, and empty-cgroup removal. Retains the bundle until `delete`.
    pub async fn stop(&self, id: &str) -> Result<Value> {
        let _operation = self.inner.operations.lock(id).await;
        self.stop_locked(id).await
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.stop_locked(id).await?;
        let bundle = self.bundle(id);
        if bundle.try_exists()? {
            if !self.unfinished_reservation(id)? {
                self.load_handle(id)?;
            }
            // Only module-created files and the incarnation's temporary
            // directory are accepted. Unknown entries require recovery.
            let names = safe_bundle_entries(&bundle)?;
            // Leave identity last, so an interrupted deletion stays identifiable.
            for name in &names {
                if name == TEMPORARY {
                    // Rust's descriptor-relative removal does not follow guest
                    // symlinks. The runtime is stopped before any cleanup.
                    fs::remove_dir_all(bundle.join(name))?;
                } else if name != "identity.json" {
                    fs::remove_file(bundle.join(name))?;
                }
            }
            if names.iter().any(|name| name == "identity.json") {
                fs::remove_file(bundle.join("identity.json"))?;
            }
            fs::remove_dir(&bundle)?;
            File::open(&self.inner.config.bundles_dir)?.sync_all()?;
        }
        self.inner.stopped.lock().unwrap().remove(id);
        self.inner.watches.lock().unwrap().remove(id);
        Ok(())
    }

    /// Caller owns this attached helper, both pipes, cancellation and `wait`.
    /// Dropping/killing it does not stop the service-owned runtime. The guest daemon's
    /// operation lease is released by protocol EOF, not by an assumed host drain.
    pub async fn spawn_bridge(&self, id: &str) -> Result<Child> {
        let handle = self.load_handle(id)?;
        // Verified running by launch/resume and not since paused or stopped
        // through this service: skip asking runsc. A guest that exited on its
        // own makes the exec fail, exactly as the state check would.
        let known = self.inner.running.lock().unwrap().contains(id)
            && handle.cgroup.try_exists()?
            && populated(&handle.cgroup)?;
        ensure!(
            known || self.state(id).await?["status"] == "running",
            "runtime is not running; connect never starts it"
        );
        let mut command = self.command();
        command
            .arg("exec")
            .arg("--process")
            .arg(handle.bundle.join("bridge.json"))
            .arg(id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Do not give a guest an undrained diagnostic pipe or mix diagnostics
            // into the HTTP/2 stream on stdout.
            .stderr(Stdio::null());
        command.spawn().context("spawn guestd bridge")
    }

    fn bundle(&self, id: &str) -> PathBuf {
        self.inner.config.bundles_dir.join(id)
    }
    fn cgroup(&self, id: &str) -> PathBuf {
        self.inner.config.cgroup_parent.join(format!("bruh-{id}"))
    }
    /// Resolve only the two exact placements owned by this delegation. Never
    /// guess between duplicates, symlinks or unreadable paths during recovery.
    fn existing_cgroup(&self, id: &str) -> Result<PathBuf> {
        let mut found = None;
        for parent in crate::resources::cgroup_parents(&self.inner.config.cgroup_parent) {
            match fs::symlink_metadata(&parent) {
                Ok(metadata) => ensure!(
                    metadata.is_dir(),
                    IdentityMismatch("unsafe cgroup parent".into())
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("inspect runtime cgroup parent"),
            }
            let path = parent.join(format!("bruh-{id}"));
            match fs::symlink_metadata(&path) {
                Ok(metadata) => {
                    ensure!(
                        metadata.is_dir(),
                        IdentityMismatch("unsafe incarnation cgroup".into())
                    );
                    ensure!(
                        found.is_none(),
                        IdentityMismatch(
                            "incarnation exists in both original and pool cgroups".into()
                        )
                    );
                    found = Some(path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error).context("inspect incarnation cgroup"),
            }
        }
        Ok(found.unwrap_or_else(|| self.cgroup(id)))
    }
    fn asset_path(&self) -> PathBuf {
        self.inner.config.assets_dir.join(&self.inner.asset_id)
    }

    fn load_handle(&self, id: &str) -> Result<RuntimeHandle> {
        validate_id(id)?;
        let bundle = self.bundle(id);
        let directory = open_directory(&bundle)?;
        let metadata = directory.metadata()?;
        #[cfg(test)]
        let bundle_uid = self
            .inner
            .observation_fixture
            .as_ref()
            .map_or(0, |fixture| fixture.bundle_uid);
        #[cfg(not(test))]
        let bundle_uid = 0;
        ensure!(
            metadata.uid() == bundle_uid && metadata.mode() & 0o077 == 0,
            IdentityMismatch("unsafe runtime bundle".into())
        );
        let mut file = open_regular_at_owned(&directory, OsStr::new("identity.json"), bundle_uid)?;
        let handle: RuntimeHandle = serde_json::from_slice(&read_limited(&mut file, 16 * 1024)?)?;
        ensure!(
            handle.id == id
                && handle.bundle == bundle
                && crate::resources::cgroup_parents(&self.inner.config.cgroup_parent)
                    .iter()
                    .any(|parent| handle.cgroup == parent.join(format!("bruh-{id}")))
                && handle.bundle_inode == metadata.ino()
                && valid_asset_id(&handle.asset_id),
            IdentityMismatch(format!("runtime identity mismatch for {id}"))
        );
        let observed = self.existing_cgroup(id)?;
        ensure!(
            !observed.try_exists()? || observed == handle.cgroup,
            IdentityMismatch("runtime cgroup placement differs from persisted identity".into())
        );
        if let Ok(metadata) = fs::symlink_metadata(&handle.cgroup) {
            ensure!(
                metadata.is_dir() && metadata.ino() == handle.cgroup_inode,
                IdentityMismatch(format!(
                    "runtime cgroup identity changed for {id}; refusing to signal a replacement"
                ))
            );
        } else {
            ensure!(
                !handle.cgroup.try_exists()?,
                "cannot inspect runtime cgroup"
            );
        }
        Ok(handle)
    }

    /// A bundle without a decodable identity: reserved by `launch` before its
    /// identity was written, left torn by a host crash (bundle files are not
    /// fsynced, and no runtime survives one), or one whose `delete` was
    /// interrupted after removing it. Retrying recovery must not wedge on it;
    /// callers still require that runsc has no state for it and that its
    /// cgroup is empty. See `torn_reservation`.
    fn unfinished_reservation(&self, id: &str) -> Result<bool> {
        validate_id(id)?;
        let bundle = self.bundle(id);
        let directory = open_directory(&bundle)?;
        let metadata = directory.metadata()?;
        ensure!(
            metadata.uid() == 0 && metadata.mode() & 0o077 == 0,
            IdentityMismatch("unsafe runtime bundle".into())
        );
        let mut names = Vec::new();
        for entry in fs::read_dir(&bundle)? {
            names.push(entry?.file_name());
        }
        let identity = if names.iter().any(|name| name == "identity.json") {
            let mut file = open_regular_at(&directory, OsStr::new("identity.json"))?;
            Some(read_limited(&mut file, 16 * 1024)?)
        } else {
            None
        };
        Ok(torn_reservation(&names, identity.as_deref()))
    }

    fn command(&self) -> Command {
        self.command_with(RunFlags::default())
    }

    /// `--network=sandbox` (gVisor's netstack over the namespace's `eth0`)
    /// and the Docker profile's raw and packet sockets are passed only to the
    /// `run` of an incarnation that needs them; every other command acts on
    /// existing state and keeps the defaults.
    fn command_with(&self, flags: RunFlags) -> Command {
        let full = flags.full_network;
        let mut command = Command::new(&self.inner.config.runsc);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/root")
            .env("LANG", "C.UTF-8")
            .current_dir("/")
            .arg("--root")
            .arg(&self.inner.config.state_dir)
            .args([
                "--platform=systrap",
                if full {
                    "--network=sandbox"
                } else {
                    "--network=none"
                },
                "--overlay2=none",
                "--directfs=false",
                "--ignore-cgroups=false",
                "--host-uds=none",
                "--host-fifo=none",
                "--character-device-policy=emulated-only",
                "--allow-flag-override=false",
                "--allow-rootfs-tar-annotation=false",
                "--allow-suid=false",
                if flags.docker {
                    "--net-raw=true"
                } else {
                    "--net-raw=false"
                },
                "--sidecar-release-enforcement-policy=ALWAYS",
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        command
    }

    async fn run_raw<I, S>(&self, args: I, deadline: Duration) -> Result<CommandOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command();
        command.args(args);
        command_output(command, deadline).await
    }
    async fn run<I, S>(&self, args: I, deadline: Duration) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.run_raw(args, deadline).await?;
        successful(&output, "control command")?;
        Ok(output.stdout)
    }
    /// `runsc run --detach` (create + start in one CLI) daemonizes the gofer and
    /// sandbox, and hands its own stdio to the container as `--stdio-fds`. Those
    /// long-lived processes must never hold a host capture: container stdout is
    /// discarded, and runsc's and the guest's stderr go to a root-owned
    /// per-incarnation log removed by `delete`. The sandbox (sentry) PID goes to
    /// `sandbox.pid` in the private bundle, replacing a `runsc state` call.
    async fn create(&self, bundle: &Path, id: &str, flags: RunFlags) -> Result<OwnedFd> {
        let log = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(bundle.join("runtime.log"))
            .context("create runtime log")?;
        // Close-on-exec everywhere except as descriptor READY_FD in this one
        // runsc child, which donates it to the guest; dropped here after.
        let (ready, notifier) = pipe()?;
        let notifier_fd = notifier.as_raw_fd();
        let mut command = self.command_with(flags);
        if flags.docker {
            // Docker >= 28 writes on packet sockets; earlier ones need only
            // --net-raw.
            command.arg("--allow-packet-socket-write");
        }
        unsafe {
            command.pre_exec(move || {
                if notifier_fd == READY_FD {
                    if libc::fcntl(READY_FD, libc::F_SETFD, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                } else if libc::dup2(notifier_fd, READY_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
            .args(["run", "--detach", "--pass-fd"])
            .arg(format!("{READY_FD}:{READY_FD}"))
            .arg("--pid-file")
            .arg(bundle.join(PID_FILE))
            .arg("--bundle")
            .arg(bundle)
            .arg(id)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log.try_clone()?));
        let status = wait_bounded(command, COMMAND_TIMEOUT).await?;
        drop(notifier);
        if !status.success() {
            // The guest may still append; report a bounded prefix only.
            // Positional read: the child's O_APPEND writes move the shared offset.
            let mut diagnostics = vec![0; 64 * 1024];
            let length = std::os::unix::fs::FileExt::read_at(&log, &mut diagnostics, 0)?;
            diagnostics.truncate(length);
            bail!(
                "runsc run failed ({status}): {}",
                String::from_utf8_lossy(&diagnostics).trim()
            );
        }
        Ok(ready)
    }
    async fn list_contains(&self, id: &str) -> Result<bool> {
        let output = self.run(["list", "--format=json"], COMMAND_TIMEOUT).await?;
        let entries: Value =
            serde_json::from_slice(&output).context("decode runsc container list")?;
        if entries.is_null() {
            return Ok(false);
        }
        Ok(entries
            .as_array()
            .context("invalid runsc container list")?
            .iter()
            .any(|entry| entry["id"] == id))
    }
    async fn state(&self, id: &str) -> Result<Value> {
        validate_id(id)?;
        #[cfg(test)]
        if let Some(fixture) = &self.inner.observation_fixture {
            return self.validate_state(id, fixture.state().await?);
        }
        let output = self.run_raw(["state", id], COMMAND_TIMEOUT).await?;
        if !output.status.success() {
            // Do not classify a permission, corrupt-state or CLI failure as
            // absence using a substring of stderr.
            if !self.list_contains(id).await? {
                return Ok(json!({"id": id, "status": "missing"}));
            }
            successful(&output, "state")?;
        }
        let state: Value = serde_json::from_slice(&output.stdout).context("decode runsc state")?;
        self.validate_state(id, state)
    }

    fn validate_state(&self, id: &str, state: Value) -> Result<Value> {
        ensure!(
            state["id"] == id,
            IdentityMismatch("runsc returned a different runtime identity".into())
        );
        ensure!(
            matches!(
                state["status"].as_str(),
                Some("creating" | "created" | "running" | "paused" | "stopped")
            ),
            "unknown runsc state: {state}"
        );
        if let Some(bundle) = state["bundle"].as_str() {
            ensure!(
                Path::new(bundle) == self.bundle(id),
                IdentityMismatch("runsc bundle identity mismatch".into())
            );
        }
        Ok(state)
    }

    /// The sentry PID runsc reported, pinned by a pidfd and proven to be inside
    /// the resource-limited cgroup while still alive (so not a reused PID).
    fn sentry(&self, id: &str, bundle: &Path, cgroup: &Path) -> Result<OwnedFd> {
        let directory = open_directory(bundle)?;
        let mut file = open_regular_at(&directory, OsStr::new(PID_FILE))
            .with_context(|| format!("runsc did not report a sandbox PID for {id}"))?;
        let pid: u64 = std::str::from_utf8(&read_limited(&mut file, 32)?)?
            .trim()
            .parse()
            .context("invalid runsc sandbox PID")?;
        ensure!(pid > 0 && pid <= i32::MAX as u64, "invalid sentry PID");
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) };
        ensure!(
            fd >= 0,
            "runtime sentry exited before verification: {}",
            std::io::Error::last_os_error()
        );
        let sentry = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        verify_process_cgroup(pid, cgroup)?;
        ensure!(
            !exited(&sentry)?,
            "runtime sentry exited during verification"
        );
        Ok(sentry)
    }

    /// Waits for guestd's one readiness byte on the host-held pipe, which
    /// `serve` writes only once its guest socket listens (and, for a Docker
    /// sandbox, once the engine answers). EOF first means it died. No guest
    /// code other than init, dockerd and serve has run yet, so the byte needs
    /// no guest call to confirm. Sentry exit wakes the wait at once; a bounded-rate
    /// `runsc state` and the cgroup catch a stopped container whose sandbox
    /// lingers while still holding the pipe.
    async fn await_ready(
        &self,
        id: &str,
        cgroup: &Path,
        sentry: &OwnedFd,
        ready: OwnedFd,
        limit: Duration,
    ) -> Result<()> {
        self.await_ready_until(id, cgroup, sentry, ready, Instant::now() + limit)
            .await
    }

    async fn await_ready_until(
        &self,
        id: &str,
        cgroup: &Path,
        sentry: &OwnedFd,
        ready: OwnedFd,
        end: Instant,
    ) -> Result<()> {
        use tokio::io::{Interest, unix::AsyncFd};
        set_nonblocking(&ready)?;
        let ready = AsyncFd::with_interest(ready, Interest::READABLE)?;
        let sentry = AsyncFd::with_interest(sentry.try_clone()?, Interest::READABLE)?;
        loop {
            tokio::select! {
                guard = ready.readable() => {
                    let mut guard = guard?;
                    let mut byte = [0u8; 1];
                    let read = unsafe {
                        libc::read(guard.get_inner().as_raw_fd(), byte.as_mut_ptr().cast(), 1)
                    };
                    if read < 0 {
                        let error = std::io::Error::last_os_error();
                        match error.kind() {
                            std::io::ErrorKind::WouldBlock => guard.clear_ready(),
                            std::io::ErrorKind::Interrupted => {}
                            _ => return Err(error).context("read guestd readiness"),
                        }
                        continue;
                    }
                    ensure!(read == 1, "guestd exited before becoming ready");
                    ensure!(&byte == b"R", "invalid guestd readiness notification");
                    return Ok(());
                }
                _ = sentry.readable() => bail!("runtime sentry exited before guestd became ready"),
                _ = sleep(READY_STATE_INTERVAL) => {
                    ensure!(
                        populated(cgroup)?
                            && self.state(id).await?["status"] == "running",
                        "runtime stopped before guestd became ready"
                    );
                    ensure!(Instant::now() < end, "guestd readiness timed out");
                }
            }
        }
    }

    fn capture_reapers(&self, id: &str, cgroup: &Path) -> Result<()> {
        if !cgroup.try_exists()? {
            return Ok(());
        }
        let mut descriptors = Vec::new();
        for pid in cgroup_pids(cgroup)? {
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd >= 0 {
                descriptors.push(unsafe { OwnedFd::from_raw_fd(fd as i32) });
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                return Err(std::io::Error::last_os_error()).context("capture runtime pidfd");
            }
        }
        self.inner
            .reapers
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .extend(descriptors);
        Ok(())
    }

    /// Claim the helpers `runsc run` left behind as this process's children
    /// (`FD_PARKING`), for `stop` to reap: every one not claimed yet, except
    /// one holding a pidfd of a process in another incarnation's cgroup. A
    /// child keeps its PID until this process reaps it, so the scan and the
    /// pidfd name the same process. `candidates` are the PIDs to look at:
    /// reading all of /proc would add 15–25 ms to a launch. Called under the
    /// operation lock.
    fn capture_sidecars(&self, id: &str, candidates: &[i32]) -> Result<()> {
        self.capture_sidecars_in(id, &self.existing_cgroup(id)?, candidates)
    }

    fn capture_sidecars_in(&self, id: &str, own: &Path, candidates: &[i32]) -> Result<()> {
        let parents = crate::resources::cgroup_parents(&self.inner.config.cgroup_parent);
        let parent = &parents[0];
        let mut sidecars = self.inner.sidecars.lock().unwrap();
        let claimed: BTreeSet<i32> = sidecars.values().flatten().map(|s| s.pid).collect();
        let mut captured = Vec::new();
        for pid in children_named(FD_PARKING, candidates) {
            let foreign = || {
                pidfd_targets(pid).into_iter().any(|target| {
                    process_cgroup(target).is_some_and(|cgroup| {
                        cgroup.starts_with(parent) && !cgroup.starts_with(own)
                    })
                })
            };
            if claimed.contains(&pid) || foreign() {
                continue;
            }
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd >= 0 {
                let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
                captured.push(Sidecar { pid, pidfd });
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                return Err(std::io::Error::last_os_error()).context("capture runsc helper pidfd");
            }
        }
        sidecars.entry(id.into()).or_default().extend(captured);
        Ok(())
    }

    #[cfg(test)]
    async fn stop_timed(&self, id: &str, steps: &mut Steps) -> Result<Value> {
        let _operation = self.inner.operations.lock(id).await;
        self.stop_steps(id, steps).await
    }

    async fn stop_locked(&self, id: &str) -> Result<Value> {
        self.stop_steps(id, &mut Steps::default()).await
    }

    async fn stop_steps(&self, id: &str, steps: &mut Steps) -> Result<Value> {
        validate_id(id)?;
        self.inner.running.lock().unwrap().remove(id);
        if !self.bundle(id).try_exists()? {
            ensure!(
                !self.existing_cgroup(id)?.try_exists()?,
                "orphan cgroup requires recovery: {id}"
            );
            ensure!(
                !self.list_contains(id).await?,
                "unowned runsc state requires recovery: {id}"
            );
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned runtime writer is still alive without its bundle"
            );
            return Ok(json!({"id": id, "status": "stopped", "forced": false}));
        }
        if self.inner.stopped.lock().unwrap().contains(id)
            && !self.existing_cgroup(id)?.try_exists()?
        {
            self.load_handle(id)?;
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned runtime writer is still alive after stop"
            );
            return Ok(json!({"id": id, "status": "stopped", "forced": false}));
        }
        if self.unfinished_reservation(id)? {
            ensure!(
                !self.list_contains(id).await?,
                "unowned runsc state requires recovery: {id}"
            );
            // Never handed to runsc in this boot (or torn by a host crash, which
            // no runtime survives); removal refuses a populated cgroup.
            let cgroup = self.existing_cgroup(id)?;
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned runtime writer is still alive beside a torn reservation"
            );
            if cgroup.try_exists()? {
                remove_cgroup_tree(&cgroup)?;
            }
            return Ok(json!({"id": id, "status": "stopped", "forced": false}));
        }
        let handle = self.load_handle(id)?;
        self.capture_reapers(id, &handle.cgroup)?;
        let mut forced = false;
        let mut control_errors = Vec::new();
        // Corrupt or unreachable runtime state must not block host containment:
        // fall through to forced delete and cgroup KILL, then verify absence.
        let state = match self.state(id).await {
            Ok(state) => state,
            Err(error) => {
                control_errors.push(error.to_string());
                json!({"id": id, "status": "unknown"})
            }
        };
        steps.mark("state");
        if state["status"] == "paused"
            && let Err(error) = self.run(["resume", id], COMMAND_TIMEOUT).await
        {
            control_errors.push(error.to_string());
        }
        if matches!(state["status"].as_str(), Some("running" | "paused")) {
            if let Err(error) = self.run(["kill", id, "TERM"], COMMAND_TIMEOUT).await {
                control_errors.push(error.to_string());
            }
            // `runsc wait` returns as soon as init exits: no polling interval.
            // It fails when the whole sandbox exited first (its status is then
            // unavailable); only the state decides whether that was a stop.
            let stopped = match self.run_raw(["wait", id], TERM_TIMEOUT).await {
                Ok(output) if output.status.success() => true,
                Ok(output) => match self.state(id).await {
                    Ok(state)
                        if matches!(state["status"].as_str(), Some("stopped" | "missing")) =>
                    {
                        true
                    }
                    Ok(state) => {
                        control_errors.push(format!(
                            "runsc wait failed ({}) while {}: {}",
                            output.status,
                            state["status"],
                            String::from_utf8_lossy(&output.stderr).trim()
                        ));
                        false
                    }
                    Err(error) => {
                        control_errors.push(error.to_string());
                        false
                    }
                },
                Err(error) => {
                    control_errors.push(error.to_string());
                    false
                }
            };
            if !stopped {
                forced = true;
                if let Err(error) = self
                    .run(["kill", "--all", id, "KILL"], COMMAND_TIMEOUT)
                    .await
                {
                    control_errors.push(error.to_string());
                }
            }
        }
        steps.mark("TERM until stopped");
        if state["status"] != "missing"
            && let Err(error) = self.run(["delete", "--force", id], COMMAND_TIMEOUT).await
        {
            control_errors.push(error.to_string());
        }
        steps.mark("runsc delete");
        // CLI success is not sufficient: contain leftovers even when control
        // sockets are broken, then verify the kernel cgroup has become empty.
        self.load_handle(id)?;
        if handle.cgroup.try_exists()? {
            self.capture_reapers(id, &handle.cgroup)?;
            if populated(&handle.cgroup)? {
                forced = true;
                write_control(&handle.cgroup.join("cgroup.kill"), "1")?;
            }
            let end = Instant::now() + KILL_TIMEOUT;
            while populated(&handle.cgroup)? {
                ensure!(
                    Instant::now() < end,
                    "runtime {id} cgroup remains populated after KILL; retained for recovery"
                );
                sleep(Duration::from_millis(20)).await;
            }
        }
        reap_owned_pidfds(&self.inner.reapers, id).await?;
        // The sentry is gone, so its helpers end now; they are outside the
        // cgroup, which no KILL reached. Retain their authoritative pins on
        // timeout/cancellation too, so the next cleanup remains idempotent.
        let sidecars = self
            .inner
            .sidecars
            .lock()
            .unwrap()
            .get(id)
            .map(|sidecars| {
                sidecars
                    .iter()
                    .map(|sidecar| {
                        Ok(Sidecar {
                            pid: sidecar.pid,
                            pidfd: sidecar.pidfd.try_clone()?,
                        })
                    })
                    .collect::<std::io::Result<Vec<_>>>()
            })
            .transpose()?;
        if let Some(sidecars) = sidecars {
            reap_sidecars(sidecars, KILL_TIMEOUT).await?;
            self.inner.sidecars.lock().unwrap().remove(id);
        }
        steps.mark("contain+reap");
        // A failed delete may leave stopped runtime bookkeeping. Retry after
        // host containment, and do not report success until its state is gone.
        if self.list_contains(id).await? {
            self.run(["delete", "--force", id], COMMAND_TIMEOUT).await?;
            ensure!(
                !self.list_contains(id).await?,
                "runtime state still present after delete"
            );
        }
        steps.mark("list+verify absent");
        if handle.cgroup.try_exists()? {
            remove_cgroup_tree(&handle.cgroup)?;
        }
        steps.mark("remove cgroup");
        self.inner.stopped.lock().unwrap().insert(id.into());
        Ok(
            json!({"id": id, "status": "stopped", "forced": forced, "control_errors": control_errors}),
        )
    }
}

/// Call explicitly at service startup under systemd `Delegate=yes`, before
/// constructing Runtime. Moving the manager out of the delegation root satisfies
/// cgroup-v2's no-internal-process rule. Never operate on the host cgroup root.
pub fn initialize_delegated_parent() -> Result<PathBuf> {
    require_root()?;
    let relative = parse_self_cgroup(&fs::read_to_string("/proc/self/cgroup")?)?;
    ensure!(
        relative != Path::new("/"),
        "refusing to delegate the host cgroup root"
    );
    let mut parent = Path::new(CGROUP_ROOT).join(relative.strip_prefix("/")?);
    if parent.file_name() == Some(OsStr::new("manager")) {
        parent = parent
            .parent()
            .context("manager cgroup has no parent")?
            .to_owned();
    }
    ensure!(
        parent != Path::new(CGROUP_ROOT),
        "refusing to delegate the host cgroup root"
    );
    check_cgroup_filesystem(&parent)?;
    available_controllers(&parent.join("cgroup.controllers"))?;
    let manager = parent.join("manager");
    match fs::create_dir(&manager) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            open_directory(&manager)?;
        }
        Err(error) => return Err(error).context("create delegated manager cgroup"),
    }
    write_control(&manager.join("cgroup.procs"), "0")?;
    write_control(&parent.join("cgroup.subtree_control"), "+cpu +memory +pids")?;
    validate_cgroup_parent(&parent)?;
    Ok(parent)
}

/// Per-step wall-clock costs of one operation, for the privileged timing test.
#[derive(Default)]
struct Steps {
    last: Option<Instant>,
    record: Vec<(&'static str, Duration)>,
}
impl Steps {
    #[cfg(test)]
    fn start() -> Self {
        Self {
            last: Some(Instant::now()),
            record: Vec::new(),
        }
    }
    fn mark(&mut self, name: &'static str) {
        if let Some(last) = self.last {
            let now = Instant::now();
            self.record.push((name, now - last));
            self.last = Some(now);
        }
    }
}

pub(crate) fn require_root() -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "runsc host runtime requires root; there is no rootless/ignore-cgroups fallback"
    );
    Ok(())
}
pub(crate) fn validate_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 80
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid runtime incarnation ID"
    );
    Ok(())
}
fn valid_asset_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
fn validate_version(version: &str) -> Result<()> {
    ensure!(
        version.lines().next() == Some(format!("runsc version {RUNSC_VERSION}").as_str()),
        "unsupported runsc build; expected {RUNSC_VERSION}, got {}",
        version.trim()
    );
    Ok(())
}

fn base_environment() -> Vec<String> {
    [
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "HOME=/home/agent",
        "USER=agent",
        "LOGNAME=agent",
        "LANG=C.UTF-8",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}
/// The image supplies account names and paths, never the workload's numeric
/// identity: commands always run as UID/GID 1000. No host passwd lookup is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WorkloadIdentity {
    username: String,
    home: String,
}
impl WorkloadIdentity {
    fn fallback() -> Self {
        Self {
            username: "agent".into(),
            home: "/home/agent".into(),
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.username.is_empty()
                && self.username.len() <= 256
                && (self.username.as_bytes()[0].is_ascii_alphabetic()
                    || self.username.starts_with('_'))
                && self.username.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'$')
                }),
            "invalid workload username in image /etc/passwd"
        );
        ensure!(
            self.home.starts_with('/')
                && self.home.len() < 4096
                && !self.home.bytes().any(|byte| byte.is_ascii_control())
                && self.home.split('/').skip(1).all(|component| {
                    !component.is_empty()
                        && component != "."
                        && component != ".."
                        && component.len() <= 255
                }),
            "workload home must be a safe absolute non-root path without traversal"
        );
        Ok(())
    }
}
const IMAGE_PASSWD_LIMIT: u64 = 1024 * 1024;

/// Only an absent file/account selects the fallback. Symlinks, malformed or
/// oversized files and ambiguous UID-1000 names are errors, not an excuse to
/// silently choose a different home. Every guest path component is opened
/// relative to the held root descriptor with O_NOFOLLOW; even a FIFO cannot
/// block this read. Guest file ownership is not host-file trust metadata.
pub(crate) fn workload_identity(root: &File) -> Result<WorkloadIdentity> {
    let etc = match open_dir_at(root, OsStr::new("etc")) {
        Ok(directory) => directory,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(WorkloadIdentity::fallback());
        }
        Err(error) => return Err(error).context("open image /etc"),
    };
    let fd = unsafe {
        libc::openat(
            etc.as_raw_fd(),
            c"passwd".as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(WorkloadIdentity::fallback());
        }
        return Err(error).context("open no-follow image /etc/passwd");
    }
    let passwd = unsafe { File::from_raw_fd(fd) };
    let metadata = passwd.metadata()?;
    ensure!(
        metadata.is_file(),
        "image /etc/passwd must be a regular file"
    );
    ensure!(
        metadata.len() <= IMAGE_PASSWD_LIMIT,
        "image /etc/passwd exceeds {IMAGE_PASSWD_LIMIT} bytes"
    );
    let mut bytes = Vec::new();
    passwd
        .take(IMAGE_PASSWD_LIMIT + 1)
        .read_to_end(&mut bytes)
        .context("read bounded image /etc/passwd")?;
    ensure!(
        bytes.len() as u64 <= IMAGE_PASSWD_LIMIT,
        "image /etc/passwd exceeds {IMAGE_PASSWD_LIMIT} bytes"
    );
    parse_workload_identity(std::str::from_utf8(&bytes).context("image /etc/passwd is not UTF-8")?)
}

fn parse_workload_identity(passwd: &str) -> Result<WorkloadIdentity> {
    ensure!(
        passwd.len() as u64 <= IMAGE_PASSWD_LIMIT && !passwd.contains('\0'),
        "invalid/oversized image /etc/passwd"
    );
    let mut identity = None;
    let mut names = BTreeMap::<&str, usize>::new();
    for line in passwd.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<_> = line.splitn(8, ':').collect();
        ensure!(
            fields.len() == 7 && !fields[0].is_empty(),
            "malformed image /etc/passwd entry"
        );
        ensure!(
            !fields[2].is_empty()
                && !fields[3].is_empty()
                && fields[2].bytes().all(|byte| byte.is_ascii_digit())
                && fields[3].bytes().all(|byte| byte.is_ascii_digit()),
            "invalid numeric identity in image /etc/passwd"
        );
        let uid = fields[2]
            .parse::<u32>()
            .context("invalid UID in image /etc/passwd")?;
        let gid = fields[3]
            .parse::<u32>()
            .context("invalid GID in image /etc/passwd")?;
        *names.entry(fields[0]).or_default() += 1;
        if uid == 1000 {
            ensure!(gid == 1000, "image UID 1000 must have primary GID 1000");
            ensure!(identity.is_none(), "ambiguous image UID 1000 account");
            let account = WorkloadIdentity {
                username: fields[0].into(),
                home: fields[5].into(),
            };
            account.validate()?;
            identity = Some(account);
        }
    }
    if let Some(identity) = identity {
        ensure!(
            names.get(identity.username.as_str()) == Some(&1),
            "ambiguous image workload username"
        );
        Ok(identity)
    } else {
        ensure!(
            !names.contains_key("agent"),
            "image fallback username agent belongs to a different UID"
        );
        Ok(WorkloadIdentity::fallback())
    }
}

pub(crate) fn environment(image: &[String], identity: &WorkloadIdentity) -> Result<Vec<String>> {
    ensure!(image.len() <= 4096, "too many image environment variables");
    identity.validate()?;
    let defaults = [
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_owned(),
        format!("HOME={}", identity.home),
        format!("USER={}", identity.username),
        format!("LOGNAME={}", identity.username),
        "LANG=C.UTF-8".to_owned(),
    ];
    let mut size = 0usize;
    let mut values = BTreeMap::new();
    for value in defaults.iter().chain(image) {
        size = size
            .checked_add(value.len())
            .context("environment size overflow")?;
        ensure!(
            size <= 256 * 1024 && !value.contains('\0'),
            "invalid/oversized image environment"
        );
        let (key, value) = value
            .split_once('=')
            .context("image environment entry needs NAME=value")?;
        ensure!(
            !key.is_empty()
                && (key.as_bytes()[0].is_ascii_alphabetic() || key.starts_with('_'))
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "invalid image environment name"
        );
        values.insert(key.to_owned(), value.to_owned());
    }
    for (key, value) in [
        ("HOME", identity.home.as_str()),
        ("USER", identity.username.as_str()),
        ("LOGNAME", identity.username.as_str()),
    ] {
        values.insert(key.into(), value.into());
    }
    Ok(values
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect())
}
fn guest_process(args: Vec<String>, environment: Vec<String>) -> Value {
    json!({
        "terminal": false,
        "user": {"uid": 1000, "gid": 1000, "additionalGids": []},
        "args": args,
        "env": environment,
        "cwd": "/workspace",
        "capabilities": {"bounding": [], "effective": [], "inheritable": [], "permitted": [], "ambient": []},
        "noNewPrivileges": true,
        "rlimits": [
            {"type": "RLIMIT_NOFILE", "hard": 4096, "soft": 4096},
            {"type": "RLIMIT_CORE", "hard": 0, "soft": 0}
        ]
    })
}
#[allow(clippy::too_many_arguments)]
fn oci_spec(
    id: &str,
    rootfs: &Path,
    assets: &Path,
    temporary: &Path,
    cgroup: &str,
    limits: Limits,
    environment: Vec<String>,
    network: Option<(&Path, &Path)>,
    docker: Option<u64>,
) -> Value {
    let mut args = vec![
        GUESTD.to_owned(),
        "init".into(),
        "--ready-fd".into(),
        READY_FD.to_string(),
    ];
    if let Some(bytes) = docker {
        args.push("--docker".into());
        if bytes > 0 {
            args.extend(["--docker-storage".into(), bytes.to_string()]);
        }
    }
    let mut process = guest_process(args, environment);
    if docker.is_some() {
        // init (and dockerd) as root inside gVisor with Docker's capability
        // set; init still runs every command as UID 1000.
        process["user"] = json!({"uid": 0, "gid": 0, "additionalGids": []});
        let caps = json!(DOCKER_CAPABILITIES);
        process["capabilities"] = json!({"bounding": caps, "effective": caps, "inheritable": [], "permitted": caps, "ambient": []});
        process["noNewPrivileges"] = json!(false);
    }
    process["rlimits"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "RLIMIT_NPROC", "hard": limits.pids, "soft": limits.pids}));
    let mut spec = json!({
        "ociVersion": "1.0.2",
        "root": {"path": rootfs, "readonly": false},
        "hostname": format!("bruh-{id}").chars().take(63).collect::<String>(),
        "process": process,
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc", "options": ["nosuid", "noexec", "nodev"]},
            {"destination": "/dev", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "strictatime", "mode=0755", "size=65536k"]},
            {"destination": "/dev/pts", "type": "devpts", "source": "devpts", "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]},
            {"destination": "/dev/shm", "type": "tmpfs", "source": "shm", "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]},
            {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]},
            {"destination": "/tmp", "type": "bind", "source": temporary, "options": ["bind", "rprivate", "nosuid", "nodev"]},
            {"destination": "/opt/bruh", "type": "bind", "source": assets, "options": ["bind", "rprivate", "ro", "nosuid", "nodev"]},
            {"destination": "/run/bruh", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "noexec", "nodev", "uid=1000", "gid=1000", "mode=0700", "size=16777216"]}
        ],
        "linux": {
            "cgroupsPath": cgroup,
            "rootfsPropagation": "rprivate",
            "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}, {"type": "network"}],
            "resources": {
                "cpu": {"period": 100000, "quota": u64::from(limits.cpu_millis) * 100,
                    "shares": crate::resources::cpu_shares(limits.cpu_request_millis)},
                "memory": {"limit": limits.memory_bytes & !4095, "swap": limits.memory_bytes & !4095,
                    "reservation": limits.memory_request_bytes & !4095},
                "pids": {"limit": limits.pids}
            },
            "maskedPaths": ["/proc/acpi", "/proc/asound", "/proc/kcore", "/proc/keys", "/proc/latency_stats", "/proc/timer_list", "/proc/timer_stats", "/proc/sched_debug", "/sys/firmware", "/sys/devices/virtual/powercap"],
            "readonlyPaths": ["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"]
        }
    });
    if docker.is_some() {
        // gVisor's emulated v1 hierarchies, never host cgroups: on v2, nested
        // runc needs BPF_CGROUP_DEVICE, which gVisor lacks. Nested
        // CPU/memory controls do not enforce limits; outer host limits do.
        let mounts = spec["mounts"].as_array_mut().unwrap();
        mounts.push(json!({"destination": "/sys/fs/cgroup", "type": "cgroup", "source": "cgroup", "options": ["nosuid", "noexec", "nodev"]}));
        // dockerd's and containerd's runtime state (pid files, sockets,
        // shims) must not outlive the incarnation: a live snapshot would
        // otherwise carry a stale docker.pid into every clone. Before
        // /run/bruh, which is mounted on top.
        let at = mounts
            .iter()
            .position(|m| m["destination"] == "/run/bruh")
            .unwrap_or(mounts.len());
        mounts.insert(at, json!({"destination": "/run", "type": "tmpfs", "source": "tmpfs", "options": ["nosuid", "nodev", "mode=0755", "size=67108864"]}));
    }
    if let Some((netns, resolv)) = network {
        spec["linux"]["namespaces"][4] = json!({"type": "network", "path": netns});
        spec["mounts"].as_array_mut().unwrap().push(json!({"destination": "/etc/resolv.conf", "type": "bind", "source": resolv, "options": ["bind", "rprivate", "ro", "nosuid", "nodev", "noexec"]}));
    }
    spec
}

// All image traversal is descriptor-relative with O_NOFOLLOW, including every
// intermediate component. A guest symlink never becomes a host mkdir/chown.
fn cstring(value: &OsStr) -> Result<CString> {
    CString::new(value.as_bytes()).context("path contains NUL")
}
pub(crate) fn open_directory(path: &Path) -> Result<File> {
    validate_absolute(path)?;
    let mut directory = File::open("/")?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            directory = open_dir_at(&directory, name)?;
        }
    }
    Ok(directory)
}
fn validate_absolute(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute() && !path.as_os_str().as_bytes().contains(&0),
        "path must be absolute and NUL-free"
    );
    ensure!(
        path.components()
            .all(|component| matches!(component, Component::RootDir | Component::Normal(_))),
        "path must not contain traversal"
    );
    Ok(())
}
pub(crate) fn open_dir_at(parent: &File, name: &OsStr) -> Result<File> {
    let name = cstring(name)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("open no-follow directory");
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn ensure_dir_at(parent: &File, name: &OsStr) -> Result<File> {
    let string = cstring(name)?;
    let result = unsafe { libc::mkdirat(parent.as_raw_fd(), string.as_ptr(), 0o755) };
    if result != 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists {
        return Err(std::io::Error::last_os_error()).context("create image directory");
    }
    open_dir_at(parent, name)
}
fn image_directory(root: &File, relative: &str) -> Result<File> {
    let path = Path::new(relative);
    ensure!(
        path.is_relative()
            && path
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "invalid image-relative directory"
    );
    let mut directory = root.try_clone()?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            directory = ensure_dir_at(&directory, name)?;
        }
    }
    Ok(directory)
}
/// The only writes the host makes into a working set (the sandbox's own
/// filesystem): `/workspace` and the image account's home owned by UID/GID
/// 1000, and empty mount-point directories for the OCI mounts (`/opt/bruh`,
/// `/run/bruh`, `/proc`, `/dev/pts`, `/dev/shm`, `/sys`, `/tmp`). runsc itself may add an
/// empty `/etc/resolv.conf` stub for a FULL sandbox's bind mount. Every managed
/// file (the guest daemon, DNS settings) lives outside, in read-only or
/// ephemeral mounts.
pub(crate) fn prepare_rootfs(root: &File, identity: &WorkloadIdentity) -> Result<()> {
    identity.validate()?;
    for path in ["workspace", &identity.home[1..]] {
        let directory = image_directory(root, path)
            .with_context(|| format!("prepare user directory /{path}"))?;
        ensure!(
            unsafe { libc::fchown(directory.as_raw_fd(), 1000, 1000) } == 0,
            "chown intended user directory /{path}: {}",
            std::io::Error::last_os_error()
        );
        directory.set_permissions(fs::Permissions::from_mode(0o755))?;
    }
    for path in [
        "opt/bruh", "run/bruh", "proc", "dev/pts", "dev/shm", "sys", "tmp",
    ] {
        image_directory(root, path)
            .with_context(|| format!("prepare safe mount target /{path}"))?;
    }
    Ok(())
}

fn trusted_directory_metadata(metadata: &fs::Metadata) -> Result<()> {
    ensure!(
        metadata.is_dir() && metadata.uid() == 0,
        "host directory must be root-owned"
    );
    // Root-owned sticky directories such as /var/tmp protect root-owned child
    // names. A private root-owned subtree below one is safe; an ordinary writable
    // ancestor is not. The leaf itself must separately satisfy private mode.
    ensure!(
        metadata.mode() & 0o022 == 0 || metadata.mode() & 0o1000 != 0,
        "host directory is writable by an untrusted user"
    );
    Ok(())
}
fn trusted_ancestors(path: &Path) -> Result<()> {
    validate_absolute(path)?;
    let mut directory = File::open("/")?;
    trusted_directory_metadata(&directory.metadata()?)?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            directory = open_dir_at(&directory, name)?;
            trusted_directory_metadata(&directory.metadata()?)?;
        }
    }
    Ok(())
}
pub(crate) fn private_directory(path: &Path) -> Result<()> {
    validate_absolute(path)?;
    ensure!(
        path != Path::new("/"),
        "runtime directories cannot be the host root"
    );
    let mut directory = File::open("/")?;
    for component in path.components() {
        if let Component::Normal(name) = component {
            trusted_directory_metadata(&directory.metadata()?)?;
            let name_string = cstring(name)?;
            let result =
                unsafe { libc::mkdirat(directory.as_raw_fd(), name_string.as_ptr(), 0o700) };
            if result != 0
                && std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(std::io::Error::last_os_error())
                    .context("create private runtime directory");
            }
            directory = open_dir_at(&directory, name)?;
            trusted_directory_metadata(&directory.metadata()?)?;
        }
    }
    ensure!(
        directory.metadata()?.mode() & 0o077 == 0,
        "runtime directory must be private (0700): {}",
        path.display()
    );
    Ok(())
}
pub(crate) fn open_regular_at(parent: &File, name: &OsStr) -> Result<File> {
    open_regular_at_owned(parent, name, 0)
}

pub(crate) fn open_regular_at_owned(parent: &File, name: &OsStr, uid: u32) -> Result<File> {
    let name = cstring(name)?;
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("open no-follow regular file");
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.uid() == uid && metadata.mode() & 0o022 == 0,
        "host file must be root-owned, regular, and not group/world writable"
    );
    Ok(file)
}
pub(crate) fn trusted_file(path: &Path, executable: bool) -> Result<File> {
    validate_absolute(path)?;
    let parent = path.parent().context("host file has no parent")?;
    trusted_ancestors(parent)?;
    let file = open_regular_at(
        &open_directory(parent)?,
        path.file_name().context("host file has no name")?,
    )?;
    ensure!(
        !executable || file.metadata()?.mode() & 0o111 != 0,
        "host binary is not executable"
    );
    ensure!(
        file.metadata()?.mode() & 0o6000 == 0,
        "host binary must not be setuid/setgid"
    );
    Ok(file)
}
fn validate_sidecars(runsc: &Path) -> Result<()> {
    let sidecars = runsc
        .parent()
        .context("runsc has no installation directory")?
        .join("gvisor-bin");
    trusted_ancestors(&sidecars)?;
    for entry in
        fs::read_dir(&sidecars).context("installed runsc requires matching gvisor-bin sidecars")?
    {
        let entry = entry?;
        trusted_file(&entry.path(), true)?;
    }
    for name in ["gvisor_sentry", "gvisor-proc-umounter", "runsc-fd-parking"] {
        trusted_file(&sidecars.join(name), true)?;
    }
    Ok(())
}
fn lock_state(state: &Path) -> Result<File> {
    let path = state.join(".runtime.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file()
            && metadata.uid() == 0
            && metadata.mode() & 0o077 == 0
            && metadata.nlink() == 1,
        "unsafe runtime lock"
    );
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "runtime state is already owned by another service"
    );
    Ok(file)
}
pub(crate) fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    // One write: the bundle is private and the JSON small.
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    Ok(())
}
pub(crate) fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.write_all(bytes)?;
    Ok(())
}
pub(crate) fn read_limited(file: &mut File, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "host file exceeds size limit");
    Ok(bytes)
}

pub(crate) fn install_asset(source: &Path, assets: &Path) -> Result<String> {
    let mut source = trusted_file(source, true).context("validate installed guestd")?;
    let bytes = read_limited(&mut source, ASSET_LIMIT)?;
    validate_static_elf(&bytes)?;
    let id = format!("{:x}", Sha256::digest(&bytes));
    let target = assets.join(&id);
    if target.try_exists()? {
        verify_asset(&target, &id)?;
        return Ok(id);
    }
    let staging = assets.join(format!(".asset-{}", Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&staging)?;
    let result = (|| {
        let path = staging.join(GUESTD_NAME);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o500)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)?;
        file.write_all(&bytes)?;
        file.set_permissions(fs::Permissions::from_mode(0o555))?;
        file.sync_all()?;
        fs::set_permissions(&staging, fs::Permissions::from_mode(0o555))?;
        File::open(&staging)?.sync_all()?;
        let from = cstring(staging.as_os_str())?;
        let to = cstring(target.as_os_str())?;
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error).context("publish immutable runtime asset");
            }
        }
        verify_asset(&target, &id)?;
        File::open(assets)?.sync_all()?;
        Ok(())
    })();
    if staging.try_exists().unwrap_or(false) {
        let _ = fs::remove_file(staging.join(GUESTD_NAME));
        let _ = fs::remove_dir(&staging);
    }
    result?;
    Ok(id)
}
fn verify_asset(path: &Path, id: &str) -> Result<()> {
    verify_asset_stamped(path, id, None).map(drop)
}
/// Ownership, sealing and the single entry are checked every time; the digest
/// and ELF checks are skipped only when the binary's `Stamp` is exactly the one
/// already verified (any rewrite or chmod changes its ctime).
pub(crate) fn verify_asset_stamped(
    path: &Path,
    id: &str,
    verified: Option<Stamp>,
) -> Result<Stamp> {
    ensure!(valid_asset_id(id), "invalid runtime asset digest");
    let directory = open_directory(path)?;
    let metadata = directory.metadata()?;
    ensure!(
        metadata.uid() == 0 && metadata.mode() & 0o7777 == 0o555,
        "runtime asset directory is not sealed"
    );
    let entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    ensure!(
        entries.len() == 1 && entries[0].file_name() == GUESTD_NAME,
        "unexpected runtime asset contents"
    );
    let mut file = open_regular_at(&directory, OsStr::new(GUESTD_NAME))?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.mode() & 0o7777 == 0o555 && metadata.nlink() == 1,
        "runtime asset binary is not sealed"
    );
    let stamp = Stamp::of(&metadata);
    if verified == Some(stamp) {
        return Ok(stamp);
    }
    let bytes = read_limited(&mut file, ASSET_LIMIT)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == id,
        "runtime asset digest mismatch"
    );
    validate_static_elf(&bytes)?;
    ensure!(
        Stamp::of(&file.metadata()?) == stamp,
        "runtime asset changed during verification"
    );
    Ok(stamp)
}

/// The identity of an already verified trusted file. A change to any field,
/// including a same-size rewrite (ctime), forces full re-verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
}
impl Stamp {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mode: metadata.mode(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// Native ELF64 only. Reject an interpreter and dynamically needed libraries,
/// including static-looking PIEs with a DT_NEEDED. No host loader or `ldd` runs.
fn validate_static_elf(bytes: &[u8]) -> Result<()> {
    ensure!(
        bytes.len() >= 64 && &bytes[..4] == b"\x7fELF",
        "guestd must be a static ELF binary"
    );
    ensure!(
        bytes[4] == 2 && bytes[5] == 1 && bytes[6] == 1,
        "guestd must be a little-endian ELF64 binary"
    );
    let u16_at = |offset: usize| u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap());
    let u64_at = |offset: usize| u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
    let machine = if cfg!(target_arch = "x86_64") {
        62
    } else if cfg!(target_arch = "aarch64") {
        183
    } else {
        bail!("unsupported host architecture")
    };
    ensure!(
        u16_at(18) == machine && matches!(u16_at(16), 2 | 3),
        "guestd ELF architecture/type mismatch"
    );
    ensure!(
        u16_at(52) == 64 && u16_at(54) == 56,
        "invalid guestd ELF header size"
    );
    let offset = usize::try_from(u64_at(32)).context("ELF program table offset overflow")?;
    let count = usize::from(u16_at(56));
    ensure!(
        count > 0 && count < 4096,
        "invalid guestd ELF program table count"
    );
    let end = offset
        .checked_add(count * 56)
        .context("ELF program table overflow")?;
    ensure!(end <= bytes.len(), "truncated guestd ELF program table");
    let mut executable_segment = false;
    for header in bytes[offset..end].as_chunks::<56>().0 {
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let flags = u32::from_le_bytes(header[4..8].try_into().unwrap());
        ensure!(
            kind != 3,
            "guestd has PT_INTERP; install a static binary, not host libraries"
        );
        let file_offset = usize::try_from(u64::from_le_bytes(header[8..16].try_into().unwrap()))?;
        let file_size = usize::try_from(u64::from_le_bytes(header[32..40].try_into().unwrap()))?;
        let file_end = file_offset
            .checked_add(file_size)
            .context("ELF segment overflow")?;
        ensure!(file_end <= bytes.len(), "truncated guestd ELF segment");
        if kind == 1 && flags & 1 != 0 && file_size > 0 {
            executable_segment = true;
        }
        if kind == 2 {
            ensure!(file_size % 16 == 0, "invalid ELF dynamic table");
            let mut terminated = false;
            for entry in bytes[file_offset..file_end].as_chunks::<16>().0 {
                let tag = u64::from_le_bytes(entry[..8].try_into().unwrap());
                if tag == 0 {
                    terminated = true;
                    break;
                }
                ensure!(
                    tag != 1 && tag != 0x7fff_ffff && tag != 0x7fff_fffd,
                    "guestd depends on dynamic libraries"
                );
            }
            ensure!(terminated, "unterminated ELF dynamic table");
        }
    }
    ensure!(
        executable_segment,
        "guestd ELF has no executable load segment"
    );
    Ok(())
}

pub(crate) fn parse_self_cgroup(contents: &str) -> Result<PathBuf> {
    let entries = contents
        .lines()
        .filter_map(|line| line.strip_prefix("0::"))
        .collect::<Vec<_>>();
    ensure!(entries.len() == 1, "host must use unified cgroups v2");
    let path = PathBuf::from(entries[0]);
    validate_absolute(&path)?;
    Ok(path)
}
fn check_cgroup_filesystem(path: &Path) -> Result<()> {
    validate_absolute(path)?;
    let directory = open_directory(path)?;
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    ensure!(
        unsafe { libc::fstatfs(directory.as_raw_fd(), &mut status) } == 0,
        "stat cgroup filesystem: {}",
        std::io::Error::last_os_error()
    );
    ensure!(
        status.f_type == CGROUP2_MAGIC,
        "resource limits require a real cgroup-v2 filesystem"
    );
    Ok(())
}
fn available_controllers(path: &Path) -> Result<()> {
    let value = fs::read_to_string(path)?;
    let names = value.split_whitespace().collect::<BTreeSet<_>>();
    ensure!(
        CONTROLLERS.into_iter().all(|name| names.contains(name)),
        "cpu, memory, and pids controllers must be delegated/enabled at {}",
        path.display()
    );
    Ok(())
}
pub(crate) fn validate_cgroup_parent(parent: &Path) -> Result<()> {
    ensure!(
        parent.starts_with(CGROUP_ROOT) && parent != Path::new(CGROUP_ROOT),
        "cgroup parent must be a delegated child of /sys/fs/cgroup"
    );
    check_cgroup_filesystem(parent)?;
    let metadata = fs::symlink_metadata(parent)?;
    ensure!(
        metadata.uid() == 0 && metadata.mode() & 0o022 == 0,
        "delegated cgroup must be root-controlled"
    );
    available_controllers(&parent.join("cgroup.controllers"))?;
    available_controllers(&parent.join("cgroup.subtree_control"))?;
    ensure!(
        fs::read_to_string(parent.join("cgroup.procs"))?
            .trim()
            .is_empty(),
        "delegation parent contains processes; move service into manager before enabling controllers"
    );
    ensure!(
        parent.join("cgroup.kill").is_file(),
        "kernel cgroup.kill support is required"
    );
    Ok(())
}
fn oci_cgroup_path(path: &Path) -> Result<String> {
    validate_absolute(path)?;
    let relative = path
        .strip_prefix(CGROUP_ROOT)
        .context("cgroup is outside cgroup-v2 hierarchy")?;
    ensure!(
        !relative.as_os_str().is_empty(),
        "cannot use the host cgroup root"
    );
    Ok(format!(
        "/{}",
        relative.to_str().context("cgroup path is not UTF-8")?
    ))
}
pub(crate) fn write_control(path: &Path, value: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .with_context(|| format!("open cgroup control {}", path.display()))?;
    file.write_all(value.as_bytes())
        .with_context(|| format!("set cgroup control {}", path.display()))?;
    Ok(())
}
fn configure_cgroup(path: &Path, limits: Limits) -> Result<()> {
    write_control(
        &path.join("cpu.max"),
        &format!("{} 100000", u64::from(limits.cpu_millis) * 100),
    )?;
    write_control(
        &path.join("cpu.weight"),
        &crate::resources::cpu_weight(limits.cpu_request_millis).to_string(),
    )?;
    write_control(
        &path.join("memory.low"),
        &(limits.memory_request_bytes & !4095).to_string(),
    )?;
    write_control(
        &path.join("memory.max"),
        &(limits.memory_bytes & !4095).to_string(),
    )?;
    write_control(&path.join("memory.swap.max"), "0")?;
    write_control(&path.join("memory.oom.group"), "1")?;
    write_control(&path.join("pids.max"), &limits.pids.to_string())?;
    verify_limits(path, limits)
}
fn verify_limits(path: &Path, limits: Limits) -> Result<()> {
    for (name, expected) in [
        (
            "cpu.max",
            format!("{} 100000", u64::from(limits.cpu_millis) * 100),
        ),
        (
            "cpu.weight",
            crate::resources::cpu_weight(limits.cpu_request_millis).to_string(),
        ),
        (
            "memory.low",
            (limits.memory_request_bytes & !4095).to_string(),
        ),
        ("memory.max", (limits.memory_bytes & !4095).to_string()),
        ("memory.swap.max", "0".into()),
        ("memory.oom.group", "1".into()),
        ("pids.max", limits.pids.to_string()),
    ] {
        ensure!(
            fs::read_to_string(path.join(name))?.trim() == expected,
            "runtime resource limit {name} was not enforced"
        );
    }
    Ok(())
}
pub(crate) fn verify_process_cgroup(pid: u64, cgroup: &Path) -> Result<()> {
    ensure!(pid > 0 && pid <= i32::MAX as u64, "invalid sentry PID");
    let process_cgroup = parse_self_cgroup(&fs::read_to_string(format!("/proc/{pid}/cgroup"))?)?;
    let expected = oci_cgroup_path(cgroup)?;
    ensure!(
        process_cgroup.starts_with(Path::new(&expected)),
        IdentityMismatch("runtime process is outside the resource-limited cgroup".into())
    );
    ensure!(populated(cgroup)?, "runtime cgroup is unexpectedly empty");
    Ok(())
}
/// (read, write), both close-on-exec.
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("create readiness pipe");
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}
fn set_nonblocking(fd: &OwnedFd) -> Result<()> {
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    ensure!(
        flags >= 0
            && unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } == 0,
        "set readiness pipe non-blocking: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}
/// An adopted helper and the pidfd that pins it.
struct Sidecar {
    pid: i32,
    pidfd: OwnedFd,
}

/// The last PID allocated in this PID namespace: until PIDs wrap at
/// `pid_max`, every process started later has a higher one.
fn last_pid() -> Option<i32> {
    fs::read_to_string("/proc/sys/kernel/ns_last_pid")
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// The processes in this process's own cgroup (v2).
fn own_cgroup_pids() -> Result<Vec<i32>> {
    let cgroup = process_cgroup(std::process::id() as i32).context("find this service's cgroup")?;
    let procs =
        fs::read_to_string(cgroup.join("cgroup.procs")).context("list this service's cgroup")?;
    Ok(procs.lines().filter_map(|line| line.parse().ok()).collect())
}

/// Every process started after PID `before` (all of them if PIDs wrapped
/// since, or `before` is unknown), from /proc.
fn pids_since(before: Option<i32>) -> Result<Vec<i32>> {
    let since = before.filter(|before| last_pid().is_some_and(|last| last >= *before));
    let mut pids = Vec::new();
    for entry in fs::read_dir("/proc").context("list /proc")? {
        let entry = entry.context("list /proc")?;
        if let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse().ok())
            && since.is_none_or(|since| pid > since)
        {
            pids.push(pid);
        }
    }
    Ok(pids)
}

/// Those of `candidates` that are this process's children with `comm`
/// `name`, from `/proc/PID/stat` (this kernel has no
/// `/proc/PID/task/TID/children`).
fn children_named(name: &str, candidates: &[i32]) -> Vec<i32> {
    let me = std::process::id() as i32;
    candidates
        .iter()
        .copied()
        .filter(|pid| {
            // A process that is gone meanwhile was not one of them.
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| parse_stat(&stat) == Some((name, me)))
        })
        .collect()
}

/// `comm` and the parent PID from `/proc/PID/stat`: `PID (COMM) STATE PPID …`,
/// where COMM may itself hold spaces and parentheses.
fn parse_stat(stat: &str) -> Option<(&str, i32)> {
    let comm = stat.get(stat.find('(')? + 1..stat.rfind(')')?)?;
    let mut fields = stat.get(stat.rfind(')')? + 1..)?.split_whitespace();
    let _state = fields.next()?;
    Some((comm, fields.next()?.parse().ok()?))
}

/// The live processes `pid` holds pidfds of (`Pid:` in their fdinfo, -1 once
/// the process has exited); none once `pid` has exited itself.
fn pidfd_targets(pid: i32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fdinfo")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .filter_map(|info| {
            info.lines()
                .find_map(|line| line.strip_prefix("Pid:"))
                .and_then(|value| value.trim().parse().ok())
        })
        .filter(|target: &i32| *target > 0)
        .collect()
}

/// A process's cgroup-v2 directory.
fn process_cgroup(pid: i32) -> Option<PathBuf> {
    let contents = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let relative = contents.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(Path::new(CGROUP_ROOT).join(relative.trim_start_matches('/')))
}

/// Let adopted helpers exit on their own within `grace`, kill the rest
/// through their pidfds (never a PID that may have been reused), and reap
/// them all.
async fn reap_sidecars(sidecars: Vec<Sidecar>, grace: Duration) -> Result<()> {
    let end = Instant::now() + grace;
    while !all_exited(&sidecars)? && Instant::now() < end {
        sleep(Duration::from_millis(10)).await;
    }
    for sidecar in &sidecars {
        if exited(&sidecar.pidfd)? {
            continue;
        }
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                sidecar.pidfd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if sent != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Err(std::io::Error::last_os_error()).context("kill runsc helper");
        }
    }
    let pidfds: Vec<OwnedFd> = sidecars.into_iter().map(|sidecar| sidecar.pidfd).collect();
    reap_pidfds(&pidfds).await
}

fn all_exited(sidecars: &[Sidecar]) -> Result<bool> {
    for sidecar in sidecars {
        if !exited(&sidecar.pidfd)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Serialize only an incarnation's own lifecycle. The weak index retains no
/// finished operation locks; unrelated launches/probes never block each other.
#[derive(Default)]
pub(crate) struct OperationLocks {
    locks: StdMutex<BTreeMap<String, Weak<Mutex<()>>>>,
}

impl OperationLocks {
    fn for_id(&self, id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().unwrap();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(id).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(id.into(), Arc::downgrade(&lock));
        lock
    }

    pub(crate) async fn lock(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.for_id(id).lock_owned().await
    }

    pub(crate) fn try_lock(
        &self,
        id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, tokio::sync::TryLockError> {
        self.for_id(id).try_lock_owned()
    }
}

/// Test-only substitutes for OS process evidence and a delayed control reply.
/// Owned bundle decoding, directory inode checks, cgroup.events parsing and the
/// complete public observe decision remain real. No root, runtime, /proc edits,
/// shell helpers or sockets are needed to exercise their interleavings.
#[cfg(test)]
pub(crate) struct ObservationFixture {
    pub(crate) bundle_uid: u32,
    pub(crate) process: Arc<ObservationProcessFixture>,
    reply: StdMutex<Value>,
    calls: std::sync::atomic::AtomicUsize,
    delayed: std::sync::atomic::AtomicBool,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
    state_error: std::sync::atomic::AtomicI32,
}

#[cfg(test)]
impl ObservationFixture {
    pub(crate) fn new(bundle_uid: u32, cgroup: PathBuf, reply: Value) -> Self {
        Self {
            bundle_uid,
            process: Arc::new(ObservationProcessFixture {
                dead: std::sync::atomic::AtomicBool::new(false),
                cgroup: StdMutex::new(cgroup),
                membership_checks: std::sync::atomic::AtomicUsize::new(0),
            }),
            reply: StdMutex::new(reply),
            calls: std::sync::atomic::AtomicUsize::new(0),
            delayed: std::sync::atomic::AtomicBool::new(false),
            entered: tokio::sync::Semaphore::new(0),
            release: tokio::sync::Semaphore::new(0),
            state_error: std::sync::atomic::AtomicI32::new(0),
        }
    }

    pub(crate) fn delay_state(&self) {
        self.delayed
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) async fn state_entered(&self) -> Result<()> {
        timeout(Duration::from_secs(5), self.entered.acquire())
            .await
            .context("observation never reached its state probe")??
            .forget();
        Ok(())
    }

    pub(crate) fn release_state(&self) {
        self.release.add_permits(1);
    }

    pub(crate) fn state_calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub(crate) fn fail_state(&self, errno: i32) {
        self.state_error
            .store(errno, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) async fn state(&self) -> Result<Value> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.delayed.load(std::sync::atomic::Ordering::SeqCst) {
            self.entered.add_permits(1);
            timeout(Duration::from_secs(5), self.release.acquire())
                .await
                .context("observation state reply was never released")??
                .forget();
        }
        let errno = self.state_error.load(std::sync::atomic::Ordering::SeqCst);
        if errno != 0 {
            return Err(std::io::Error::from_raw_os_error(errno)).context("fixture state probe");
        }
        Ok(self.reply.lock().unwrap().clone())
    }
}

#[cfg(test)]
pub(crate) struct ObservationProcessFixture {
    dead: std::sync::atomic::AtomicBool,
    cgroup: StdMutex<PathBuf>,
    membership_checks: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl ObservationProcessFixture {
    pub(crate) fn set_exited(&self, dead: bool) {
        self.dead.store(dead, std::sync::atomic::Ordering::SeqCst);
    }

    pub(crate) fn move_to(&self, cgroup: PathBuf) {
        *self.cgroup.lock().unwrap() = cgroup;
    }

    pub(crate) fn membership_checks(&self) -> usize {
        self.membership_checks
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn exited(&self) -> Result<bool> {
        Ok(self.dead.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn verify_cgroup(&self, expected: &Path) -> Result<()> {
        self.membership_checks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ensure!(!self.exited()?, "owned lifecycle process exited");
        ensure!(
            self.cgroup.lock().unwrap().as_path() == expected,
            IdentityMismatch("runtime process is outside the resource-limited cgroup".into())
        );
        ensure!(populated(expected)?, "runtime cgroup is unexpectedly empty");
        Ok(())
    }
}

/// One owned lifecycle process, pinned before observing its state. The task
/// holds no strong runtime owner; dropping the runtime aborts the wait. It never
/// reaps (teardown still owns that), and publishes an exit hint only on POLLIN.
/// An unreadable/invalid pidfd is uncertainty, not proof of death.
pub(crate) struct ExitWatch {
    handle: RuntimeHandle,
    process: OwnedFd,
    task: tokio::task::JoinHandle<()>,
    #[cfg(test)]
    fixture: Option<Arc<ObservationProcessFixture>>,
}

impl ExitWatch {
    pub(crate) fn new(
        handle: RuntimeHandle,
        process: OwnedFd,
        exits: broadcast::Sender<RuntimeExit>,
        on_exit: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<Self> {
        use tokio::io::{Interest, unix::AsyncFd};
        let ready = AsyncFd::with_interest(process.try_clone()?, Interest::READABLE)?;
        let incarnation = handle.id.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok(mut guard) = ready.readable().await else {
                    return;
                };
                match exited(guard.get_inner()) {
                    Ok(true) => break,
                    Ok(false) => guard.clear_ready(),
                    Err(_) => return,
                }
            }
            on_exit.await;
            let _ = exits.send(RuntimeExit { incarnation });
        });
        Ok(Self {
            handle,
            process,
            task,
            #[cfg(test)]
            fixture: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn for_observation_test(
        handle: RuntimeHandle,
        fixture: Arc<ObservationProcessFixture>,
    ) -> Result<Self> {
        Ok(Self {
            handle,
            // Never polled: the injected fixture supplies only process evidence.
            process: tempfile::tempfile()?.into(),
            task: tokio::spawn(std::future::pending()),
            fixture: Some(fixture),
        })
    }

    pub(crate) fn verify_identity(&self, handle: &RuntimeHandle) -> Result<()> {
        ensure!(
            &self.handle == handle,
            IdentityMismatch(format!(
                "watched incarnation identity changed: {}",
                handle.id
            ))
        );
        Ok(())
    }

    pub(crate) fn exited(&self) -> Result<bool> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return fixture.exited();
        }
        exited(&self.process)
    }

    pub(crate) fn verify_cgroup(&self) -> Result<()> {
        #[cfg(test)]
        if let Some(fixture) = &self.fixture {
            return fixture.verify_cgroup(&self.handle.cgroup);
        }
        ensure!(!self.exited()?, "owned lifecycle process exited");
        let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", self.process.as_raw_fd()))?;
        let pid: u64 = info
            .lines()
            .find_map(|line| line.strip_prefix("Pid:"))
            .context("pidfd has no process identity")?
            .trim()
            .parse()
            .context("pidfd process identity is unavailable")?;
        verify_process_cgroup(pid, &self.handle.cgroup)?;
        // The numeric lookup above is safe only while this exact pinned
        // process remains alive. Exit/PID reuse cannot validate a replacement.
        ensure!(
            !self.exited()?,
            "owned lifecycle process exited during cgroup verification"
        );
        Ok(())
    }
}

impl Drop for ExitWatch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn owned_bundle_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir(),
                IdentityMismatch("runtime bundle is not a directory".into())
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("inspect owned runtime bundle"),
    }
}

/// `populated=0` covers every descendant, unlike an empty cgroup.procs file.
/// Only NotFound is absence; access errors must reach Unknown, never Absent.
/// Callers validate the exact owned cgroup inode before and after this probe.
pub(crate) fn writer_cgroup_empty(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_dir(),
                IdentityMismatch("writer cgroup is not a directory".into())
            );
            Ok(!populated(path)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).context("inspect owned writer cgroup"),
    }
}

pub(crate) fn writer_cgroup_populated(path: &Path) -> Result<bool> {
    Ok(!writer_cgroup_empty(path)?)
}

/// A pidfd polls readable once its process has exited.
pub(crate) fn exited(pidfd: &OwnedFd) -> Result<bool> {
    let mut poll = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    if ready < 0 {
        return Err(std::io::Error::last_os_error()).context("poll runtime pidfd");
    }
    ensure!(
        poll.revents & (libc::POLLNVAL | libc::POLLERR) == 0,
        "runtime pidfd poll failed ({})",
        poll.revents
    );
    Ok(ready > 0 && poll.revents & libc::POLLIN != 0)
}
pub(crate) fn populated(path: &Path) -> Result<bool> {
    let contents = fs::read_to_string(path.join("cgroup.events"))?;
    for line in contents.lines() {
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["populated", "0"] => return Ok(false),
            ["populated", "1"] => return Ok(true),
            _ => {}
        }
    }
    bail!("cgroup.events lacks a valid populated field")
}
pub(crate) fn cgroup_pids(path: &Path) -> Result<BTreeSet<i32>> {
    let mut pids = BTreeSet::new();
    for line in fs::read_to_string(path.join("cgroup.procs"))?.lines() {
        let pid: i32 = line.parse().context("invalid cgroup process ID")?;
        ensure!(pid > 0, "invalid cgroup process ID");
        pids.insert(pid);
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            pids.extend(cgroup_pids(&entry.path())?);
        }
    }
    Ok(pids)
}
pub(crate) fn remove_cgroup_tree(path: &Path) -> Result<()> {
    ensure!(!populated(path)?, "refusing to remove populated cgroup");
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_cgroup_tree(&entry.path())?;
        }
    }
    fs::remove_dir(path).context("remove empty runtime cgroup")
}
/// The incarnation operation lock excludes new captures while reaping. Keep
/// the original pins until success: timeout or cancellation must not erase
/// evidence of a still-live writer outside the now-empty cgroup.
pub(crate) async fn reap_owned_pidfds(
    owned: &StdMutex<BTreeMap<String, Vec<OwnedFd>>>,
    id: &str,
) -> Result<()> {
    let descriptors = owned
        .lock()
        .unwrap()
        .get(id)
        .map(|descriptors| {
            descriptors
                .iter()
                .map(OwnedFd::try_clone)
                .collect::<std::io::Result<Vec<_>>>()
        })
        .transpose()?;
    if let Some(descriptors) = descriptors {
        reap_pidfds(&descriptors).await?;
        owned.lock().unwrap().remove(id);
    }
    Ok(())
}

pub(crate) async fn reap_pidfds(descriptors: &[OwnedFd]) -> Result<()> {
    let end = Instant::now() + KILL_TIMEOUT;
    let mut pending = descriptors.iter().collect::<Vec<_>>();
    while !pending.is_empty() {
        let mut remaining = Vec::new();
        for descriptor in pending {
            let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PIDFD,
                    descriptor.as_raw_fd() as u32,
                    &mut status,
                    libc::WEXITED | libc::WNOHANG,
                )
            };
            if result == 0 {
                if unsafe { status.si_pid() } == 0 {
                    remaining.push(descriptor);
                }
                continue;
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => remaining.push(descriptor),
                Some(libc::ECHILD) => {
                    // Adoption can lag the cgroup's populated=0 notification.
                    // Once readable, this exact process is dead (or was already
                    // reaped); never substitute a numeric, potentially reused PID.
                    if !exited(descriptor)? {
                        remaining.push(descriptor);
                    }
                }
                _ => return Err(error).context("reap owned runtime process"),
            }
        }
        pending = remaining;
        if !pending.is_empty() {
            ensure!(
                Instant::now() < end,
                "runtime processes did not exit/reap within the teardown deadline"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
    Ok(())
}

/// Entries this module (or runsc on its behalf) creates in a bundle.
fn bundle_entry_allowed(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some(
            "identity.json"
                | "config.json"
                | "bridge.json"
                | "runtime.log"
                | PID_FILE
                | RESOLV_CONF
                | TEMPORARY
        )
    )
}

/// Names in a bundle: module-created regular, single-link files and the
/// root-owned temporary directory. Symlinks are never accepted or followed.
fn safe_bundle_entries(bundle: &Path) -> Result<Vec<std::ffi::OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(bundle)? {
        let entry = entry?;
        let name = entry.file_name();
        ensure!(
            bundle_entry_allowed(&name),
            "unexpected runtime bundle entry: {}",
            entry.path().display()
        );
        let metadata = fs::symlink_metadata(entry.path())?;
        // runsc fchowns donated container stdio to its unprivileged
        // sandbox user, so the log may not be root-owned. It was created
        // here inside the private bundle; only its type and links matter.
        let owner_ok = metadata.uid() == 0 || name == "runtime.log";
        let kind_ok = if name == TEMPORARY {
            metadata.is_dir() && metadata.mode() & 0o7777 == 0o1777
        } else {
            metadata.is_file() && metadata.nlink() == 1
        };
        ensure!(kind_ok && owner_ok, "unsafe runtime bundle entry");
        names.push(name);
    }
    Ok(names)
}

/// No decodable identity. Within one boot identity is complete before any
/// other bundle file exists, so this means `launch` never got past writing it
/// (or `delete` was interrupted). Bundle files are not fsynced, so after a
/// host crash any file may be torn or missing — but then nothing the bundle
/// describes survived either. Unknown entries are never torn.
fn torn_reservation(names: &[std::ffi::OsString], identity: Option<&[u8]>) -> bool {
    names.iter().all(|name| bundle_entry_allowed(name))
        && identity.is_none_or(|bytes| serde_json::from_slice::<RuntimeHandle>(bytes).is_err())
}

pub(crate) struct CommandOutput {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}
fn successful(output: &CommandOutput, phase: &str) -> Result<()> {
    ensure!(
        output.status.success(),
        "runsc {phase} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}
struct CommandGroup(Option<i32>);
impl Drop for CommandGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // Armed only until the leader's wait completes, so its PID cannot
            // have been recycled. Only this helper's process group is targeted.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}
/// Anonymous, close-on-exec capture file. Unlike a pipe, completion never
/// depends on EOF, which a daemonized runsc descendant could hold off forever.
fn capture_file(name: &str) -> Result<File> {
    let name = CString::new(name)?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("create runsc capture file");
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn read_capture(mut file: File, offset: u64) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let length = file.metadata()?.len().saturating_sub(offset);
    ensure!(
        length <= OUTPUT_LIMIT as u64,
        "runsc output exceeded {} bytes",
        OUTPUT_LIMIT
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut output = Vec::new();
    file.take(length).read_to_end(&mut output)?;
    Ok(output)
}
/// Completion is the CLI's own exit, never output EOF. The caller decides which
/// descriptors the CLI (and anything it daemonizes) may inherit.
async fn wait_bounded(mut command: Command, deadline: Duration) -> Result<ExitStatus> {
    command.kill_on_drop(true).process_group(0);
    let mut child = command.spawn().context("spawn runsc control command")?;
    // Drop the parent's copies of the child's stdio now.
    drop(command);
    let mut group = CommandGroup(child.id().map(|pid| pid as i32));
    match timeout(deadline, child.wait()).await {
        Ok(Ok(status)) => {
            group.0 = None;
            Ok(status)
        }
        failure => {
            drop(group);
            let _ = child.start_kill();
            let _ = timeout(KILL_TIMEOUT, child.wait()).await;
            match failure {
                Err(_) => bail!(
                    "runsc control command timed out after {}s",
                    deadline.as_secs()
                ),
                Ok(Err(error)) => Err(error).context("wait for runsc control command"),
                Ok(Ok(_)) => unreachable!(),
            }
        }
    }
}
pub(crate) async fn command_output(
    mut command: Command,
    deadline: Duration,
) -> Result<CommandOutput> {
    let stdout = capture_file("runsc-stdout")?;
    let stderr = capture_file("runsc-stderr")?;
    command
        .stdout(Stdio::from(stdout.try_clone()?))
        .stderr(Stdio::from(stderr.try_clone()?));
    let status = wait_bounded(command, deadline).await?;
    Ok(CommandOutput {
        status,
        stdout: read_capture(stdout, 0)?,
        stderr: read_capture(stderr, 0)?,
    })
}

// Needed only for service-owned directory creation; never used to traverse an
// untrusted image (that path uses mkdirat/openat above).
use std::os::unix::fs::DirBuilderExt;

#[cfg(test)]
pub(crate) mod owned_observation_tests {
    use super::*;
    use crate::backend::RuntimeOps;

    pub(crate) struct Fixture {
        pub(crate) _directory: tempfile::TempDir,
        pub(crate) runtime: Arc<dyn RuntimeOps>,
        pub(crate) handle: RuntimeHandle,
        pub(crate) evidence: Arc<ObservationFixture>,
    }

    pub(crate) fn prepare(
        bundle: PathBuf,
        cgroup: PathBuf,
        profile: &str,
        reply: Value,
    ) -> (RuntimeHandle, Arc<ObservationFixture>) {
        fs::create_dir_all(&bundle).unwrap();
        fs::set_permissions(&bundle, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(&cgroup).unwrap();
        fs::write(cgroup.join("cgroup.events"), "populated 1\n").unwrap();
        let metadata = fs::metadata(&bundle).unwrap();
        let handle = RuntimeHandle {
            id: "inc-a".into(),
            bundle,
            cgroup,
            asset_id: "0".repeat(64),
            bundle_inode: metadata.ino(),
            cgroup_inode: 0,
            profile: profile.into(),
        };
        let handle = RuntimeHandle {
            cgroup_inode: fs::metadata(&handle.cgroup).unwrap().ino(),
            ..handle
        };
        write_json(
            &handle.bundle.join("identity.json"),
            &serde_json::to_value(&handle).unwrap(),
        )
        .unwrap();
        let evidence = Arc::new(ObservationFixture::new(
            metadata.uid(),
            handle.cgroup.clone(),
            reply,
        ));
        (handle, evidence)
    }

    /// Both concrete backends run this suite through RuntimeOps::observe, never
    /// through an enum-returning FakeRuntime. Only privileged OS evidence and
    /// the control reply are substituted; disk identity and writer checks run.
    pub(crate) async fn assert_contract(make: impl Fn(&str) -> Fixture) {
        for (state, expected) in [
            ("running", RuntimeObservation::Running),
            ("paused", RuntimeObservation::Paused),
        ] {
            let fixture = make(state);
            assert_eq!(
                fixture.runtime.observe(&fixture.handle.id).await.unwrap(),
                expected,
                "owned {state}"
            );
            assert_eq!(
                fixture.evidence.state_calls(),
                1,
                "must inspect actual control state"
            );
            assert_eq!(
                fixture.evidence.process.membership_checks(),
                2,
                "membership must be checked before AND after the awaited control probe"
            );
        }
        for (dead, populated, expected) in [
            (false, false, "unknown"),
            (true, true, "unknown"),
            (true, false, "absent"),
        ] {
            let fixture = make("running");
            fixture.evidence.process.set_exited(dead);
            fs::write(
                fixture.handle.cgroup.join("cgroup.events"),
                format!("populated {}\n", u8::from(populated)),
            )
            .unwrap();
            let observed = fixture.runtime.observe(&fixture.handle.id).await.unwrap();
            match expected {
                "absent" => assert_eq!(observed, RuntimeObservation::Absent),
                _ => assert!(
                    matches!(observed, RuntimeObservation::Unknown { .. }),
                    "dead={dead}, populated={populated}: {observed:?}"
                ),
            }
            assert_eq!(
                fixture.evidence.state_calls(),
                0,
                "physical writer proof precedes stale runtime bookkeeping"
            );
            assert!(fixture.handle.bundle.join("identity.json").is_file());
            assert!(
                fixture.handle.cgroup.is_dir(),
                "observation never cleans up owned resources"
            );
        }
        let fixture = make("running");
        fs::remove_file(fixture.handle.cgroup.join("cgroup.events")).unwrap();
        fixture.evidence.process.set_exited(true);
        assert!(matches!(
            fixture.runtime.observe(&fixture.handle.id).await.unwrap(),
            RuntimeObservation::Unknown { .. }
        ));
        assert_eq!(
            fixture.evidence.state_calls(),
            0,
            "missing cgroup.events is not proof of writer absence"
        );

        for errno in [libc::EACCES, libc::EPERM] {
            let fixture = make("running");
            fixture.evidence.fail_state(errno);
            assert!(matches!(
                fixture.runtime.observe(&fixture.handle.id).await.unwrap(),
                RuntimeObservation::Unknown { .. }
            ));
            assert_eq!(fixture.evidence.state_calls(), 1);
            assert!(fixture.handle.bundle.join("identity.json").is_file());
        }
        for race in [
            "exit",
            "remaining-writer",
            "empty-cgroup",
            "cgroup-identity",
            "bundle-identity",
            "membership",
        ] {
            let fixture = make("running");
            fixture.evidence.delay_state();
            let runtime = fixture.runtime.clone();
            let id = fixture.handle.id.clone();
            let observing = tokio::spawn(async move { runtime.observe(&id).await });
            fixture.evidence.state_entered().await.unwrap();
            assert_eq!(fixture.evidence.process.membership_checks(), 1);
            match race {
                "exit" => {
                    fixture.evidence.process.set_exited(true);
                    fs::write(fixture.handle.cgroup.join("cgroup.events"), "populated 0\n")
                        .unwrap();
                }
                "remaining-writer" => fixture.evidence.process.set_exited(true),
                "empty-cgroup" => {
                    fs::write(fixture.handle.cgroup.join("cgroup.events"), "populated 0\n").unwrap()
                }
                "cgroup-identity" => {
                    fs::rename(
                        &fixture.handle.cgroup,
                        fixture.handle.cgroup.with_extension("retired"),
                    )
                    .unwrap();
                    fs::create_dir(&fixture.handle.cgroup).unwrap();
                    fs::write(fixture.handle.cgroup.join("cgroup.events"), "populated 1\n")
                        .unwrap();
                }
                "bundle-identity" => {
                    let retired = fixture.handle.bundle.with_extension("retired");
                    fs::rename(&fixture.handle.bundle, &retired).unwrap();
                    fs::create_dir(&fixture.handle.bundle).unwrap();
                    fs::set_permissions(&fixture.handle.bundle, fs::Permissions::from_mode(0o700))
                        .unwrap();
                    fs::copy(
                        retired.join("identity.json"),
                        fixture.handle.bundle.join("identity.json"),
                    )
                    .unwrap();
                }
                "membership" => fixture
                    .evidence
                    .process
                    .move_to(fixture.handle.cgroup.with_extension("foreign")),
                _ => unreachable!(),
            }
            fixture.evidence.release_state();
            let observed = timeout(Duration::from_secs(5), observing)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if matches!(race, "cgroup-identity" | "bundle-identity" | "membership") {
                assert!(
                    matches!(observed, RuntimeObservation::IdentityMismatch { .. }),
                    "{race}: {observed:?}"
                );
            } else {
                assert!(
                    matches!(observed, RuntimeObservation::Unknown { .. }),
                    "{race}: {observed:?}"
                );
            }
            assert_eq!(fixture.evidence.state_calls(), 1);
            assert!(fixture.handle.bundle.join("identity.json").is_file());
            if race == "exit" {
                assert_eq!(
                    fixture.runtime.observe(&fixture.handle.id).await.unwrap(),
                    RuntimeObservation::Absent,
                    "a fresh pass may establish writer absence; the delayed old Running reply may not"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn resources() -> RuntimeResources {
        RuntimeResources {
            cpu_millis: Some(2500),
            memory_bytes: Some(512 * 1024 * 1024),
            disk_bytes: None,
            pids_limit: 256,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        }
    }

    fn observation_runtime(directory: &Path, command: &str) -> Runtime {
        let runsc = directory.join("fake-observe-runsc");
        fs::write(&runsc, format!("#!/bin/sh\n{command}\n")).unwrap();
        fs::set_permissions(&runsc, fs::Permissions::from_mode(0o755)).unwrap();
        Runtime::for_test(RuntimeConfig {
            runsc,
            state_dir: directory.join("state"),
            bundles_dir: directory.join("bundles"),
            assets_dir: directory.join("assets"),
            guestd: PathBuf::from("/unused"),
            cgroup_parent: directory.join("cgroups"),
        })
    }

    fn observation_handle(directory: &Path) -> RuntimeHandle {
        RuntimeHandle {
            id: "inc-a".into(),
            bundle: directory.join("bundle"),
            cgroup: directory.join("cgroup"),
            asset_id: "0".repeat(64),
            bundle_inode: 1,
            cgroup_inode: 2,
            profile: SECURITY_PROFILE.into(),
        }
    }

    #[tokio::test]
    async fn owned_runsc_observation_revalidates_real_bundle_and_writer_evidence() {
        owned_observation_tests::assert_contract(|state| {
            let directory = tempfile::tempdir().unwrap();
            let mut runtime = Runtime::for_test(RuntimeConfig {
                runsc: PathBuf::from("/unused-runsc"),
                state_dir: directory.path().join("state"),
                bundles_dir: directory.path().join("bundles"),
                assets_dir: directory.path().join("assets"),
                guestd: PathBuf::from("/unused-guestd"),
                cgroup_parent: directory.path().join("cgroups"),
            });
            let (handle, evidence) = owned_observation_tests::prepare(
                runtime.bundle("inc-a"),
                runtime.cgroup("inc-a"),
                SECURITY_PROFILE,
                json!({"id": "inc-a", "status": state}),
            );
            Arc::get_mut(&mut runtime.inner)
                .unwrap()
                .observation_fixture = Some(evidence.clone());
            runtime.inner.watches.lock().unwrap().insert(
                handle.id.clone(),
                ExitWatch::for_observation_test(handle.clone(), evidence.process.clone()).unwrap(),
            );
            owned_observation_tests::Fixture {
                _directory: directory,
                runtime: Arc::new(runtime),
                handle,
                evidence,
            }
        })
        .await;
    }

    #[tokio::test]
    async fn observations_are_per_incarnation_and_missing_requires_owned_writer_exclusion() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = observation_runtime(directory.path(), "printf '[]\\n'");
        let other_operation = runtime.inner.operations.lock("inc-b").await;
        assert_eq!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::Absent
        );
        let own_operation = runtime.inner.operations.lock("inc-a").await;
        assert!(matches!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::Unknown { .. }
        ));
        drop(own_operation);
        drop(other_operation);
        fs::create_dir_all(runtime.cgroup("inc-a")).unwrap();
        fs::write(
            runtime.cgroup("inc-a").join("cgroup.events"),
            "populated 0\n",
        )
        .unwrap();
        assert!(
            matches!(
                runtime.observe("inc-a").await.unwrap(),
                RuntimeObservation::IdentityMismatch { .. }
            ),
            "an orphan cgroup is not silently claimed"
        );
    }

    #[tokio::test]
    async fn failed_runtime_inventory_is_unknown_not_absent() {
        for command in ["exit 1", "printf 'invalid-json\\n'", "printf '{}\\n'"] {
            let directory = tempfile::tempdir().unwrap();
            let runtime = observation_runtime(directory.path(), command);
            assert!(
                matches!(
                    runtime.observe("inc-a").await.unwrap(),
                    RuntimeObservation::Unknown { .. }
                ),
                "{command}"
            );
        }
    }

    #[test]
    fn writer_exclusion_requires_readable_valid_cgroup_events_and_rejects_symlinks() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("writer");
        assert!(writer_cgroup_empty(&path).unwrap());
        fs::create_dir(&path).unwrap();
        assert!(
            writer_cgroup_empty(&path).is_err(),
            "missing events in an existing cgroup is not absence"
        );
        fs::write(path.join("cgroup.events"), "populated 1\n").unwrap();
        assert!(!writer_cgroup_empty(&path).unwrap());
        fs::write(path.join("cgroup.events"), "populated invalid\n").unwrap();
        assert!(writer_cgroup_empty(&path).is_err());
        fs::write(path.join("cgroup.events"), "populated 0\n").unwrap();
        assert!(writer_cgroup_empty(&path).unwrap());
        let link = directory.path().join("replacement");
        symlink(&path, &link).unwrap();
        assert!(matches!(
            RuntimeObservation::failed(writer_cgroup_empty(&link).unwrap_err()),
            RuntimeObservation::IdentityMismatch { .. }
        ));
        assert!(matches!(
            RuntimeObservation::failed(owned_bundle_present(&link).unwrap_err()),
            RuntimeObservation::IdentityMismatch { .. }
        ));
        // A synthetic permission error is deterministic even when the unit
        // suite runs as root; chmod-based permission tests would not be.
        for code in [libc::EACCES, libc::EPERM, libc::ENOENT] {
            let error = std::io::Error::from_raw_os_error(code);
            assert!(matches!(
                RuntimeObservation::failed(error.into()),
                RuntimeObservation::Unknown { .. }
            ));
        }
    }

    #[tokio::test]
    async fn exit_watch_pins_identity_not_pid_files_and_publishes_once_without_reaping() {
        let directory = tempfile::tempdir().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = child.id().unwrap();
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) };
        assert!(raw >= 0);
        let process = unsafe { OwnedFd::from_raw_fd(raw as i32) };
        let handle = observation_handle(directory.path());
        let (exits, mut receiver) = broadcast::channel(4);
        let watch = ExitWatch::new(handle.clone(), process, exits, async {}).unwrap();
        assert!(!watch.exited().unwrap());
        // A stale numeric PID, even one rewritten to name a live process,
        // cannot change the pinned incarnation's process identity.
        fs::write(
            directory.path().join(PID_FILE),
            std::process::id().to_string(),
        )
        .unwrap();
        let mut replacement = handle.clone();
        replacement.cgroup_inode += 1;
        assert!(matches!(
            RuntimeObservation::failed(watch.verify_identity(&replacement).unwrap_err()),
            RuntimeObservation::IdentityMismatch { .. }
        ));
        drop(child.stdin.take());
        let event = timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            event,
            RuntimeExit {
                incarnation: handle.id
            }
        );
        assert!(watch.exited().unwrap());
        assert!(matches!(
            receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
        ));
        // The watcher observed exit but did not reap Tokio's child.
        child.wait().await.unwrap();
        assert!(watch.exited().unwrap());
    }

    #[tokio::test]
    async fn missing_files_do_not_override_a_live_owned_pidfd_and_membership_is_rechecked() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = observation_runtime(directory.path(), "printf '[]\\n'");
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as i32, 0) };
        assert!(raw >= 0);
        let mut handle = observation_handle(directory.path());
        handle.cgroup = PathBuf::from("/sys/fs/cgroup/bruh-not-our-cgroup");
        runtime
            .watch_exit(&handle, unsafe { OwnedFd::from_raw_fd(raw as i32) })
            .unwrap();
        assert!(matches!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::Unknown { .. }
        ));
        let mismatch = {
            let watches = runtime.inner.watches.lock().unwrap();
            watches["inc-a"].verify_cgroup().unwrap_err()
        };
        assert!(matches!(
            RuntimeObservation::failed(mismatch),
            RuntimeObservation::IdentityMismatch { .. }
        ));
        runtime.inner.watches.lock().unwrap().remove("inc-a");
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as i32, 0) };
        assert!(raw >= 0);
        runtime.inner.reapers.lock().unwrap().insert(
            "inc-a".into(),
            vec![unsafe { OwnedFd::from_raw_fd(raw as i32) }],
        );
        assert!(
            matches!(
                runtime.observe("inc-a").await.unwrap(),
                RuntimeObservation::Unknown { .. }
            ),
            "a still-live captured gofer cannot be ignored when the sentry watch is absent"
        );
    }

    #[tokio::test]
    async fn cancelled_reap_retains_live_writer_pins_and_prevents_false_absence() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = observation_runtime(directory.path(), "printf '[]\\n'");
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, std::process::id() as i32, 0) };
        assert!(raw >= 0);
        runtime.inner.reapers.lock().unwrap().insert(
            "inc-a".into(),
            vec![unsafe { OwnedFd::from_raw_fd(raw as i32) }],
        );
        // This process is alive but not its own waitable child. Reaping waits
        // for its pinned exit, then this timeout cancels that wait.
        assert!(
            timeout(
                Duration::from_millis(20),
                reap_owned_pidfds(&runtime.inner.reapers, "inc-a")
            )
            .await
            .is_err()
        );
        assert_eq!(runtime.inner.reapers.lock().unwrap()["inc-a"].len(), 1);
        assert!(matches!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::Unknown { .. }
        ));
        assert!(
            runtime.stop("inc-a").await.is_err(),
            "cleanup cannot report success after losing writer containment"
        );
    }

    #[tokio::test]
    async fn dangling_cgroup_parent_is_identity_mismatch_not_absence() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = observation_runtime(directory.path(), "printf '[]\\n'");
        symlink(
            directory.path().join("missing-parent"),
            &runtime.inner.config.cgroup_parent,
        )
        .unwrap();
        assert!(matches!(
            runtime.observe("inc-a").await.unwrap(),
            RuntimeObservation::IdentityMismatch { .. }
        ));
    }

    #[tokio::test]
    async fn incarnation_lock_index_reclaims_idle_entries() {
        let locks = OperationLocks::default();
        let first = locks.lock("inc-a").await;
        assert!(locks.try_lock("inc-a").is_err());
        assert!(locks.try_lock("inc-b").is_ok());
        drop(first);
        let next = locks.lock("inc-c").await;
        assert_eq!(locks.locks.lock().unwrap().len(), 1);
        drop(next);
    }

    #[test]
    fn recovery_resolves_only_original_or_pool_incarnations() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("delegated");
        let pool = parent.join("pool");
        fs::create_dir_all(&pool).unwrap();
        let make = |active: PathBuf| {
            Runtime::for_test(RuntimeConfig {
                runsc: "/bin/true".into(),
                state_dir: dir.path().join("state"),
                bundles_dir: dir.path().join("bundles"),
                assets_dir: dir.path().join("assets"),
                guestd: "/bin/true".into(),
                cgroup_parent: active,
            })
        };
        let enabled = make(pool.clone());
        let disabled = make(parent.clone());
        let old = parent.join("bruh-rt-fixture");
        let new = pool.join("bruh-rt-fixture");
        fs::create_dir(&old).unwrap();
        assert_eq!(enabled.existing_cgroup("rt-fixture").unwrap(), old);
        fs::create_dir(&new).unwrap();
        assert!(enabled.existing_cgroup("rt-fixture").is_err());
        assert!(disabled.existing_cgroup("rt-fixture").is_err());
        fs::remove_dir(&old).unwrap();
        assert_eq!(disabled.existing_cgroup("rt-fixture").unwrap(), new);
        fs::remove_dir(&new).unwrap();
        symlink(dir.path().join("missing"), &old).unwrap();
        assert!(enabled.existing_cgroup("rt-fixture").is_err());
        fs::remove_file(&old).unwrap();
        assert_eq!(enabled.existing_cgroup("rt-fixture").unwrap(), new);
    }

    #[test]
    fn request_controls_match_oci_and_kernel_page_rounding() {
        let value = RuntimeResources {
            cpu_request_millis: 500,
            memory_request_bytes: 100_000_001,
            memory_bytes: Some(512 * 1024 * 1024 + 1),
            ..resources()
        };
        let limits = value.limits().unwrap();
        let fixture = tempfile::tempdir().unwrap();
        for name in [
            "cpu.max",
            "cpu.weight",
            "memory.max",
            "memory.low",
            "memory.swap.max",
            "memory.oom.group",
            "pids.max",
        ] {
            fs::write(fixture.path().join(name), "").unwrap();
        }
        configure_cgroup(fixture.path(), limits).unwrap();
        assert_eq!(
            fs::read_to_string(fixture.path().join("cpu.weight")).unwrap(),
            "20"
        );
        assert_eq!(
            fs::read_to_string(fixture.path().join("memory.low")).unwrap(),
            (100_000_001_u64 & !4095).to_string()
        );
        assert!(!fixture.path().join("memory.high").exists());
        let spec = oci_spec(
            "rt-fixture",
            Path::new("/owned/rootfs"),
            Path::new("/owned/assets"),
            Path::new("/owned/tmp"),
            "/service/pool/bruh-rt-fixture",
            limits,
            vec![],
            None,
            None,
        );
        assert_eq!(spec["linux"]["resources"]["cpu"]["shares"], 512);
        assert_eq!(
            spec["linux"]["resources"]["memory"]["reservation"],
            100_000_001_u64 & !4095
        );
        assert_eq!(
            spec["linux"]["resources"]["memory"]["limit"],
            512 * 1024 * 1024
        );
        fs::write(fixture.path().join("cpu.weight"), "100").unwrap();
        assert!(verify_limits(fixture.path(), limits).is_err());
        assert!(
            RuntimeResources {
                cpu_request_millis: 2501,
                ..resources()
            }
            .limits()
            .is_err()
        );
        assert!(
            RuntimeResources {
                memory_request_bytes: 513 << 20,
                ..resources()
            }
            .limits()
            .is_err()
        );
    }

    #[test]
    fn identifiers_cannot_be_flags_paths_or_dot_components() {
        for id in [
            "",
            "--force",
            "../escape",
            "a/b",
            "a.b",
            ".",
            "x\n",
            "a\0b",
            "é",
        ] {
            assert!(validate_id(id).is_err(), "{id:?}");
        }
        assert!(validate_id(&"x".repeat(81)).is_err());
        for id in ["rt-09abc_def", "01234567-89ab-cdef-0123-456789abcdef"] {
            validate_id(id).unwrap();
        }
    }

    #[test]
    fn runsc_rejects_explicit_disk_capacity() {
        assert!(resources().limits().is_ok());
        for disk_bytes in [0, 1 << 30, u64::MAX] {
            let value = RuntimeResources {
                disk_bytes: Some(disk_bytes),
                ..resources()
            };
            assert!(
                value
                    .limits()
                    .unwrap_err()
                    .to_string()
                    .contains("disk_bytes")
            );
        }
    }

    #[test]
    fn resource_defaults_are_bounded_and_bad_limits_fail() {
        let defaults = RuntimeResources {
            cpu_millis: None,
            memory_bytes: None,
            disk_bytes: None,
            pids_limit: 512,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        }
        .limits()
        .unwrap();
        assert_eq!(defaults.cpu_millis, DEFAULT_CPU_MILLIS);
        assert_eq!(defaults.memory_bytes, DEFAULT_MEMORY_BYTES);
        let mut value = resources();
        value.cpu_millis = Some(0);
        assert!(value.limits().is_err());
        value = resources();
        value.memory_bytes = Some(u64::MAX);
        assert!(value.limits().is_err());
        value.memory_bytes = Some(1);
        assert!(value.limits().is_err());
        value = resources();
        value.pids_limit = 0;
        assert!(value.limits().is_err());
    }

    #[test]
    fn generated_spec_is_host_controlled_and_unprivileged() {
        let spec = oci_spec(
            "rt-fixture",
            Path::new("/owned/merged"),
            Path::new("/owned/assets/hash"),
            Path::new("/owned/bundle/tmp"),
            "/service/bruh-rt-fixture",
            resources().limits().unwrap(),
            environment(
                &["HOME=/root".into(), "EXAMPLE=ok".into()],
                &WorkloadIdentity::fallback(),
            )
            .unwrap(),
            None,
            None,
        );
        assert_eq!(
            spec["process"]["args"],
            json!([GUESTD, "init", "--ready-fd", "3"])
        );
        assert_eq!(
            spec["process"]["user"],
            json!({"uid": 1000, "gid": 1000, "additionalGids": []})
        );
        assert_eq!(spec["process"]["noNewPrivileges"], true);
        for set in [
            "bounding",
            "effective",
            "permitted",
            "inheritable",
            "ambient",
        ] {
            assert_eq!(spec["process"]["capabilities"][set], json!([]));
        }
        assert!(spec.get("hooks").is_none());
        assert!(spec.get("annotations").is_none());
        assert_eq!(
            spec["linux"]["resources"]["cpu"],
            json!({"period": 100000, "quota": 250000, "shares": 2560})
        );
        assert_eq!(spec["linux"]["resources"]["pids"]["limit"], 256);
        let namespaces = spec["linux"]["namespaces"].as_array().unwrap();
        assert!(
            namespaces
                .iter()
                .all(|namespace| namespace.get("path").is_none())
        );
        assert!(
            namespaces
                .iter()
                .any(|namespace| namespace["type"] == "network")
        );
        let mounts = spec["mounts"].as_array().unwrap();
        let assets = mounts
            .iter()
            .find(|mount| mount["destination"] == "/opt/bruh")
            .unwrap();
        assert!(assets["options"].as_array().unwrap().contains(&json!("ro")));
        let run = mounts
            .iter()
            .find(|mount| mount["destination"] == "/run/bruh")
            .unwrap();
        assert_eq!(run["type"], "tmpfs");
        let temporary = mounts
            .iter()
            .find(|mount| mount["destination"] == "/tmp")
            .unwrap();
        assert_eq!(temporary["type"], "bind");
        assert_eq!(temporary["source"], "/owned/bundle/tmp");
        assert_eq!(
            temporary["options"],
            json!(["bind", "rprivate", "nosuid", "nodev"])
        );
        for option in ["uid=1000", "gid=1000", "mode=0700", "noexec"] {
            assert!(run["options"].as_array().unwrap().contains(&json!(option)));
        }
        assert!(
            spec["process"]["env"]
                .as_array()
                .unwrap()
                .contains(&json!("HOME=/home/agent"))
        );
        assert_eq!(
            mounts
                .iter()
                .filter(|mount| mount["type"] == "bind")
                .count(),
            2
        );
    }

    #[test]
    fn full_network_joins_the_prepared_namespace_and_mounts_dns_read_only() {
        let netns = crate::network::netns_path("rt-fixture");
        let spec = oci_spec(
            "rt-fixture",
            Path::new("/owned/merged"),
            Path::new("/owned/assets/hash"),
            Path::new("/owned/bundle/tmp"),
            "/service/bruh-rt-fixture",
            resources().limits().unwrap(),
            environment(&[], &WorkloadIdentity::fallback()).unwrap(),
            Some((&netns, Path::new("/owned/bundle/resolv.conf"))),
            None,
        );
        let namespaces = spec["linux"]["namespaces"].as_array().unwrap();
        let network: Vec<_> = namespaces
            .iter()
            .filter(|n| n["type"] == "network")
            .collect();
        assert_eq!(network, [&json!({"type": "network", "path": netns})]);
        assert_eq!(
            namespaces
                .iter()
                .filter(|n| n.get("path").is_some())
                .count(),
            1
        );
        let resolv = spec["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["destination"] == "/etc/resolv.conf")
            .unwrap();
        assert_eq!(resolv["source"], "/owned/bundle/resolv.conf");
        assert!(resolv["options"].as_array().unwrap().contains(&json!("ro")));
        assert!(bundle_entry_allowed(OsStr::new(RESOLV_CONF)));
    }

    #[test]
    fn docker_profile_runs_init_as_root_with_dockers_capabilities_only() {
        let netns = crate::network::netns_path("rt-fixture");
        let spec = oci_spec(
            "rt-fixture",
            Path::new("/owned/merged"),
            Path::new("/owned/assets/hash"),
            Path::new("/owned/bundle/tmp"),
            "/service/bruh-rt-fixture",
            resources().limits().unwrap(),
            environment(&[], &WorkloadIdentity::fallback()).unwrap(),
            Some((&netns, Path::new("/owned/bundle/resolv.conf"))),
            Some(256 << 20),
        );
        let process = &spec["process"];
        assert_eq!(
            process["args"],
            json!([
                GUESTD,
                "init",
                "--ready-fd",
                "3",
                "--docker",
                "--docker-storage",
                "268435456"
            ])
        );
        assert_eq!(process["user"]["uid"], 0);
        assert_eq!(process["noNewPrivileges"], false);
        let caps = process["capabilities"]["bounding"].as_array().unwrap();
        assert_eq!(caps.len(), DOCKER_CAPABILITIES.len());
        for missing in [
            "CAP_SYS_MODULE",
            "CAP_SYS_RAWIO",
            "CAP_SYS_TIME",
            "CAP_SYS_BOOT",
        ] {
            assert!(!caps.contains(&json!(missing)), "{missing}");
        }
        assert_eq!(process["capabilities"]["ambient"], json!([]));
        assert!(
            spec["mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["destination"] == "/sys/fs/cgroup" && m["type"] == "cgroup")
        );
        let order: Vec<_> = spec["mounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["destination"].as_str().unwrap().to_owned())
            .collect();
        let run = order.iter().position(|d| d == "/run").unwrap();
        assert!(run < order.iter().position(|d| d == "/run/bruh").unwrap());
        // Disk is the default: only an explicit nonzero size requests RAM.
        let disk = oci_spec(
            "rt-fixture",
            Path::new("/owned/merged"),
            Path::new("/owned/assets/hash"),
            Path::new("/owned/bundle/tmp"),
            "/service/bruh-rt-fixture",
            resources().limits().unwrap(),
            environment(&[], &WorkloadIdentity::fallback()).unwrap(),
            Some((&netns, Path::new("/owned/bundle/resolv.conf"))),
            Some(0),
        );
        assert_eq!(
            disk["process"]["args"],
            json!([GUESTD, "init", "--ready-fd", "3", "--docker"])
        );
        assert!(
            !disk["mounts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["destination"] == "/var/lib/docker")
        );
        // Without docker the process stays unprivileged.
        let plain = oci_spec(
            "rt-fixture",
            Path::new("/owned/merged"),
            Path::new("/owned/assets/hash"),
            Path::new("/owned/bundle/tmp"),
            "/service/bruh-rt-fixture",
            resources().limits().unwrap(),
            environment(&[], &WorkloadIdentity::fallback()).unwrap(),
            Some((&netns, Path::new("/owned/bundle/resolv.conf"))),
            None,
        );
        assert_eq!(plain["process"]["user"]["uid"], 1000);
        assert_eq!(plain["process"]["capabilities"]["bounding"], json!([]));
    }

    #[test]
    fn environment_is_bounded_and_identity_is_not_image_controlled() {
        let identity =
            parse_workload_identity("builder:x:1000:1000::/srv/build:/bin/sh\n").unwrap();
        let env = environment(
            &[
                "HOME=/root".into(),
                "USER=root".into(),
                "LOGNAME=root".into(),
                "PATH=/bin".into(),
                "A=a=b".into(),
                "A=last".into(),
            ],
            &identity,
        )
        .unwrap();
        for entry in [
            "HOME=/srv/build",
            "USER=builder",
            "LOGNAME=builder",
            "PATH=/bin",
        ] {
            assert!(env.iter().any(|value| value == entry), "{entry}");
        }
        assert_eq!(
            env.iter()
                .filter(|entry| entry.starts_with("A="))
                .collect::<Vec<_>>(),
            vec![&"A=last".to_string()]
        );
        for entry in ["missing", "=bad", "9NAME=x", "A\0B=x", "A=bad\0"] {
            assert!(environment(&[entry.into()], &identity).is_err());
        }
        assert!(environment(&[format!("A={}", "x".repeat(256 * 1024))], &identity).is_err());
        assert!(environment(&vec!["A=x".into(); 4097], &identity).is_err());
        let fallback = environment(&["HOME=/root".into()], &WorkloadIdentity::fallback()).unwrap();
        assert!(fallback.contains(&"HOME=/home/agent".into()));
    }

    fn image_with_passwd(passwd: &[u8]) -> tempfile::TempDir {
        let image = tempfile::tempdir().unwrap();
        fs::create_dir(image.path().join("etc")).unwrap();
        fs::write(image.path().join("etc/passwd"), passwd).unwrap();
        image
    }

    #[test]
    fn image_passwd_selects_the_unique_uid_and_gid_1000_account() {
        let passwd = b"# Image accounts\nroot:x:0:0:root:/root:/bin/sh\n\
            _builder.1:x:1000:1000:Builder:/srv/users/builder:/bin/sh\n\
            daemon:x:1:1::/:/usr/sbin/nologin\n";
        let image = image_with_passwd(passwd);
        let root = open_directory(image.path()).unwrap();
        let identity = workload_identity(&root).unwrap();
        assert_eq!(
            identity,
            WorkloadIdentity {
                username: "_builder.1".into(),
                home: "/srv/users/builder".into(),
            }
        );
        let process = guest_process(vec!["true".into()], environment(&[], &identity).unwrap());
        assert_eq!(process["user"]["uid"], 1000);
        assert_eq!(process["user"]["gid"], 1000);
        assert_eq!(fs::read(image.path().join("etc/passwd")).unwrap(), passwd);
    }

    #[test]
    fn absent_image_passwd_or_workload_account_uses_the_fixed_fallback() {
        let image = tempfile::tempdir().unwrap();
        let root = open_directory(image.path()).unwrap();
        assert_eq!(
            workload_identity(&root).unwrap(),
            WorkloadIdentity::fallback()
        );
        fs::create_dir(image.path().join("etc")).unwrap();
        assert_eq!(
            workload_identity(&root).unwrap(),
            WorkloadIdentity::fallback()
        );
        for passwd in ["", "# no accounts\n", "root:x:0:0:root:/root:/bin/sh\n"] {
            fs::write(image.path().join("etc/passwd"), passwd).unwrap();
            assert_eq!(
                workload_identity(&root).unwrap(),
                WorkloadIdentity::fallback()
            );
        }
    }

    #[test]
    fn malformed_or_ambiguous_image_workload_accounts_are_rejected() {
        for passwd in [
            "builder:x:1000:1001::/home/builder:/bin/sh\n",
            "builder:x:1000:1000::/home/builder\n",
            "builder:x:1000:1000::/home/builder:/bin/sh:extra\n",
            "builder:x:1000:1000::/home/builder:/bin/sh\nbuilder:x:1001:1001::/other:/bin/sh\n",
            "builder:x:1001:1001::/other:/bin/sh\nbuilder:x:1000:1000::/home/builder:/bin/sh\n",
            "builder:x:1000:1000::/home/builder:/bin/sh\nother:x:1000:1000::/other:/bin/sh\n",
            "builder:x:-1000:1000::/home/builder:/bin/sh\n",
            "builder:x:+1000:1000::/home/builder:/bin/sh\n",
            "builder:x:4294967296:1000::/home/builder:/bin/sh\n",
            "builder:x:1000:4294967296::/home/builder:/bin/sh\n",
            "builder:x::1000::/home/builder:/bin/sh\n",
            "builder:x:1000::: /home/builder:/bin/sh\n",
            "agent:x:0:0::/root:/bin/sh\n",
            "# nul\0\n",
        ] {
            assert!(parse_workload_identity(passwd).is_err(), "{passwd:?}");
        }
    }

    #[test]
    fn image_workload_names_and_homes_must_be_safe() {
        for username in [
            "",
            "-builder",
            "bad name",
            "bad/name",
            "bad\nname",
            "naïve",
            "bad\0name",
        ] {
            let passwd = format!("{username}:x:1000:1000::/home/builder:/bin/sh\n");
            assert!(parse_workload_identity(&passwd).is_err(), "{username:?}");
        }
        let long_username = format!("{}:x:1000:1000::/home/builder:/bin/sh\n", "x".repeat(257));
        assert!(parse_workload_identity(&long_username).is_err());
        for home in [
            "",
            "/",
            "//",
            "relative",
            "/home/../escape",
            "/home/./builder",
            "/home//builder",
            "/home/builder/",
            "/home/bad\tname",
            "/home/bad\0name",
        ] {
            let passwd = format!("builder:x:1000:1000::{home}:/bin/sh\n");
            assert!(parse_workload_identity(&passwd).is_err(), "{home:?}");
            let unsafe_identity = WorkloadIdentity {
                username: "builder".into(),
                home: home.into(),
            };
            assert!(environment(&[], &unsafe_identity).is_err(), "{home:?}");
        }
        let long_home = format!("builder:x:1000:1000::/home/{}:/bin/sh\n", "x".repeat(256));
        assert!(parse_workload_identity(&long_home).is_err());
        let long_path = format!("builder:x:1000:1000::/{}x:/bin/sh\n", "a/".repeat(2047));
        assert!(parse_workload_identity(&long_path).is_err());
    }

    #[test]
    fn image_passwd_reader_rejects_symlinks_in_every_guest_component() {
        let passwd = b"outside:x:1000:1000::/outside:/bin/sh\n";
        for relative in ["etc", "etc/passwd"] {
            for dangling in [false, true] {
                let image = tempfile::tempdir().unwrap();
                let outside = image_with_passwd(passwd);
                let path = image.path().join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let target = outside
                    .path()
                    .join(if dangling { "missing" } else { relative });
                symlink(&target, &path).unwrap();
                let root = open_directory(image.path()).unwrap();
                assert!(
                    workload_identity(&root).is_err(),
                    "{relative} dangling={dangling}"
                );
                assert_eq!(fs::read(outside.path().join("etc/passwd")).unwrap(), passwd);
            }
        }
    }

    #[test]
    fn image_passwd_reader_requires_a_bounded_regular_utf8_file() {
        let oversized = image_with_passwd(b"");
        File::options()
            .write(true)
            .open(oversized.path().join("etc/passwd"))
            .unwrap()
            .set_len(IMAGE_PASSWD_LIMIT + 1)
            .unwrap();
        let root = open_directory(oversized.path()).unwrap();
        assert!(workload_identity(&root).is_err());
        assert!(parse_workload_identity(&"#".repeat(IMAGE_PASSWD_LIMIT as usize + 1)).is_err());

        let invalid_utf8 = image_with_passwd(&[0xff]);
        let root = open_directory(invalid_utf8.path()).unwrap();
        assert!(workload_identity(&root).is_err());
        for fifo in [false, true] {
            let image = tempfile::tempdir().unwrap();
            fs::create_dir(image.path().join("etc")).unwrap();
            let path = image.path().join("etc/passwd");
            if fifo {
                assert_eq!(
                    unsafe { libc::mkfifo(cstring(path.as_os_str()).unwrap().as_ptr(), 0o600) },
                    0
                );
            } else {
                fs::create_dir(&path).unwrap();
            }
            let root = open_directory(image.path()).unwrap();
            assert!(workload_identity(&root).is_err(), "fifo={fifo}");
        }
    }

    #[test]
    fn selected_home_symlinks_cannot_escape_directory_preparation() {
        for relative in ["srv", "srv/users", "srv/users/builder"] {
            let image = image_with_passwd(b"builder:x:1000:1000::/srv/users/builder:/bin/sh\n");
            let outside = tempfile::tempdir().unwrap();
            let path = image.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(outside.path(), &path).unwrap();
            let root = open_directory(image.path()).unwrap();
            let identity = workload_identity(&root).unwrap();
            assert!(
                image_directory(&root, &identity.home[1..]).is_err(),
                "{relative}"
            );
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn image_symlinks_cannot_escape_host_mkdir_or_chown() {
        for relative in [
            "workspace",
            "home",
            "home/agent",
            "opt",
            "opt/bruh",
            "run",
            "run/bruh",
            "dev",
            "dev/pts",
        ] {
            let image = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let path = image.path().join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            symlink(outside.path(), &path).unwrap();
            let root = open_directory(image.path()).unwrap();
            let requested = if relative == "home" {
                "home/agent"
            } else if relative == "opt" {
                "opt/bruh"
            } else if relative == "run" {
                "run/bruh"
            } else if relative == "dev" {
                "dev/pts"
            } else {
                relative
            };
            assert!(image_directory(&root, requested).is_err(), "{relative}");
            assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }

    #[test]
    fn directory_creation_is_relative_and_never_recursively_changes_lower_files() {
        let image = tempfile::tempdir().unwrap();
        fs::create_dir(image.path().join("workspace")).unwrap();
        fs::write(image.path().join("workspace/user-file"), b"untouched").unwrap();
        fs::set_permissions(
            image.path().join("workspace/user-file"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let root = open_directory(image.path()).unwrap();
        image_directory(&root, "workspace").unwrap();
        image_directory(&root, "home/agent").unwrap();
        assert_eq!(
            fs::read(image.path().join("workspace/user-file")).unwrap(),
            b"untouched"
        );
        assert_eq!(
            fs::metadata(image.path().join("workspace/user-file"))
                .unwrap()
                .mode()
                & 0o777,
            0o640
        );
        for path in ["../escape", "/absolute", "a/../../escape"] {
            assert!(image_directory(&root, path).is_err());
        }
        fs::write(image.path().join("file"), b"not a directory").unwrap();
        assert!(image_directory(&root, "file/child").is_err());
    }

    fn elf_fixture() -> Vec<u8> {
        let mut bytes = vec![0; 256];
        bytes[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        bytes[16..18].copy_from_slice(&2u16.to_le_bytes());
        bytes[18..20].copy_from_slice(
            &(if cfg!(target_arch = "aarch64") {
                183u16
            } else {
                62u16
            })
            .to_le_bytes(),
        );
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[52..54].copy_from_slice(&64u16.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&1u32.to_le_bytes());
        bytes[68..72].copy_from_slice(&5u32.to_le_bytes());
        bytes[96..104].copy_from_slice(&256u64.to_le_bytes());
        bytes
    }

    #[test]
    fn static_asset_verification_never_runs_a_loader() {
        validate_static_elf(&elf_fixture()).unwrap();
        let mut interpreted = elf_fixture();
        interpreted[64..68].copy_from_slice(&3u32.to_le_bytes());
        assert!(validate_static_elf(&interpreted).is_err());
        let mut dynamic = elf_fixture();
        dynamic[56..58].copy_from_slice(&2u16.to_le_bytes());
        dynamic[120..124].copy_from_slice(&2u32.to_le_bytes());
        dynamic[128..136].copy_from_slice(&192u64.to_le_bytes());
        dynamic[152..160].copy_from_slice(&32u64.to_le_bytes());
        validate_static_elf(&dynamic).unwrap(); // Static PIE: no needed libraries.
        dynamic[192..200].copy_from_slice(&1u64.to_le_bytes());
        assert!(validate_static_elf(&dynamic).is_err());
        let mut wrong_arch = elf_fixture();
        wrong_arch[18..20].copy_from_slice(&0u16.to_le_bytes());
        assert!(validate_static_elf(&wrong_arch).is_err());
        let mut overflow = elf_fixture();
        overflow[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(validate_static_elf(&overflow).is_err());
        for length in 0..256 {
            assert!(validate_static_elf(&elf_fixture()[..length]).is_err());
        }
    }

    #[test]
    fn cgroup_identity_and_limits_use_the_real_hierarchy_not_host_absolute_oci_paths() {
        assert_eq!(
            oci_cgroup_path(Path::new("/sys/fs/cgroup/service/bruh-fixture")).unwrap(),
            "/service/bruh-fixture"
        );
        assert!(oci_cgroup_path(Path::new("/tmp/cgroup")).is_err());
        assert!(oci_cgroup_path(Path::new("/sys/fs/cgroup")).is_err());
        assert!(check_cgroup_filesystem(tempfile::tempdir().unwrap().path()).is_err());
        assert_eq!(
            parse_self_cgroup("0::/service/manager\n").unwrap(),
            Path::new("/service/manager")
        );
        for value in [
            "1:memory:/service",
            "0::relative",
            "0::/../escape",
            "0::/one\n0::/two",
        ] {
            assert!(parse_self_cgroup(value).is_err());
        }
        let fixture = tempfile::tempdir().unwrap();
        let limits = resources().limits().unwrap();
        for (name, value) in [
            ("cpu.max", "250000 100000".to_owned()),
            (
                "cpu.weight",
                crate::resources::cpu_weight(limits.cpu_request_millis).to_string(),
            ),
            (
                "memory.low",
                (limits.memory_request_bytes & !4095).to_string(),
            ),
            ("memory.max", (limits.memory_bytes & !4095).to_string()),
            ("memory.swap.max", "0".into()),
            ("memory.oom.group", "1".into()),
            ("pids.max", "256".into()),
        ] {
            fs::write(fixture.path().join(name), value).unwrap();
        }
        verify_limits(fixture.path(), limits).unwrap();
        fs::write(fixture.path().join("pids.max"), "max").unwrap();
        assert!(verify_limits(fixture.path(), limits).is_err());
        fs::write(
            fixture.path().join("cgroup.events"),
            "populated 0\nfrozen 0\n",
        )
        .unwrap();
        assert!(!populated(fixture.path()).unwrap());
        fs::write(fixture.path().join("cgroup.events"), "populated 1\n").unwrap();
        assert!(populated(fixture.path()).unwrap());
        fs::write(fixture.path().join("cgroup.events"), "populated unknown\n").unwrap();
        assert!(populated(fixture.path()).is_err());
    }

    #[test]
    fn versions_fail_closed() {
        validate_version(&format!("runsc version {RUNSC_VERSION}\nspec: 1.2.1\n")).unwrap();
        assert!(validate_version("runsc version latest").is_err());
        assert!(validate_version(&format!("runsc version {RUNSC_VERSION}-modified")).is_err());
    }

    #[tokio::test]
    async fn control_output_is_bounded_and_timeouts_are_reaped() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf out; printf err >&2"]);
        let result = command_output(command, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(result.stdout, b"out");
        assert_eq!(result.stderr, b"err");
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        assert!(
            command_output(command, Duration::from_millis(20))
                .await
                .is_err()
        );
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec head -c 1048577 /dev/zero"]);
        assert!(
            command_output(command, Duration::from_secs(5))
                .await
                .is_err()
        );
    }

    #[test]
    fn handles_preserve_recovery_identity_on_round_trip() {
        let handle = RuntimeHandle {
            id: "rt-fixture".into(),
            bundle: "/owned/bundles/rt-fixture".into(),
            cgroup: "/sys/fs/cgroup/service/bruh-rt-fixture".into(),
            asset_id: "a".repeat(64),
            bundle_inode: 1234,
            cgroup_inode: 5678,
            profile: SECURITY_PROFILE.into(),
        };
        assert_eq!(
            serde_json::from_value::<RuntimeHandle>(serde_json::to_value(&handle).unwrap())
                .unwrap(),
            handle
        );
        assert!(!valid_asset_id("../../outside"));
    }

    /// Handles persisted before `profile` existed (identity.json, catalog
    /// records) still decode, so a running sandbox's bundle is neither
    /// unloadable nor mistaken for a torn reservation (F58).
    #[test]
    fn handles_written_before_profiles_still_decode() {
        let old = format!(
            r#"{{"id":"rt-fixture","bundle":"/owned/bundles/rt-fixture","cgroup":"/sys/fs/cgroup/service/bruh-rt-fixture","asset_id":"{}","bundle_inode":1,"cgroup_inode":2}}"#,
            "a".repeat(64)
        );
        let handle: RuntimeHandle = serde_json::from_str(&old).unwrap();
        assert_eq!(handle.profile, SECURITY_PROFILE);
        assert_eq!(handle.bundle_inode, 1);
        let identity = std::ffi::OsString::from("identity.json");
        assert!(!torn_reservation(&[identity], Some(old.as_bytes())));
    }

    /// Real gVisor round trip. Run as root inside a delegated transient service:
    /// `systemd-run --wait --pipe -p Delegate=yes -E BRUH_RUNSC_RUNTIME_SCRATCH=…
    /// -E BRUH_RUNSC_ROOTFS=… TEST_BINARY --ignored --exact runtime::tests::privileged_runtime_round_trip`.
    /// The rootfs must be a disposable copy: launch prepares its user directories.
    #[tokio::test]
    #[ignore = "needs root, runsc, a delegated cgroup and BRUH_RUNSC_RUNTIME_SCRATCH"]
    async fn privileged_runtime_round_trip() {
        let scratch = PathBuf::from(std::env::var("BRUH_RUNSC_RUNTIME_SCRATCH").unwrap());
        let rootfs = PathBuf::from(std::env::var("BRUH_RUNSC_ROOTFS").unwrap());
        let path = |name: &str, default: &str| {
            PathBuf::from(std::env::var(name).unwrap_or_else(|_| default.into()))
        };
        let runtime = Runtime::new(RuntimeConfig {
            runsc: path("BRUH_RUNSC_BINARY", "/usr/local/bin/runsc"),
            state_dir: scratch.join("state"),
            bundles_dir: scratch.join("bundles"),
            assets_dir: scratch.join("assets"),
            guestd: path(
                "BRUH_SANDBOX_GUESTD",
                "/usr/local/libexec/bruh-sandbox-guestd",
            ),
            cgroup_parent: initialize_delegated_parent().unwrap(),
        })
        .unwrap();
        runtime.check().await.unwrap();
        let id = format!("scratch-{}", Uuid::new_v4());
        let resources = RuntimeResources {
            cpu_millis: None,
            memory_bytes: Some(512 * 1024 * 1024),
            disk_bytes: None,
            pids_limit: 256,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        };
        let started = Instant::now();
        let outcome = async {
            let handle = runtime
                .launch(&id, &rootfs, &resources, &[], None, None)
                .await?;
            eprintln!("launched {} in {:?}", handle.id, started.elapsed());
            let claimed = runtime
                .inner
                .sidecars
                .lock()
                .unwrap()
                .get(&id)
                .map(Vec::len);
            eprintln!("adopted helpers claimed: {claimed:?}");
            let bridge = std::sync::Mutex::new(Some(runtime.spawn_bridge(&id).await?));
            let channel = bruh_sandbox_api::client::Channel::with_connector(tower::service_fn(
                move |_: http::Uri| {
                    let child = bridge.lock().unwrap().take();
                    async move {
                        let child = child.ok_or_else(|| std::io::Error::other("bridge used"))?;
                        let io = crate::guest::BridgeIo::new(child)
                            .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
                        Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(io))
                    }
                },
            ));
            let guest = channel
                .guest_service()
                .get_guest(bruh_sandbox_api::pb::GetGuestRequest::default())
                .await
                .map_err(|e| anyhow::anyhow!("GetGuest: {e}"))?
                .into_owned();
            ensure!(
                guest.hold_token.is_empty() && guest.active_calls == 0,
                "guest not idle"
            );
            eprintln!(
                "guest {} answered in {:?}",
                guest.version,
                started.elapsed()
            );
            runtime.pause(&id).await?;
            runtime.recover_pause(&id).await?;
            runtime.recover_pause(&id).await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let stopped = runtime.stop(&id).await;
        let deleted = runtime.delete(&id).await;
        outcome.unwrap();
        eprintln!("stop: {}", stopped.unwrap());
        deleted.unwrap();
        // Nothing runsc started is left behind, not even outside the cgroup.
        let all = pids_since(None).unwrap();
        assert_eq!(children_named(FD_PARKING, &all), Vec::<i32>::new());
        assert_eq!(runtime.inspect(&id).await.unwrap()["status"], "missing");
        // Recovery retries delete; an already-removed incarnation succeeds.
        runtime.delete(&id).await.unwrap();
        assert!(!runtime.bundle(&id).exists() && !runtime.cgroup(&id).exists());
        eprintln!("round trip completed in {:?}", started.elapsed());
    }

    /// Unfsynced bundle files: a torn identity next to a live runtime must be
    /// refused, and accepted once nothing it describes survives. Run like
    /// `privileged_runtime_round_trip`.
    #[tokio::test]
    #[ignore = "needs root, runsc, a delegated cgroup and BRUH_RUNSC_RUNTIME_SCRATCH"]
    async fn privileged_torn_identity_recovery() {
        let scratch = PathBuf::from(std::env::var("BRUH_RUNSC_RUNTIME_SCRATCH").unwrap());
        let rootfs = PathBuf::from(std::env::var("BRUH_RUNSC_ROOTFS").unwrap());
        let path = |name: &str, default: &str| {
            PathBuf::from(std::env::var(name).unwrap_or_else(|_| default.into()))
        };
        let runtime = Runtime::new(RuntimeConfig {
            runsc: path("BRUH_RUNSC_BINARY", "/usr/local/bin/runsc"),
            state_dir: scratch.join("state"),
            bundles_dir: scratch.join("bundles"),
            assets_dir: scratch.join("assets"),
            guestd: path(
                "BRUH_SANDBOX_GUESTD",
                "/usr/local/libexec/bruh-sandbox-guestd",
            ),
            cgroup_parent: initialize_delegated_parent().unwrap(),
        })
        .unwrap();
        let resources = RuntimeResources {
            cpu_millis: None,
            memory_bytes: Some(512 * 1024 * 1024),
            disk_bytes: None,
            pids_limit: 256,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        };
        let id = format!("torn-{}", Uuid::new_v4());
        runtime
            .launch(&id, &rootfs, &resources, &[], None, None)
            .await
            .unwrap();
        let identity = runtime.bundle(&id).join("identity.json");
        let intact = fs::read(&identity).unwrap();
        fs::write(&identity, &intact[..intact.len() / 2]).unwrap();
        let refused = runtime.delete(&id).await;
        assert!(refused.is_err(), "torn identity beside a live runtime");
        assert!(runtime.cgroup(&id).exists() && runtime.list_contains(&id).await.unwrap());
        fs::write(&identity, &intact).unwrap();
        runtime.stop(&id).await.unwrap();
        // What a host crash may leave: every file present, identity torn.
        fs::write(&identity, b"").unwrap();
        runtime.inner.stopped.lock().unwrap().clear();
        runtime.delete(&id).await.unwrap();
        assert!(!runtime.bundle(&id).exists() && !runtime.cgroup(&id).exists());
        runtime.delete(&id).await.unwrap();
    }

    /// Per-step launch, stop and delete costs on the real host. Run like
    /// `privileged_runtime_round_trip`; `BRUH_RUNSC_TIMING_RUNS` (default 5).
    #[tokio::test]
    #[ignore = "needs root, runsc, a delegated cgroup and BRUH_RUNSC_RUNTIME_SCRATCH"]
    async fn privileged_launch_timings() {
        let scratch = PathBuf::from(std::env::var("BRUH_RUNSC_RUNTIME_SCRATCH").unwrap());
        let rootfs = PathBuf::from(std::env::var("BRUH_RUNSC_ROOTFS").unwrap());
        let path = |name: &str, default: &str| {
            PathBuf::from(std::env::var(name).unwrap_or_else(|_| default.into()))
        };
        let runs: usize = std::env::var("BRUH_RUNSC_TIMING_RUNS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        let runtime = Runtime::new(RuntimeConfig {
            runsc: path("BRUH_RUNSC_BINARY", "/usr/local/bin/runsc"),
            state_dir: scratch.join("state"),
            bundles_dir: scratch.join("bundles"),
            assets_dir: scratch.join("assets"),
            guestd: path(
                "BRUH_SANDBOX_GUESTD",
                "/usr/local/libexec/bruh-sandbox-guestd",
            ),
            cgroup_parent: initialize_delegated_parent().unwrap(),
        })
        .unwrap();
        let resources = RuntimeResources {
            cpu_millis: None,
            memory_bytes: Some(512 * 1024 * 1024),
            disk_bytes: None,
            pids_limit: 256,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        };
        let mut table: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        let mut add = |name: String, duration: Duration| {
            table
                .entry(name)
                .or_default()
                .push(duration.as_secs_f64() * 1e3)
        };
        for run in 0..runs {
            let id = format!("timing-{}", Uuid::new_v4());
            let mut steps = Steps::start();
            let started = Instant::now();
            let launched = runtime
                .launch_timed(&id, &rootfs, &resources, &[], None, None, &mut steps)
                .await;
            let launch = started.elapsed();
            let started = Instant::now();
            let mut stop_steps = Steps::start();
            let stopped = runtime.stop_timed(&id, &mut stop_steps).await;
            let stop = started.elapsed();
            let started = Instant::now();
            let deleted = runtime.delete(&id).await;
            let delete = started.elapsed();
            launched.unwrap();
            stopped.unwrap();
            deleted.unwrap();
            if run == 0 {
                continue; // Cold caches: report steady state only.
            }
            for (name, duration) in steps.record {
                add(format!("launch: {name}"), duration);
            }
            add("launch TOTAL".into(), launch);
            for (name, duration) in stop_steps.record {
                add(format!("stop: {name}"), duration);
            }
            add("stop TOTAL".into(), stop);
            add("delete (after stop)".into(), delete);
        }
        for (name, mut values) in table {
            values.sort_by(f64::total_cmp);
            eprintln!(
                "{name:<36} median {:7.1} ms  min {:7.1}  max {:7.1}",
                values[values.len() / 2],
                values[0],
                values[values.len() - 1]
            );
        }
    }

    #[test]
    fn only_bundles_that_never_reached_runsc_are_torn_reservations() {
        use std::ffi::OsString;
        let identity = || OsString::from("identity.json");
        let valid = serde_json::to_vec(&RuntimeHandle {
            id: "rt-fixture".into(),
            bundle: "/owned/bundles/rt-fixture".into(),
            cgroup: "/sys/fs/cgroup/service/bruh-rt-fixture".into(),
            asset_id: "a".repeat(64),
            bundle_inode: 1,
            cgroup_inode: 2,
            profile: SECURITY_PROFILE.into(),
        })
        .unwrap();
        // Crash after mkdir, or an interrupted delete after removing identity.
        assert!(torn_reservation(&[], None));
        // Crash while the identity was being written.
        assert!(torn_reservation(&[identity()], Some(b"")));
        assert!(torn_reservation(&[identity()], Some(b"{\"id\":")));
        // A decodable identity takes the normal, identity-checked path.
        assert!(!torn_reservation(&[identity()], Some(&valid)));
        let launched = [
            identity(),
            OsString::from("config.json"),
            OsString::from("bridge.json"),
            OsString::from("runtime.log"),
            OsString::from(PID_FILE),
        ];
        assert!(!torn_reservation(&launched, Some(&valid)));
        // Bundle files are not fsynced: after a host crash later files can
        // survive a torn or missing identity. No runtime survives that crash;
        // callers still require absent runsc state and an empty cgroup.
        assert!(torn_reservation(&launched, Some(b"")));
        assert!(torn_reservation(&launched[1..], None));
        // Anything this module never creates is recovery-required.
        for surprise in ["rootfs", "config.json.tmp", "admin-x.json", ".."] {
            assert!(!torn_reservation(
                &[identity(), OsString::from(surprise)],
                Some(b"")
            ));
        }
    }

    #[test]
    fn bundle_cleanup_rejects_unknown_directories_and_symlinks() {
        let bundle = tempfile::tempdir().unwrap();
        fs::write(bundle.path().join("runtime.log"), b"log").unwrap();
        assert_eq!(
            safe_bundle_entries(bundle.path()).unwrap(),
            vec![std::ffi::OsString::from("runtime.log")]
        );
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("victim"), b"keep").unwrap();
        for (name, make) in [
            (TEMPORARY, 0),     // a temporary root may never be a symlink
            ("config.json", 0), // symlink
            (PID_FILE, 1),      // directory
            ("bridge.json", 2), // hard link
            ("surprise", 3),    // unknown name
        ] {
            let path = bundle.path().join(name);
            match make {
                0 => symlink(outside.path().join("victim"), &path).unwrap(),
                1 => fs::create_dir(&path).unwrap(),
                2 => fs::hard_link(outside.path().join("victim"), &path).unwrap(),
                _ => fs::write(&path, b"").unwrap(),
            }
            assert!(safe_bundle_entries(bundle.path()).is_err(), "{name}");
            if make == 1 {
                fs::remove_dir(&path).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
        }
        assert_eq!(fs::read(outside.path().join("victim")).unwrap(), b"keep");
    }

    #[test]
    fn verification_cache_stamp_tracks_replacement_and_mode() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("binary");
        fs::write(&path, b"one").unwrap();
        let first = Stamp::of(&fs::metadata(&path).unwrap());
        assert_eq!(first, Stamp::of(&fs::metadata(&path).unwrap()));
        fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).unwrap();
        let chmodded = Stamp::of(&fs::metadata(&path).unwrap());
        assert_ne!(first, chmodded);
        let replacement = directory.path().join("replacement");
        fs::write(&replacement, b"two").unwrap();
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o555)).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert_ne!(chmodded, Stamp::of(&fs::metadata(&path).unwrap()));
    }

    #[tokio::test]
    async fn exited_pidfd_reports_process_exit() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id().unwrap() as i32, 0) };
        assert!(fd >= 0);
        let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        assert!(!exited(&pidfd).unwrap());
        drop(child.stdin.take());
        child.wait().await.unwrap();
        assert!(exited(&pidfd).unwrap());
    }

    #[test]
    fn stat_lines_name_the_command_and_parent() {
        assert_eq!(
            parse_stat("4148748 (runsc-fd-parkin) Z 3211880 4148748 4148748 0 -1"),
            Some((FD_PARKING, 3211880))
        );
        assert_eq!(parse_stat("7 (a) b (c)) S 1 7 7 0"), Some(("a) b (c)", 1)));
        assert_eq!(parse_stat("7 (x"), None);
        assert_eq!(parse_stat("7 (x) S"), None);
    }

    /// gVisor's fd-parking helper is adopted outside the sandbox's cgroup, so
    /// no cgroup teardown reaps it: it is found among this process's children
    /// by name and reaped, whether it already exited or (after the grace) is
    /// killed, and a Tokio child is left to Tokio.
    #[tokio::test]
    async fn adopted_helpers_are_reaped_and_tokio_children_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        // The kernel names a process after the path it executed.
        let helper = dir.path().join("runsc-fd-parking");
        symlink("/bin/sh", &helper).unwrap();
        let before = last_pid().unwrap();
        // Not Tokio's: as runsc's helper, nothing in this process waits for
        // them. The first exits at once (empty stdin), the second never would.
        let mut gone = std::process::Command::new(&helper)
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let mut parked = std::process::Command::new(&helper)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let (gone_pid, parked_pid) = (gone.id() as i32, parked.id() as i32);
        let mut tokio_child = Command::new("/bin/sh")
            .args(["-c", "exit 7"])
            .spawn()
            .unwrap();
        // A pidfd held by this process names its target in fdinfo.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, parked_pid, 0) };
        assert!(fd >= 0);
        let held = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        assert!(pidfd_targets(std::process::id() as i32).contains(&parked_pid));
        drop(held);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let zombie = |pid: i32| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| stat.split_whitespace().nth(2) == Some("Z"))
        };
        while !zombie(gone_pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "the helper never exited"
            );
            sleep(Duration::from_millis(5)).await;
        }
        let found = children_named(FD_PARKING, &pids_since(None).unwrap());
        assert!(found.contains(&gone_pid) && found.contains(&parked_pid));
        assert!(!found.contains(&(tokio_child.id().unwrap() as i32)));
        // Started after `before`: found among the processes started since,
        // but not among those started after them.
        let mut since = children_named(FD_PARKING, &pids_since(Some(before)).unwrap());
        since.sort();
        let mut both = vec![gone_pid, parked_pid];
        both.sort();
        assert_eq!(since, both);
        let last = gone_pid.max(parked_pid);
        assert!(children_named(FD_PARKING, &pids_since(Some(last)).unwrap()).is_empty());
        // This process's cgroup holds the running helper; an exited one has
        // left it, which is why a failed launch looks at all of /proc.
        let own = own_cgroup_pids().unwrap();
        assert_eq!(children_named(FD_PARKING, &own), [parked_pid]);

        // A helper holding a pidfd to a process in another cgroup under
        // `cgroup_parent` belongs to another incarnation and is skipped;
        // already-claimed helpers are also skipped on subsequent captures.
        let self_pid = std::process::id() as i32;
        let my_cgroup = process_cgroup(self_pid).unwrap();
        let mut foreign_cmd = std::process::Command::new(&helper);
        foreign_cmd.stdin(Stdio::piped());
        unsafe {
            use std::os::unix::process::CommandExt;
            foreign_cmd.pre_exec(move || {
                let fd = libc::syscall(libc::SYS_pidfd_open, self_pid, 0) as i32;
                if fd < 0 || libc::fcntl(fd, libc::F_SETFD, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut foreign_helper = foreign_cmd.spawn().unwrap();
        let foreign_pid = foreign_helper.id() as i32;
        assert!(pidfd_targets(foreign_pid).contains(&self_pid));

        let runtime = Runtime::for_test(RuntimeConfig {
            runsc: PathBuf::from("/bin/true"),
            state_dir: dir.path().join("state"),
            bundles_dir: dir.path().join("bundles"),
            assets_dir: dir.path().join("assets"),
            guestd: PathBuf::from("/bin/true"),
            cgroup_parent: my_cgroup.parent().unwrap().to_path_buf(),
        });
        let candidates = vec![gone_pid, parked_pid, foreign_pid];
        runtime.capture_sidecars("inc-a", &candidates).unwrap();
        runtime.capture_sidecars("inc-b", &candidates).unwrap();
        let mut claimed_a: Vec<i32> = runtime
            .inner
            .sidecars
            .lock()
            .unwrap()
            .get("inc-a")
            .unwrap()
            .iter()
            .map(|s| s.pid)
            .collect();
        claimed_a.sort();
        assert_eq!(claimed_a, both, "foreign helper must not be claimed");
        assert!(
            runtime
                .inner
                .sidecars
                .lock()
                .unwrap()
                .get("inc-b")
                .unwrap()
                .is_empty(),
            "already-claimed helpers must not be claimed again"
        );

        // When `own` matches the target's cgroup under `cgroup_parent`, the
        // helper belongs to this incarnation and is claimed (`!cgroup.starts_with(own)`).
        runtime
            .capture_sidecars_in("inc-c", &my_cgroup, &[foreign_pid])
            .unwrap();
        let claimed_c: Vec<i32> = runtime
            .inner
            .sidecars
            .lock()
            .unwrap()
            .get("inc-c")
            .unwrap()
            .iter()
            .map(|s| s.pid)
            .collect();
        assert_eq!(claimed_c, [foreign_pid], "own helper must be claimed");
        let mut sidecars = runtime
            .inner
            .sidecars
            .lock()
            .unwrap()
            .remove("inc-a")
            .unwrap();
        sidecars.extend(
            runtime
                .inner
                .sidecars
                .lock()
                .unwrap()
                .remove("inc-c")
                .unwrap(),
        );
        reap_sidecars(sidecars, Duration::from_millis(100))
            .await
            .unwrap();
        assert!(children_named(FD_PARKING, &pids_since(None).unwrap()).is_empty());
        // Reaped here: waiting for them again finds no such child.
        for child in [&mut gone, &mut parked, &mut foreign_helper] {
            let error = child.try_wait().unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ECHILD), "{error}");
        }
        let status = tokio_child.wait().await.unwrap();
        assert_eq!(status.code(), Some(7));
    }

    #[tokio::test]
    async fn recover_pause_thaws_paused_keeps_running_and_rejects_other_states() {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("status");
        let log_file = dir.path().join("calls");
        let runsc = dir.path().join("fake-runsc");
        fs::write(
            &runsc,
            format!(
                "#!/bin/sh\n\
                 while [ $# -gt 2 ]; do shift; done\n\
                 cmd=\"$1\"; id=\"$2\"\n\
                 echo \"$cmd $id\" >> {}\n\
                 status=$(cat {})\n\
                 if [ \"$cmd\" = \"state\" ]; then\n\
                   printf '{{\"id\":\"%s\",\"status\":\"%s\"}}\\n' \"$id\" \"$status\"\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$cmd\" = \"resume\" ]; then\n\
                   if [ \"$status\" = \"paused\" ]; then echo running > {}; fi\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                log_file.display(),
                state_file.display(),
                state_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&runsc, fs::Permissions::from_mode(0o755)).unwrap();
        let runtime = Runtime::for_test(RuntimeConfig {
            runsc,
            state_dir: dir.path().join("state"),
            bundles_dir: dir.path().join("bundles"),
            assets_dir: dir.path().join("assets"),
            guestd: PathBuf::from("/bin/true"),
            cgroup_parent: dir.path().join("cgroups"),
        });

        // Paused runtime is resumed and marked running.
        fs::write(&state_file, "paused").unwrap();
        runtime.recover_pause_loaded("rt-1").await.unwrap();
        assert!(runtime.inner.running.lock().unwrap().contains("rt-1"));
        assert!(
            fs::read_to_string(&log_file)
                .unwrap()
                .contains("resume rt-1")
        );

        // Already-running runtime stays running without calling resume.
        fs::write(&log_file, "").unwrap();
        runtime.inner.running.lock().unwrap().clear();
        fs::write(&state_file, "running").unwrap();
        runtime.recover_pause_loaded("rt-1").await.unwrap();
        assert!(runtime.inner.running.lock().unwrap().contains("rt-1"));
        assert!(
            !fs::read_to_string(&log_file)
                .unwrap()
                .contains("resume rt-1")
        );

        // Stopped runtime fails and is not marked running.
        runtime.inner.running.lock().unwrap().clear();
        fs::write(&state_file, "stopped").unwrap();
        let err = runtime.recover_pause_loaded("rt-1").await.unwrap_err();
        assert!(
            format!("{err:#}").contains("after a failed pause"),
            "{err:#}"
        );
        assert!(!runtime.inner.running.lock().unwrap().contains("rt-1"));
    }
}
