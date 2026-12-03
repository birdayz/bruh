//! Rootful Firecracker microVMs under the jailer: the second implementation
//! of [`crate::backend::RuntimeOps`] (README "Firecracker runtime", RFC 0027).
//!
//! Per incarnation, a private bundle `vms/<id>` holds `identity.json`,
//! `console.log` (serial console and VMM log, bounded) and the jail
//! `jail/<firecracker>/<id>/root`: the VMM config `vm.json`, the config drive
//! `config.img`, `run/` (the jailed UID's: API and vsock sockets) and three
//! empty files the disk, kernel and initramfs are bind-mounted on — in the
//! jailer's own mount namespace, made before it runs, so no host mount
//! outlives the VM. The jailer joins the incarnation's cgroup (written by
//! hostd) before it runs, chroots, enters new mount and PID namespaces,
//! drops to the configured UID/GID and executes Firecracker.
//!
//! The root disk is `disk.ext4` beside the working set's `bundle/rootfs`,
//! built by `mkfs.ext4 -d` when preparing the cached Firecracker image base
//! (or on first launch when upgrading a gVisor filesystem generation) and
//! owned by the jail's UID; Btrfs snapshots carry it like any file.
//!
//! As with runsc, durable lifecycle intent belongs to hostd: callers fence an
//! incarnation before `stop` and a lifecycle `pause`. A runtime never outlives
//! hostd: `cgroup.kill` contains whatever a crash left.

mod api;
mod balloon;
mod balloon_policy;
mod cpio;
use api::expect_line;
#[cfg(test)]
mod tests;

use crate::backend::{IdentityMismatch, RuntimeExit, RuntimeObservation};
use crate::host::Timing;
use crate::network::Attachment;
#[cfg(test)]
use crate::runtime::ObservationFixture;
use crate::runtime::{
    COMMAND_TIMEOUT, ExitWatch, KILL_TIMEOUT, OperationLocks, RuntimeHandle, RuntimeResources,
    Stamp, command_output, environment, exited, install_asset, open_dir_at, open_directory,
    open_regular_at, open_regular_at_owned, owned_bundle_present, populated, prepare_rootfs,
    private_directory, read_limited, reap_owned_pidfds, remove_cgroup_tree, require_root,
    trusted_file, validate_cgroup_parent, validate_id, verify_asset_stamped, verify_process_cgroup,
    workload_identity, write_control, write_file, write_json, writer_cgroup_empty,
    writer_cgroup_populated,
};
use anyhow::{Context, Result, bail, ensure};
use bruh_sandbox_api::vm::{self, BootConfig};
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
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::{
    process::Command,
    sync::broadcast,
    time::{Instant, sleep, timeout},
};
use uuid::Uuid;

pub const SECURITY_PROFILE: &str = "firecracker-jailer-v1";
/// The working set's root disk, beside `bundle/rootfs`.
pub const DISK: &str = "disk.ext4";
/// The major version the jailer's and Firecracker's CLI and API are used at.
const MAJOR: &str = "v1.";
const KERNEL_LIMIT: u64 = 512 * 1024 * 1024;
/// Threads of one VMM: API, VMM, vCPUs, I/O. Guest processes are not host
/// processes.
const VMM_PIDS: u32 = 256;
const MAX_VCPUS: u32 = 32;
/// Boot plus init: generous for a loaded host.
const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// guestd waits up to 60 s for dockerd.
const DOCKER_READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a guest gets to stop after the power port or Ctrl-Alt-Del:
/// init's 5 s for serve and dockerd, its own 3 s + 3 s for the rest, sync.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one readiness attempt may wait for the guest.
const PROBE: Duration = Duration::from_secs(2);
/// A freeze (guest `sync` included) or a thaw; the guest's own bound on a
/// freeze is [`vm::FREEZE_LIMIT`].
const FREEZE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_millis(20);
const MKFS_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CONSOLE_LIMIT: u64 = 1024 * 1024;
const CONSOLE: &str = "console.log";
const IDENTITY: &str = "identity.json";
const JAIL: &str = "jail";
const API_SOCKET: &str = "run/firecracker.socket";
const VSOCK_SOCKET: &str = "run/v.sock";
/// In the jail: the working set's [`WORKING_STATE`].
const STATE: &str = "state";
/// In the working set, beside `bundle/rootfs`: saved VM state and memory.
pub const WORKING_STATE: &str = "vm";
const VMSTATE: &str = "vmstate";
const MEMORY: &str = "mem";
/// While saving: the pages dirtied since boot or restore, the memory the VM
/// was restored from, and the two merged.
const DIRTY: &str = "mem.dirty";
const BASE: &str = "mem.base";
const MERGED: &str = "mem.merged";
/// Saving a sparse memory diff, potentially as large as guest RAM.
const MEMORY_TIMEOUT: Duration = Duration::from_secs(300);
/// How long a VMM started for a restore may take to serve its API.
const API_START: Duration = Duration::from_secs(5);
/// Kernel arguments before the operator's: serial console, exit on reboot,
/// no PCI or i8042 probing beyond the reset line.
const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=1 pci=off i8042.noaux i8042.nomux \
                         i8042.dumbkbd random.trust_cpu=on quiet loglevel=4";

fn firecracker_path() -> PathBuf {
    "/usr/local/bin/firecracker".into()
}
fn jailer_path() -> PathBuf {
    "/usr/local/bin/jailer".into()
}
fn kernel_path() -> PathBuf {
    "/usr/local/share/bruh-sandbox/vmlinux".into()
}
fn mkfs_path() -> PathBuf {
    "/usr/sbin/mkfs.ext4".into()
}
fn jail_id() -> u32 {
    61000
}
fn disk_bytes() -> u64 {
    32 << 30
}
fn memory_overhead() -> u64 {
    128 << 20
}

fn validate_disk_bounds(bytes: u64) -> Result<()> {
    ensure!(bytes >= 1 << 30, "disk_bytes must be at least 1 GiB");
    ensure!(bytes <= i64::MAX as u64, "disk_bytes must fit in i64");
    Ok(())
}

fn validate_disk_bytes(bytes: u64) -> Result<()> {
    validate_disk_bounds(bytes)?;
    ensure!(
        bytes.is_multiple_of(4096),
        "disk_bytes must be aligned to 4096 bytes"
    );
    Ok(())
}

/// The host config's `firecracker` object; its presence enables the runtime.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerConfig {
    #[serde(default = "firecracker_path")]
    pub firecracker: PathBuf,
    #[serde(default = "jailer_path")]
    pub jailer: PathBuf,
    /// An uncompressed x86_64 `vmlinux`, sealed by digest at startup.
    #[serde(default = "kernel_path")]
    pub kernel: PathBuf,
    /// Extra kernel arguments, after hostd's.
    #[serde(default)]
    pub boot_args: String,
    #[serde(default = "mkfs_path")]
    pub mkfs_ext4: PathBuf,
    /// The jailed VMM's UID and GID: otherwise unused on the host.
    #[serde(default = "jail_id")]
    pub uid: u32,
    #[serde(default = "jail_id")]
    pub gid: u32,
    /// The default for fresh root disks (sparse: costs what the guest writes).
    /// Existing disks never inherit a changed host default.
    #[serde(default = "disk_bytes")]
    pub disk_bytes: u64,
    /// Added to the guest's RAM for the incarnation's cgroup `memory.max`.
    #[serde(default = "memory_overhead")]
    pub memory_overhead_bytes: u64,
    /// Make every guest flush an `fsync` of the image (`cache_type:
    /// Writeback`): guest-durable writes survive host power loss, at a cost
    /// on every flush (a live snapshot's freeze included). Off: Firecracker's
    /// `Unsafe`; snapshots still hold everything the guest flushed.
    #[serde(default)]
    pub writeback: bool,
    /// Opt in new microVMs to adaptive balloon reclamation. Requires the
    /// guest balloon driver and the fresh guestd memory-probe protocol.
    #[serde(default)]
    pub balloon: bool,
}

impl Default for FirecrackerConfig {
    fn default() -> Self {
        serde_json::from_value(json!({})).expect("defaults")
    }
}

impl FirecrackerConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.uid != 0 && self.gid != 0,
            "firecracker.uid and gid must not be root"
        );
        validate_disk_bytes(self.disk_bytes).context("firecracker.disk_bytes")?;
        ensure!(
            !self.boot_args.contains(" -- ") && !self.boot_args.contains('\n'),
            "firecracker.boot_args must not pass init arguments"
        );
        for path in [
            &self.firecracker,
            &self.jailer,
            &self.kernel,
            &self.mkfs_ext4,
        ] {
            ensure!(path.is_absolute(), "{} is not absolute", path.display());
        }
        Ok(())
    }

    /// The name the jailer gives the copied binary (and the jail directory).
    fn exec_name(&self) -> Result<String> {
        Ok(self
            .firecracker
            .file_name()
            .and_then(OsStr::to_str)
            .context("firecracker binary has no UTF-8 name")?
            .to_owned())
    }
}

/// Where the runtime keeps its state, below the data directory.
#[derive(Clone, Debug)]
pub struct Paths {
    pub vms: PathBuf,
    pub kernels: PathBuf,
    pub initrds: PathBuf,
    /// The guest daemon's sealed assets, shared with runsc.
    pub assets: PathBuf,
    pub guestd: PathBuf,
    pub cgroup_parent: PathBuf,
}

impl Paths {
    pub fn under(data_dir: &Path, guestd: &Path, cgroup_parent: &Path) -> Self {
        let root = data_dir.join("firecracker");
        Self {
            vms: root.join("vms"),
            kernels: root.join("kernels"),
            initrds: root.join("initrd"),
            assets: data_dir.join("managed/assets"),
            guestd: guestd.into(),
            cgroup_parent: cgroup_parent.into(),
        }
    }
}

/// What one incarnation gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VmLimits {
    pub vcpus: u32,
    pub memory_mib: u64,
    /// `cpu.max` quota per 100 ms.
    pub cpu_quota: u64,
    pub cpu_weight: u32,
    pub cgroup_memory: u64,
    pub cgroup_memory_low: u64,
}

impl VmLimits {
    pub(crate) fn of(resources: &RuntimeResources, overhead: u64) -> Result<Self> {
        let cpu_millis = resources
            .cpu_millis
            .unwrap_or(crate::runtime::DEFAULT_CPU_MILLIS);
        let memory = resources
            .memory_bytes
            .unwrap_or(crate::runtime::DEFAULT_MEMORY_BYTES);
        ensure!(cpu_millis > 0, "CPU limit must be positive");
        ensure!(
            memory >= 128 << 20,
            "a microVM needs at least 128 MiB of memory"
        );
        let cpu_request = resources.effective_cpu_request();
        let memory_request = resources.effective_memory_request();
        ensure!(cpu_request <= cpu_millis, "CPU request exceeds its limit");
        ensure!(memory_request <= memory, "memory request exceeds its limit");
        Ok(Self {
            vcpus: cpu_millis.div_ceil(1000).clamp(1, MAX_VCPUS),
            memory_mib: memory >> 20,
            cpu_quota: u64::from(cpu_millis) * 100,
            cpu_weight: crate::resources::cpu_weight(cpu_request),
            // cgroup memory controls read back rounded down to host pages.
            cgroup_memory: memory.checked_add(overhead).context("memory overflow")? & !4095,
            cgroup_memory_low: memory_request
                .checked_add(overhead)
                .context("memory request overflow")?
                & !4095,
        })
    }

    fn controls(&self) -> [(&'static str, String); 7] {
        [
            ("cpu.max", format!("{} 100000", self.cpu_quota)),
            ("cpu.weight", self.cpu_weight.to_string()),
            ("memory.max", self.cgroup_memory.to_string()),
            ("memory.low", self.cgroup_memory_low.to_string()),
            ("memory.swap.max", "0".into()),
            ("memory.oom.group", "1".into()),
            ("pids.max", VMM_PIDS.to_string()),
        ]
    }
}

/// The kernel command line.
pub(crate) fn boot_args(extra: &str) -> String {
    match extra.trim() {
        "" => BOOT_ARGS.into(),
        extra => format!("{BOOT_ARGS} {extra}"),
    }
}

/// Firecracker's `--config-file`; paths are the jail's.
pub(crate) fn vm_config(
    limits: VmLimits,
    network: Option<&Attachment>,
    args: &str,
    writeback: bool,
    balloon: bool,
) -> Value {
    let mut config = json!({
        "boot-source": {
            "kernel_image_path": "/vmlinux",
            "initrd_path": "/initrd.cpio",
            "boot_args": args,
        },
        "drives": [
            // A Btrfs snapshot writes the subvolume's dirty pages back
            // itself, so snapshots hold every write the guest flushed either
            // way; `Writeback` makes each guest flush a host `fsync` too
            // (host power loss), at a cost on every flush.
            //
            // The engine: `Sync` serves the drive on the VMM thread, which
            // also serves vsock, so one slow host write (a Btrfs commit, a
            // `Writeback` flush) stalls the guest daemon's connection.
            // Firecracker 1.17 refuses `discard` with `Async` (io_uring)
            // (`DiscardAsyncUnsupported`), and discard is what returns the
            // guest's trimmed blocks to the host as holes, so it stays `Sync`.
            {"drive_id": "root", "path_on_host": "/rootfs.ext4", "is_root_device": false,
             "is_read_only": false, "discard": true,
             "cache_type": if writeback { "Writeback" } else { "Unsafe" },
             "io_engine": "Sync"},
            {"drive_id": "config", "path_on_host": "/config.img", "is_root_device": false,
             "is_read_only": true},
        ],
        "machine-config": {
            "vcpu_count": limits.vcpus,
            "mem_size_mib": limits.memory_mib,
            "smt": false,
            // Saved memory is the pages dirtied since boot (or restore): a
            // sparse file, never all of RAM.
            "track_dirty_pages": true,
        },
        "vsock": {"guest_cid": 3, "uds_path": format!("/{VSOCK_SOCKET}")},
    });
    if balloon {
        config["balloon"] = json!({
            "amount_mib": 0,
            "deflate_on_oom": true,
            "stats_polling_interval_s": 1,
        });
    }
    if let Some(network) = network {
        config["network-interfaces"] = json!([{
            "iface_id": "eth0",
            "guest_mac": network.mac,
            "host_dev_name": network.port,
        }]);
    }
    config
}

/// The jailer's arguments, then Firecracker's after `--`: with `configured`,
/// its config file (it boots at once); without, it waits for a snapshot.
pub(crate) fn jailer_args(
    config: &FirecrackerConfig,
    id: &str,
    base: &Path,
    configured: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--id".into(),
        id.into(),
        "--exec-file".into(),
        config.firecracker.display().to_string(),
        "--uid".into(),
        config.uid.to_string(),
        "--gid".into(),
        config.gid.to_string(),
        "--chroot-base-dir".into(),
        base.display().to_string(),
        "--new-pid-ns".into(),
        "--".into(),
    ];
    if configured {
        args.extend(["--config-file".into(), "/vm.json".into()]);
    }
    args.extend([
        "--api-sock".into(),
        format!("/{API_SOCKET}"),
        "--level".into(),
        "Warning".into(),
    ]);
    args
}

/// `FS_NOCOW_FL` from <linux/fs.h>.
const FS_NOCOW_FL: libc::c_long = 0x0080_0000;

/// Marks an empty file No_COW (`chattr +C`): on Btrfs a VM disk image is
/// then rewritten in place, uncompressed, instead of every guest write
/// becoming a new (compressed) extent. Snapshots still share it; the first
/// write to a shared extent copies it once. Best effort: other filesystems
/// refuse the flag, and that only costs the optimisation.
fn set_nocow(file: &File) {
    let fd = file.as_raw_fd();
    let mut flags: libc::c_long = 0;
    let result = unsafe { libc::ioctl(fd, libc::FS_IOC_GETFLAGS, &mut flags) };
    let result = if result == 0 {
        flags |= FS_NOCOW_FL;
        unsafe { libc::ioctl(fd, libc::FS_IOC_SETFLAGS, &flags) }
    } else {
        result
    };
    if result != 0 {
        eprintln!(
            "root disk stays copy-on-write: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// `mkfs.ext4` for an image of `rootfs`. Releases from 1.47 enable
/// `orphan_file` by default, which kernels before 5.15 cannot mount.
pub(crate) fn mkfs_args(rootfs: &Path, image: &Path, version: (u32, u32)) -> Vec<String> {
    let mut args: Vec<String> = [
        "-q",
        "-F",
        "-t",
        "ext4",
        "-b",
        "4096",
        "-m",
        "0",
        "-L",
        "bruh-root",
    ]
    .map(str::to_owned)
    .to_vec();
    if version >= (1, 47) {
        args.extend(["-O".into(), "^orphan_file".into()]);
    }
    // The image file is fresh and sparse: discarding it zeroes it, so the
    // inode tables need no lazy initialisation and stay sparse; so does the
    // journal.
    args.extend([
        "-E".into(),
        "lazy_journal_init=1,root_owner=0:0".into(),
        "-d".into(),
        rootfs.display().to_string(),
        image.display().to_string(),
    ]);
    args
}

/// `debugfs -w -f` commands setting each guest path's mode; paths `debugfs`
/// cannot take unquoted (whitespace, quotes, control characters) are left
/// stripped, and said so.
pub(crate) fn guest_mode_commands(modes: &[(String, u32)]) -> String {
    let mut commands = String::new();
    for (path, mode) in modes {
        let plain = path.starts_with('/')
            && !path
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '\\'));
        if !plain || mode & 0o6000 == 0 {
            eprintln!("image path {path:?} keeps its stripped mode in the microVM");
            continue;
        }
        commands.push_str(&format!("set_inode_field {path} mode 0{mode:o}\n"));
    }
    commands
}

/// `mke2fs 1.47.4 (6-Mar-2025)` → (1, 47).
pub(crate) fn parse_mkfs_version(output: &str) -> Option<(u32, u32)> {
    let version = output
        .lines()
        .find_map(|line| line.strip_prefix("mke2fs "))?
        .split_whitespace()
        .next()?;
    let mut parts = version.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// `Firecracker v1.13.1` / `Jailer v1.13.1` → `v1.13.1`.
pub(crate) fn parse_version(output: &str, program: &str) -> Result<String> {
    let line = output.lines().next().unwrap_or_default().trim();
    let version = line
        .strip_prefix(program)
        .map(str::trim)
        .filter(|version| version.starts_with(MAJOR))
        .with_context(|| format!("unsupported {program} build: {line:?} (expected {MAJOR}x)"))?;
    Ok(version.split_whitespace().next().unwrap_or(version).into())
}

/// The initramfs: guestd as `/init`, and `/dev/console` for its stdio.
pub(crate) fn initramfs(guestd: &[u8]) -> Vec<u8> {
    let mut archive = cpio::Cpio::new();
    archive.directory("dev", 0o755);
    archive.char_device("dev/console", 0o600, 5, 1);
    archive.directory("proc", 0o755);
    archive.directory("newroot", 0o755);
    archive.file("init", 0o555, guestd);
    archive.finish()
}

struct Inner {
    config: FirecrackerConfig,
    paths: Paths,
    asset_id: String,
    kernel: PathBuf,
    initrd: PathBuf,
    operations: OperationLocks,
    /// pidfds of each incarnation's VMM, reaped by `stop`.
    reapers: StdMutex<BTreeMap<String, Vec<OwnedFd>>>,
    verified: StdMutex<Verified>,
    /// Runtimes last proven running by `launch` or `resume`.
    running: StdMutex<BTreeSet<String>>,
    /// Control connections holding a guest's root filesystem frozen.
    frozen: StdMutex<BTreeMap<String, tokio::net::UnixStream>>,
    /// Owned tasks; explicit teardown cancels and joins, Drop aborts as a fallback.
    balloons: StdMutex<BTreeMap<String, balloon::Controller>>,
    watches: StdMutex<BTreeMap<String, ExitWatch>>,
    exits: broadcast::Sender<RuntimeExit>,
    #[cfg(test)]
    observation_fixture: Option<Arc<ObservationFixture>>,
}

#[derive(Default)]
struct Verified {
    asset: Option<Stamp>,
    kernel: Option<Stamp>,
    initrd: Option<Stamp>,
    binaries: Option<(Stamp, Stamp, String)>,
    mkfs: Option<(Stamp, (u32, u32))>,
}

#[derive(Clone)]
pub struct Firecracker {
    inner: Arc<Inner>,
}

impl Firecracker {
    /// Constructed by the privileged service: validates trusted host files,
    /// seals the guest daemon, the kernel and the initramfs. Runs nothing.
    pub fn new(mut config: FirecrackerConfig, paths: Paths) -> Result<Self> {
        require_root()?;
        config.validate()?;
        for path in [
            &mut config.firecracker,
            &mut config.jailer,
            &mut config.mkfs_ext4,
        ] {
            *path = fs::canonicalize(&*path)
                .with_context(|| format!("{} is not installed", path.display()))?;
            trusted_file(path, true)?;
        }
        let debugfs = config
            .mkfs_ext4
            .parent()
            .context("mkfs.ext4 has no directory")?
            .join("debugfs");
        trusted_file(&debugfs, true).context("e2fsprogs' debugfs beside mkfs.ext4")?;
        config.exec_name()?;
        for directory in [&paths.vms, &paths.kernels, &paths.initrds, &paths.assets] {
            private_directory(directory)?;
        }
        validate_cgroup_parent(&paths.cgroup_parent)?;
        let asset_id = install_asset(&paths.guestd, &paths.assets)?;
        let kernel = seal_kernel(&config.kernel, &paths.kernels)?;
        let guestd = paths
            .assets
            .join(&asset_id)
            .join(crate::runtime::GUESTD_NAME);
        let initrd = seal_initrd(&guestd, &asset_id, &paths.initrds)?;
        // The jailer's VMM outlives it in a new PID namespace and is
        // adopted here, like runsc's sandboxes.
        ensure!(
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } == 0,
            "enable runtime child subreaper: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            inner: Arc::new(Inner {
                config,
                paths,
                asset_id,
                kernel,
                initrd,
                operations: OperationLocks::default(),
                reapers: StdMutex::default(),
                verified: StdMutex::default(),
                running: StdMutex::default(),
                frozen: StdMutex::default(),
                balloons: StdMutex::default(),
                watches: StdMutex::default(),
                exits: broadcast::channel(128).0,
                #[cfg(test)]
                observation_fixture: None,
            }),
        })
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
                    // Teardown must observe or wait for this drain, rather
                    // than racing a controller removed from its ownership map.
                    let _operation = owner.operations.lock(&id).await;
                    owner.running.lock().unwrap().remove(&id);
                    // A definitely dead VMM cannot answer balloon telemetry. Stop
                    // polling even when the controller misses its exit notification.
                    let controller = owner.balloons.lock().unwrap().remove(&id);
                    if let Some(controller) = controller {
                        controller.stop().await;
                    }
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
        if !owned_bundle_present(&self.bundle(id))? {
            ensure!(
                existing_cgroup(&self.inner.paths.cgroup_parent, id)?.is_none(),
                IdentityMismatch(format!("unowned microVM cgroup for {id}"))
            );
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned VMM is still alive"
            );
            self.stop_balloon(id).await;
            return Ok(RuntimeObservation::Absent);
        }
        let handle = self.load_handle(id)?;
        if writer_cgroup_empty(&handle.cgroup)? {
            ensure!(
                self.watched_process_exited(id, Some(&handle))?,
                "owned VMM is alive outside its cgroup"
            );
            ensure!(
                self.load_handle(id)? == handle,
                IdentityMismatch(format!("microVM identity changed during observation: {id}"))
            );
            self.inner.running.lock().unwrap().remove(id);
            self.stop_balloon(id).await;
            return Ok(RuntimeObservation::Absent);
        }
        if !self.inner.watches.lock().unwrap().contains_key(id) {
            self.watch_exit(&handle, self.vmm(id, &self.chroot(id)?, &handle.cgroup)?)?;
        }
        if self.watched_process_exited(id, Some(&handle))? {
            self.stop_balloon(id).await;
            bail!("VMM exited with remaining writers in its cgroup");
        }
        self.inner
            .watches
            .lock()
            .unwrap()
            .get(id)
            .context("missing VMM watch")?
            .verify_cgroup()?;
        // The identity-pinned, live VMM must answer its own API. A socket path
        // (including a stale socket), PID or Linux zombie is not VM state.
        let state = self.state(id).await?;
        ensure!(
            self.load_handle(id)? == handle,
            IdentityMismatch(format!("microVM identity changed during observation: {id}"))
        );
        if self.watched_process_exited(id, Some(&handle))? {
            self.stop_balloon(id).await;
            bail!("VMM exited during observation");
        }
        ensure!(
            writer_cgroup_populated(&handle.cgroup)?,
            "VMM writer cgroup became empty"
        );
        self.inner
            .watches
            .lock()
            .unwrap()
            .get(id)
            .context("missing VMM watch")?
            .verify_cgroup()?;
        match state.as_str() {
            "Running" => Ok(RuntimeObservation::Running),
            "Paused" => Ok(RuntimeObservation::Paused),
            _ => bail!("VMM has no authoritative running/paused state: {state:?}"),
        }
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
        let reapers = self.inner.reapers.lock().unwrap();
        if let Some(processes) = reapers.get(id) {
            for process in processes {
                if !exited(process)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub fn config(&self) -> &FirecrackerConfig {
        &self.inner.config
    }

    fn bundle(&self, id: &str) -> PathBuf {
        self.inner.paths.vms.join(id)
    }
    fn cgroup(&self, id: &str) -> PathBuf {
        self.inner.paths.cgroup_parent.join(format!("bruh-vm-{id}"))
    }
    fn balloon_handle(&self, id: &str) -> Option<balloon::Handle> {
        self.inner
            .balloons
            .lock()
            .unwrap()
            .get(id)
            .map(balloon::Controller::handle)
    }

    /// Non-blocking VMM state and cached balloon reading for `Top`. Never
    /// opens a socket or contacts the guest.
    pub fn firecracker_top(&self, id: &str) -> Option<bruh_sandbox_api::pb::FirecrackerTop> {
        let handle = self.load_handle(id).ok()?;
        let (vmm_state, vmm_rss_bytes) = fs::read_to_string(handle.cgroup.join("cgroup.procs"))
            .ok()
            .and_then(|text| {
                text.lines()
                    .filter_map(|line| line.trim().parse::<u32>().ok())
                    .find_map(crate::top::read_proc_stat)
            })
            .unwrap_or_default();
        let balloon = self.balloon_handle(id);
        let (balloon_actual_bytes, balloon_target_bytes) = balloon
            .as_ref()
            .and_then(balloon::Handle::snapshot)
            .unwrap_or((0, 0));
        Some(bruh_sandbox_api::pb::FirecrackerTop {
            vmm_state,
            vmm_rss_bytes,
            balloon_managed: balloon.is_some(),
            balloon_actual_bytes,
            balloon_target_bytes,
            ..Default::default()
        })
    }

    async fn stop_balloon(&self, id: &str) {
        let controller = self.inner.balloons.lock().unwrap().remove(id);
        if let Some(controller) = controller {
            controller.stop().await;
        }
    }

    async fn abandon_balloon(&self, id: &str) -> Result<()> {
        if self.balloon_handle(id).is_some() {
            self.stop_balloon(id).await;
            balloon::deflate_unmanaged(&self.chroot(id)?)
                .await
                .context("lifecycle failed and the unmanaged balloon could not be deflated")?;
            eprintln!(
                "microVM {id}: full balloon deflation requested; left unmanaged after lifecycle failure"
            );
        }
        Ok(())
    }

    fn chroot(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .bundle(id)
            .join(JAIL)
            .join(self.inner.config.exec_name()?)
            .join(id)
            .join("root"))
    }

    /// Whether `id` is (or was, until deleted) one of this runtime's.
    pub fn owns(&self, id: &str) -> bool {
        validate_id(id).is_ok() && self.bundle(id).exists()
    }

    /// A connection to the guest's `GuestService`.
    pub async fn connect(&self, id: &str) -> Result<tokio::net::UnixStream> {
        validate_id(id)?;
        let handle = self.load_handle(id)?;
        ensure!(
            populated(&handle.cgroup)?,
            "runtime is not running; connect never starts it"
        );
        api::connect_vsock(&self.chroot(id)?.join(VSOCK_SOCKET), vm::GUEST_PORT).await
    }

    /// The probe `GetHost{check}` runs: binaries, KVM, sealed files, cgroup
    /// delegation.
    pub async fn check(&self) -> Result<()> {
        let _operation = self.inner.operations.lock("").await;
        validate_cgroup_parent(&self.inner.paths.cgroup_parent)?;
        let kvm = fs::metadata("/dev/kvm").context("/dev/kvm is missing")?;
        ensure!(
            std::os::unix::fs::FileTypeExt::is_char_device(&kvm.file_type()),
            "/dev/kvm is not a device"
        );
        {
            let mut verified = self.inner.verified.lock().unwrap();
            verified.asset = None;
            verified.kernel = None;
            verified.initrd = None;
        }
        self.verify_sealed()?;
        self.verify_binaries(true).await?;
        self.mkfs_version(true).await?;
        let probe = self
            .inner
            .paths
            .cgroup_parent
            .join(format!("bruh-probe-{}", Uuid::new_v4()));
        fs::create_dir(&probe).context("create cgroup delegation probe")?;
        let limits = VmLimits::of(
            &RuntimeResources {
                cpu_millis: None,
                memory_bytes: None,
                disk_bytes: None,
                cpu_request_millis: 0,
                memory_request_bytes: 0,
                pids_limit: 1,
            },
            self.inner.config.memory_overhead_bytes,
        )?;
        let result = configure_cgroup(&probe, limits);
        let cleanup = fs::remove_dir(&probe).context("remove cgroup delegation probe");
        result?;
        cleanup
    }

    /// `firecracker v1.x.y`, once verified.
    pub fn version(&self) -> Option<String> {
        self.inner
            .verified
            .lock()
            .unwrap()
            .binaries
            .as_ref()
            .map(|b| b.2.clone())
    }

    fn verify_sealed(&self) -> Result<()> {
        let inner = &self.inner;
        let mut guard = inner.verified.lock().unwrap();
        let verified = &mut *guard;
        let asset = inner.paths.assets.join(&inner.asset_id);
        verified.asset = Some(verify_asset_stamped(
            &asset,
            &inner.asset_id,
            verified.asset,
        )?);
        for (path, slot) in [
            (&inner.kernel, &mut verified.kernel),
            (&inner.initrd, &mut verified.initrd),
        ] {
            let file = open_regular_at(
                &open_directory(path.parent().context("sealed file has no directory")?)?,
                path.file_name().context("sealed file has no name")?,
            )?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.mode() & 0o7777 == 0o444 && metadata.nlink() == 1,
                "{} is not sealed",
                path.display()
            );
            let stamp = Stamp::of(&metadata);
            if *slot != Some(stamp) {
                let name = path.file_name().unwrap().to_string_lossy();
                let digest = name.split('.').next().unwrap_or_default();
                ensure!(
                    digest_file(file)? == digest,
                    "{} changed since it was sealed",
                    path.display()
                );
                *slot = Some(stamp);
            }
        }
        Ok(())
    }

    /// Both binaries report the same `v1.x` release; re-run whenever either
    /// file changes.
    async fn verify_binaries(&self, force: bool) -> Result<String> {
        let config = &self.inner.config;
        let stamps = (
            Stamp::of(&trusted_file(&config.firecracker, true)?.metadata()?),
            Stamp::of(&trusted_file(&config.jailer, true)?.metadata()?),
        );
        if let Some((a, b, version)) = &self.inner.verified.lock().unwrap().binaries
            && !force
            && (*a, *b) == stamps
        {
            return Ok(version.clone());
        }
        let firecracker = version_of(&config.firecracker).await?;
        let firecracker = parse_version(&firecracker, "Firecracker")?;
        let jailer = version_of(&config.jailer).await?;
        let jailer = parse_version(&jailer, "Jailer")?;
        ensure!(
            firecracker == jailer,
            "firecracker {firecracker} and jailer {jailer} differ"
        );
        let version = format!("firecracker {firecracker}");
        self.inner.verified.lock().unwrap().binaries = Some((stamps.0, stamps.1, version.clone()));
        Ok(version)
    }

    async fn mkfs_version(&self, force: bool) -> Result<(u32, u32)> {
        let mkfs = &self.inner.config.mkfs_ext4;
        let stamp = Stamp::of(&trusted_file(mkfs, true)?.metadata()?);
        if let Some((known, version)) = self.inner.verified.lock().unwrap().mkfs
            && known == stamp
            && !force
        {
            return Ok(version);
        }
        let mut command = tool(mkfs);
        command.arg("-V");
        let output = command_output(command, COMMAND_TIMEOUT).await?;
        let text = String::from_utf8_lossy(&output.stderr).into_owned()
            + &String::from_utf8_lossy(&output.stdout);
        let version = parse_mkfs_version(&text)
            .with_context(|| format!("{} is not e2fsprogs' mke2fs", mkfs.display()))?;
        ensure!(
            version >= (1, 43),
            "mkfs.ext4 -d needs e2fsprogs 1.43 or later"
        );
        self.inner.verified.lock().unwrap().mkfs = Some((stamp, version));
        Ok(version)
    }

    /// The working set's root disk, ready for the jail. A cold boot may grow
    /// to an explicit capacity (the guest grows the filesystem), but never
    /// shrinks or reapplies the host default to an existing disk. A memory
    /// restore requires its existing disk and must not change its capacity.
    /// Exact inherited capacities preserve legacy unaligned disks; newly built
    /// or resized disks must be aligned to 4096 bytes.
    async fn disk(&self, rootfs: &Path, disk_bytes: Option<u64>, restore: bool) -> Result<PathBuf> {
        let directory = rootfs.parent().context("rootfs has no parent")?;
        let disk = directory.join(DISK);
        let config = &self.inner.config;
        let metadata = match fs::symlink_metadata(&disk) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ensure!(!restore, "memory restore requires an existing root disk");
                eprintln!(
                    "converting {} into a microVM root disk (a gVisor generation)",
                    rootfs.display()
                );
                self.build_disk(rootfs, disk_bytes).await?;
                fs::symlink_metadata(&disk)?
            }
            Err(error) => return Err(error).context("inspect the root disk"),
        };
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "{} is not a plain disk image",
            disk.display()
        );
        validate_disk_bounds(metadata.len()).context("invalid existing root disk capacity")?;
        let selected_bytes = disk_bytes.unwrap_or(metadata.len());
        if restore {
            ensure!(
                selected_bytes == metadata.len(),
                "memory restore requires the exact root disk capacity ({} bytes, requested {selected_bytes})",
                metadata.len()
            );
        } else if selected_bytes != metadata.len() {
            validate_disk_bytes(selected_bytes)?;
            ensure!(
                selected_bytes >= metadata.len(),
                "cannot shrink the root disk from {} to {selected_bytes} bytes",
                metadata.len()
            );
        }
        if (metadata.uid(), metadata.gid()) != (config.uid, config.gid) {
            chown(&disk, config.uid, config.gid)?;
        }
        if metadata.len() < selected_bytes {
            OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&disk)?
                .set_len(selected_bytes)
                .context("extend the root disk")?;
        }
        Ok(disk)
    }

    /// Builds `disk.ext4` beside `rootfs` from it: once per image base (the
    /// Firecracker base), or once for a converted gVisor generation. The
    /// rootfs directory is prepared exactly as runsc's would be first. Only
    /// fresh disks use the host default when no capacity was selected.
    pub async fn build_disk(&self, rootfs: &Path, disk_bytes: Option<u64>) -> Result<()> {
        let directory = rootfs.parent().context("rootfs has no parent")?;
        let disk = directory.join(DISK);
        let config = &self.inner.config;
        let selected_bytes = disk_bytes.unwrap_or(config.disk_bytes);
        validate_disk_bytes(selected_bytes)?;
        let root = open_directory(rootfs)?;
        let identity = workload_identity(&root)?;
        prepare_rootfs(&root, &identity)?;
        let version = self.mkfs_version(false).await?;
        let staging = directory.join(format!(".{DISK}-{}", Uuid::new_v4()));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&staging)
            .context("create the root disk")?;
        // Only while the file is empty does the flag take.
        set_nocow(&file);
        let result = async {
            file.set_len(selected_bytes)?;
            drop(file);
            let mut command = tool(&config.mkfs_ext4);
            command.args(mkfs_args(rootfs, &staging, version));
            let output = command_output(command, MKFS_TIMEOUT).await?;
            ensure!(
                output.status.success(),
                "mkfs.ext4 -d failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            self.restore_guest_modes(rootfs, &staging).await?;
            fs::rename(&staging, &disk)?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_file(&staging);
        }
        result.context("build the microVM's root disk from the working set")
    }

    /// Gives the image back the set-ID modes the host tree lost to image
    /// sanitization (`images::GUEST_MODES`, beside the base's `base.json`):
    /// inside a microVM they are the guest kernel's business (`sudo`), and
    /// they exist only inside the image, never on the host.
    async fn restore_guest_modes(&self, rootfs: &Path, image: &Path) -> Result<()> {
        let Some(subvolume) = rootfs.parent().and_then(Path::parent) else {
            return Ok(());
        };
        let directory = open_directory(subvolume)?;
        let mut file = match open_regular_at(&directory, OsStr::new(crate::images::GUEST_MODES)) {
            Ok(file) => file,
            Err(_) if !subvolume.join(crate::images::GUEST_MODES).exists() => return Ok(()),
            Err(error) => return Err(error),
        };
        let modes: Vec<(String, u32)> = serde_json::from_slice(&read_limited(&mut file, 16 << 20)?)
            .context("decode the image's guest modes")?;
        let commands = guest_mode_commands(&modes);
        if commands.is_empty() {
            return Ok(());
        }
        let script = image.with_extension("debugfs");
        write_file(&script, commands.as_bytes(), 0o600)?;
        let mut command = tool(&self.debugfs());
        command.arg("-w").arg("-f").arg(&script).arg(image);
        let output = command_output(command, MKFS_TIMEOUT).await;
        let _ = fs::remove_file(&script);
        let output = output?;
        let errors = String::from_utf8_lossy(&output.stderr);
        let failed: Vec<&str> = errors
            .lines()
            .filter(|line| line.starts_with("set_inode_field"))
            .collect();
        ensure!(
            output.status.success() && failed.is_empty(),
            "restore the image's set-ID modes ({}): {}",
            output.status,
            failed.join("; ")
        );
        Ok(())
    }

    /// e2fsprogs' `debugfs`, beside the configured `mkfs.ext4`.
    fn debugfs(&self) -> PathBuf {
        self.inner
            .config
            .mkfs_ext4
            .parent()
            .unwrap_or(Path::new("/usr/sbin"))
            .join("debugfs")
    }

    /// Syncs and freezes the guest's root filesystem for a live snapshot.
    /// The guest thaws by itself when the connection closes or after
    /// [`vm::FREEZE_LIMIT`]; `thaw` ends it early.
    pub async fn freeze(&self, id: &str) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        let socket = self.chroot(id)?.join(VSOCK_SOCKET);
        if let Some(balloon) = self.balloon_handle(id) {
            balloon.frozen(true).await;
        }
        let mut steps = Timing::new("microVM freeze");
        let frozen = async {
            let mut stream = api::connect_vsock(&socket, vm::CONTROL_PORT).await?;
            steps.step("connect");
            stream.write_all(vm::FREEZE).await?;
            expect_line(&mut stream, vm::FROZEN).await?;
            steps.step("frozen");
            Ok::<_, anyhow::Error>(stream)
        };
        let result = timeout(FREEZE_TIMEOUT, frozen)
            .await
            .context("the guest did not freeze its filesystem in time")
            .and_then(|result| result);
        let stream = match result {
            Ok(stream) => stream,
            Err(error) => {
                self.abandon_balloon(id)
                    .await
                    .with_context(|| format!("freeze failed: {error:#}"))?;
                return Err(error);
            }
        };
        self.inner.frozen.lock().unwrap().insert(id.into(), stream);
        Ok(())
    }

    /// Ends a `freeze`. Dropping the connection thaws too, so an error here
    /// never leaves the guest frozen for longer than the bound.
    pub async fn thaw(&self, id: &str) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let _operation = self.inner.operations.lock(id).await;
        let stream = self.inner.frozen.lock().unwrap().remove(id);
        let Some(mut stream) = stream else {
            return Ok(());
        };
        let thawed = async {
            stream.write_all(vm::THAW).await?;
            expect_line(&mut stream, vm::THAWED).await
        };
        let result = timeout(FREEZE_TIMEOUT, thawed)
            .await
            .context("the guest did not confirm the thaw")
            .and_then(|result| result);
        drop(stream);
        if let Err(error) = result {
            self.abandon_balloon(id)
                .await
                .with_context(|| format!("thaw failed: {error:#}"))?;
            return Err(error);
        }
        if let Some(balloon) = self.balloon_handle(id) {
            balloon.frozen(false).await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn launch(
        &self,
        incarnation: &str,
        rootfs: &Path,
        resources: &RuntimeResources,
        image_env: &[String],
        network: Option<&Attachment>,
        docker: Option<u64>,
    ) -> Result<RuntimeHandle> {
        self.boot(
            incarnation,
            rootfs,
            resources,
            image_env,
            network,
            docker,
            false,
        )
        .await
    }

    /// A new incarnation from the working set of `rootfs`: booted, or with
    /// `restore` resumed from the memory `save_memory` left in it.
    #[allow(clippy::too_many_arguments)]
    pub async fn boot(
        &self,
        incarnation: &str,
        rootfs: &Path,
        resources: &RuntimeResources,
        image_env: &[String],
        network: Option<&Attachment>,
        docker: Option<u64>,
        restore: bool,
    ) -> Result<RuntimeHandle> {
        let mut steps = Timing::new(if restore {
            "microVM restore"
        } else {
            "microVM boot"
        });
        validate_id(incarnation)?;
        ensure!(
            docker.is_none() || network.is_some(),
            "a Docker engine needs NETWORK_MODE_FULL"
        );
        if let Some(network) = network {
            ensure!(
                network.tap && network.port == crate::network::veth_name(incarnation),
                "network port does not belong to incarnation {incarnation}"
            );
        }
        let config = &self.inner.config;
        let limits = VmLimits::of(resources, config.memory_overhead_bytes)?;
        if let Some(bytes) = docker {
            ensure!(
                bytes == 0 || bytes <= limits.memory_mib << 20,
                "RAM-backed Docker storage must be within the memory limit"
            );
        }
        let _operation = self.inner.operations.lock(incarnation).await;
        validate_cgroup_parent(&self.inner.paths.cgroup_parent)?;
        self.verify_sealed()?;
        self.verify_binaries(false).await?;
        ensure!(
            existing_cgroup(&self.inner.paths.cgroup_parent, incarnation)?.is_none(),
            "orphan microVM cgroup requires recovery: {incarnation}"
        );
        let disk = self.disk(rootfs, resources.disk_bytes, restore).await?;
        let state = self.state_directory(rootfs, restore)?;
        steps.step("disk");
        let identity = workload_identity(&open_directory(rootfs)?)?;
        let boot = BootConfig {
            hostname: format!("bruh-{incarnation}").chars().take(63).collect(),
            environment: environment(image_env, &identity)?,
            network: network.map(|n| vm::Network {
                mac: n.mac.clone(),
                address: n.address,
                prefix: n.prefix,
                gateway: n.gateway,
                resolv_conf: n.resolv_conf.clone(),
            }),
            docker,
            guest_port: vm::GUEST_PORT,
            control_port: vm::CONTROL_PORT,
            realtime_ns: 0,
            ready_port: vm::READY_PORT,
        };
        boot.validate()?;
        let bundle = self.bundle(incarnation);
        let cgroup = self.cgroup(incarnation);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&bundle)
            .with_context(|| {
                format!(
                    "reserve new microVM bundle {} (incarnations are not reused)",
                    bundle.display()
                )
            })?;
        fs::create_dir(&cgroup).with_context(|| {
            format!(
                "create microVM {incarnation} cgroup; retained bundle {}",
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
            profile: SECURITY_PROFILE.into(),
        };
        write_json(&bundle.join(IDENTITY), &serde_json::to_value(&handle)?)?;
        let result = async {
            configure_cgroup(&cgroup, limits)?;
            let chroot = self.chroot(incarnation)?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&chroot)?;
            // The jailed VMM needs to reach its root, and to own run/.
            fs::set_permissions(&chroot, fs::Permissions::from_mode(0o755))?;
            let run = chroot.join("run");
            fs::DirBuilder::new().mode(0o700).create(&run)?;
            chown(&run, config.uid, config.gid)?;
            let vm_json = vm_config(
                limits,
                network,
                &boot_args(&config.boot_args),
                config.writeback,
                config.balloon,
            );
            write_file(
                &chroot.join("vm.json"),
                &serde_json::to_vec_pretty(&vm_json)?,
                0o444,
            )?;
            write_file(&chroot.join("config.img"), &boot.encode()?, 0o444)?;
            let binds = [
                (self.inner.kernel.clone(), "vmlinux", true),
                (self.inner.initrd.clone(), "initrd.cpio", true),
                (disk.clone(), "rootfs.ext4", false),
                (state.clone(), STATE, false),
            ];
            for (_, target, _) in &binds {
                if *target == STATE {
                    fs::DirBuilder::new()
                        .mode(0o700)
                        .create(chroot.join(target))?;
                } else {
                    write_file(&chroot.join(target), b"", 0o400)?;
                }
            }
            let binds = binds
                .iter()
                .map(|(source, target, readonly)| {
                    Ok((
                        cstring(source.as_os_str())?,
                        cstring(chroot.join(target).as_os_str())?,
                        *readonly,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            let ready = match restore {
                false => Some(self.ready_listener(&chroot)?),
                true => None,
            };
            steps.step("jail");
            self.start(incarnation, &bundle, &cgroup, binds, !restore)
                .await?;
            let vmm = self.vmm(incarnation, &chroot, &cgroup)?;
            steps.step("jailer");
            if restore {
                self.load_snapshot(incarnation, &chroot, network).await?;
                steps.step("snapshot load");
            }
            let limit = if docker.is_some() {
                DOCKER_READY_TIMEOUT
            } else {
                READY_TIMEOUT
            };
            match ready {
                Some(listener) => {
                    self.await_signal(incarnation, listener, &vmm, limit)
                        .await?
                }
                None => self.await_ready(incarnation, &chroot, &vmm, limit).await?,
            }
            steps.step("guest ready");
            if restore {
                self.reconfigure(&chroot, &boot).await?;
                steps.step("reconfigure");
            }
            let controller = balloon::prepare(
                &chroot,
                config.balloon,
                restore,
                balloon_policy::Config {
                    memory_limit_bytes: limits.memory_mib << 20,
                    memory_request_bytes: resources.effective_memory_request(),
                },
            )
            .await?;
            if let Some(controller) = controller {
                self.inner
                    .balloons
                    .lock()
                    .unwrap()
                    .insert(incarnation.into(), controller);
            }
            // Register after inserting the balloon owner, so an already-readable
            // pidfd cannot race balloon creation and leave a dead polling task.
            if let Err(error) = self.watch_exit(&handle, vmm) {
                self.stop_balloon(incarnation).await;
                return Err(error);
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = result {
            return Err(error.context(format!(
                "launch microVM {incarnation}; bundle and cgroup retained for fenced recovery{}",
                console_tail(&bundle)
            )));
        }
        self.inner
            .running
            .lock()
            .unwrap()
            .insert(incarnation.into());
        Ok(handle)
    }

    /// The working set's `bundle/vm/`, bound into the jail at `/state`: where
    /// `save_memory` writes and `restore` reads. Owned by the jail UID.
    fn state_directory(&self, rootfs: &Path, restore: bool) -> Result<PathBuf> {
        let config = &self.inner.config;
        let bundle = rootfs.parent().context("rootfs has no parent")?;
        let bundle_dir = open_directory(bundle)?;
        let bundle_meta = bundle_dir.metadata()?;
        ensure!(
            bundle_meta.uid() == 0 && bundle_meta.mode() & 0o022 == 0,
            "unsafe working bundle"
        );
        let state = bundle.join(WORKING_STATE);
        let state_dir = match open_dir_at(&bundle_dir, OsStr::new(WORKING_STATE)) {
            Ok(dir) => dir,
            Err(error) => {
                if fs::symlink_metadata(&state)
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    ensure!(!restore, "the working set holds no saved memory");
                    fs::DirBuilder::new().mode(0o700).create(&state)?;
                    open_dir_at(&bundle_dir, OsStr::new(WORKING_STATE))?
                } else {
                    return Err(error)
                        .with_context(|| format!("{} is not a directory", state.display()));
                }
            }
        };
        if restore {
            for name in [VMSTATE, MEMORY] {
                open_state_file_required(&state_dir, OsStr::new(name), config.uid)
                    .with_context(|| format!("the working set holds no valid saved {name}"))?;
            }
        } else {
            // A booted incarnation's memory never comes from these
            // (left by an earlier memory suspension of this working
            // set's history): `save_memory` then knows that a `mem`
            // present is the backing of a restored VM.
            for name in [VMSTATE, MEMORY, DIRTY, BASE, MERGED] {
                unlink_at(&state_dir, OsStr::new(name), true)
                    .context("remove stale saved memory")?;
            }
        }
        if unsafe { libc::fchown(state_dir.as_raw_fd(), config.uid, config.gid) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("chown {}", state.display()));
        }
        Ok(state)
    }

    /// Loads the saved VM into the fresh, unconfigured VMM, on the new tap,
    /// and resumes it. Memory is mapped privately and read on first touch.
    async fn load_snapshot(
        &self,
        id: &str,
        chroot: &Path,
        network: Option<&Attachment>,
    ) -> Result<()> {
        let socket = chroot.join(API_SOCKET);
        let end = Instant::now() + API_START;
        loop {
            match api::call(&socket, "GET", "/", None, PROBE).await {
                Ok(_) => break,
                Err(error) if Instant::now() >= end => {
                    return Err(error.context(format!("microVM {id}'s API did not start")));
                }
                Err(_) => sleep(Duration::from_millis(2)).await,
            }
        }
        let mut body = json!({
            "snapshot_path": format!("/{STATE}/{VMSTATE}"),
            "mem_backend": {"backend_type": "File", "backend_path": format!("/{STATE}/{MEMORY}")},
            "resume_vm": true,
            "track_dirty_pages": true,
        });
        if let Some(network) = network {
            body["network_overrides"] =
                json!([{"iface_id": "eth0", "host_dev_name": network.port}]);
        }
        api::call(
            &socket,
            "PUT",
            "/snapshot/load",
            Some(&body),
            COMMAND_TIMEOUT,
        )
        .await
        .context("restore the saved microVM")?;
        Ok(())
    }

    /// Tells a restored guest who it is now.
    async fn reconfigure(&self, chroot: &Path, boot: &BootConfig) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let socket = chroot.join(VSOCK_SOCKET);
        // Its clock stopped while it was saved.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let request = BootConfig {
            realtime_ns: now.as_nanos() as u64,
            ..boot.clone()
        }
        .reconfigure_request()?;
        let done = async {
            let mut stream = api::connect_vsock(&socket, vm::CONTROL_PORT).await?;
            stream.write_all(&request).await?;
            expect_line(&mut stream, vm::OK).await
        };
        timeout(FREEZE_TIMEOUT, done)
            .await
            .context("the restored guest did not take its new identity in time")?
            .context("reconfigure the restored guest")
    }

    /// Pauses a held incarnation, writes its VM state and sparse memory diff into
    /// the working set (new files: a restored VM's memory is still backed by
    /// the old ones) and kills it: the guest never runs again, so its disk
    /// stays what its memory knows.
    pub async fn save_memory(&self, id: &str, rootfs: &Path) -> Result<()> {
        let mut steps = Timing::new("microVM save memory");
        let _operation = self.inner.operations.lock(id).await;
        let _handle = self.load_handle(id)?;
        self.stop_balloon(id).await;
        self.inner.running.lock().unwrap().remove(id);
        drop(self.inner.frozen.lock().unwrap().remove(id));
        if self.state(id).await? != "Paused" {
            self.set_state(id, "Paused").await?;
        }
        steps.step("pause");
        let chroot = self.chroot(id)?;
        let config = &self.inner.config;
        // Open the host-side `bundle/vm/` directly through root-owned parents;
        // never resolve jail-owned names through `/proc/<pid>/root`.
        let bundle = rootfs.parent().context("rootfs has no parent")?;
        let bundle_dir = open_directory(bundle)?;
        let bundle_meta = bundle_dir.metadata()?;
        ensure!(
            bundle_meta.uid() == 0 && bundle_meta.mode() & 0o022 == 0,
            "unsafe working bundle"
        );
        let state_dir = open_dir_at(&bundle_dir, OsStr::new(WORKING_STATE))?;
        ensure!(
            state_dir.metadata()?.uid() == config.uid,
            "unsafe microVM state directory ownership"
        );
        for name in [VMSTATE, DIRTY, MERGED] {
            unlink_at(&state_dir, OsStr::new(name), true)?;
        }
        // A restored VM's memory is the `mem` it was restored from plus the
        // pages dirtied since; a booted one's, the pages dirtied since boot.
        // Keep the old file's inode (it backs the running VM) as the base.
        let restored = match open_state_file(&state_dir, OsStr::new(MEMORY), config.uid)
            .context("inspect saved memory")?
        {
            Some(file) => {
                drop(file);
                unlink_at(&state_dir, OsStr::new(BASE), true)?;
                rename_at(&state_dir, OsStr::new(MEMORY), OsStr::new(BASE))
                    .context("set the saved memory aside")?;
                true
            }
            None => false,
        };
        let body = json!({
            "snapshot_type": "Diff",
            "snapshot_path": format!("/{STATE}/{VMSTATE}"),
            "mem_file_path": format!("/{STATE}/{DIRTY}"),
        });
        api::call(
            &chroot.join(API_SOCKET),
            "PUT",
            "/snapshot/create",
            Some(&body),
            MEMORY_TIMEOUT,
        )
        .await
        .context("save the microVM's memory")?;
        steps.step("snapshot create");
        let vmstate_meta =
            open_state_file_required(&state_dir, OsStr::new(VMSTATE), config.uid)?.metadata()?;
        let expected_vmstate = (vmstate_meta.dev(), vmstate_meta.ino());
        let expected_mem = if restored {
            unlink_at(&state_dir, OsStr::new(MERGED), true)?;
            let merged_id = merge_memory_at(
                &state_dir,
                OsStr::new(BASE),
                OsStr::new(DIRTY),
                OsStr::new(MERGED),
                config.uid,
                config.gid,
            )
            .context("merge the saved memory")?;
            rename_at(&state_dir, OsStr::new(MERGED), OsStr::new(MEMORY))?;
            unlink_at(&state_dir, OsStr::new(DIRTY), true)?;
            unlink_at(&state_dir, OsStr::new(BASE), true)?;
            steps.step("merge");
            merged_id
        } else {
            let dirty_meta =
                open_state_file_required(&state_dir, OsStr::new(DIRTY), config.uid)?.metadata()?;
            rename_at(&state_dir, OsStr::new(DIRTY), OsStr::new(MEMORY))?;
            (dirty_meta.dev(), dirty_meta.ino())
        };
        self.end(id, false).await?;
        // Re-verify once the VMM is dead so a last-moment rename race inside
        // `/state` cannot leave a symlink or foreign file to be sealed.
        let mem_meta =
            open_state_file_required(&state_dir, OsStr::new(MEMORY), config.uid)?.metadata()?;
        ensure!(
            (mem_meta.dev(), mem_meta.ino()) == expected_mem,
            "saved memory changed before VMM exit"
        );
        let vmstate_after =
            open_state_file_required(&state_dir, OsStr::new(VMSTATE), config.uid)?.metadata()?;
        ensure!(
            (vmstate_after.dev(), vmstate_after.ino()) == expected_vmstate,
            "saved vmstate changed before VMM exit"
        );
        steps.step("kill");
        Ok(())
    }

    /// Runs the jailer until it has started the VMM in its PID namespace;
    /// with `configured`, the VMM boots its config file at once, otherwise
    /// it waits for a snapshot to load.
    async fn start(
        &self,
        id: &str,
        bundle: &Path,
        cgroup: &Path,
        binds: Vec<(CString, CString, bool)>,
        configured: bool,
    ) -> Result<()> {
        let config = &self.inner.config;
        let (reader, writer) = pipe()?;
        spawn_console(reader, &bundle.join(CONSOLE))?;
        let procs = OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(cgroup.join("cgroup.procs"))
            .context("open the microVM's cgroup")?;
        let mut command = tool(&config.jailer);
        command
            .args(jailer_args(config, id, &bundle.join(JAIL), configured))
            .stdout(Stdio::from(writer.try_clone()?))
            .stderr(Stdio::from(writer));
        unsafe {
            command.pre_exec(move || jail_namespace(&procs, &binds));
        }
        let mut child = command.spawn().context("spawn the jailer")?;
        let status = match timeout(COMMAND_TIMEOUT, child.wait()).await {
            Ok(status) => status?,
            Err(_) => {
                let _ = child.start_kill();
                bail!("the jailer did not start Firecracker within {COMMAND_TIMEOUT:?}");
            }
        };
        ensure!(status.success(), "the jailer failed ({status})");
        Ok(())
    }

    /// The VMM the jailer reported, pinned by a pidfd and proven to be in
    /// the incarnation's cgroup.
    fn vmm(&self, id: &str, chroot: &Path, cgroup: &Path) -> Result<OwnedFd> {
        let name = format!("{}.pid", self.inner.config.exec_name()?);
        let mut file = open_regular_at(&open_directory(chroot)?, OsStr::new(&name))
            .with_context(|| format!("the jailer did not report a VMM PID for {id}"))?;
        let pid: u64 = std::str::from_utf8(&read_limited(&mut file, 32)?)?
            .trim()
            .parse()
            .context("invalid VMM PID")?;
        ensure!(pid > 0 && pid <= i32::MAX as u64, "invalid VMM PID");
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as i32, 0) };
        ensure!(
            fd >= 0,
            "the VMM exited before verification: {}",
            std::io::Error::last_os_error()
        );
        let vmm = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        verify_process_cgroup(pid, cgroup)?;
        ensure!(!exited(&vmm)?, "the VMM exited during verification");
        self.inner
            .reapers
            .lock()
            .unwrap()
            .entry(id.into())
            .or_default()
            .push(vmm.try_clone()?);
        Ok(vmm)
    }

    /// Ready once the guest port accepts: `serve` listens only when it (and
    /// a Docker engine) is.
    /// Where a booting guest reports readiness: Firecracker forwards the
    /// guest's connection to host port [`vm::READY_PORT`] here.
    fn ready_listener(&self, chroot: &Path) -> Result<tokio::net::UnixListener> {
        let run = chroot.join("run");
        let name = format!("v.sock_{}", vm::READY_PORT);
        let directory = File::open(&run)?;
        let short = format!("/proc/self/fd/{}/{name}", directory.as_raw_fd());
        let listener = tokio::net::UnixListener::bind(&short)
            .with_context(|| format!("listen on {}", run.join(&name).display()))?;
        // The jailed VMM connects to it.
        chown(
            &run.join(&name),
            self.inner.config.uid,
            self.inner.config.gid,
        )?;
        Ok(listener)
    }

    /// Ready once the guest reports it: `serve` listens (and, with Docker,
    /// the engine answers). The VMM exiting first fails at once.
    async fn await_signal(
        &self,
        id: &str,
        listener: tokio::net::UnixListener,
        vmm: &OwnedFd,
        limit: Duration,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt, Interest, unix::AsyncFd};
        let vmm = AsyncFd::with_interest(vmm.try_clone()?, Interest::READABLE)?;
        let signal = async {
            let (mut stream, _) = listener.accept().await?;
            let mut byte = [0];
            stream.read_exact(&mut byte).await?;
            ensure!(byte == vm::READY, "invalid readiness notification");
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            _ = vmm.readable() => bail!("microVM {id} exited before its guest was ready"),
            result = timeout(limit, signal) => result
                .with_context(|| format!("microVM {id}'s guest was not ready within {limit:?}"))?,
        }
    }

    /// Ready once the guest port accepts (a restored guest, which reports
    /// nothing: it was ready when saved).
    async fn await_ready(
        &self,
        id: &str,
        chroot: &Path,
        vmm: &OwnedFd,
        limit: Duration,
    ) -> Result<()> {
        use tokio::io::{Interest, unix::AsyncFd};
        let end = Instant::now() + limit;
        let vmm = AsyncFd::with_interest(vmm.try_clone()?, Interest::READABLE)?;
        let socket = chroot.join(VSOCK_SOCKET);
        let mut last = None;
        loop {
            tokio::select! {
                _ = vmm.readable() => bail!("microVM {id} exited before its guest answered"),
                probe = timeout(PROBE, api::connect_vsock(&socket, vm::GUEST_PORT)) => {
                    match probe {
                        Ok(Ok(_stream)) => return Ok(()),
                        Ok(Err(error)) => last = Some(error),
                        Err(_) => {}
                    }
                }
            }
            if Instant::now() >= end {
                bail!(
                    "microVM {id}'s guest did not answer within {limit:?}{}",
                    last.map(|e| format!(": {e:#}")).unwrap_or_default()
                );
            }
            sleep(PROBE_INTERVAL).await;
        }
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
            IdentityMismatch("unsafe microVM bundle".into())
        );
        let mut file = open_regular_at_owned(&directory, OsStr::new(IDENTITY), bundle_uid)?;
        let handle: RuntimeHandle = serde_json::from_slice(&read_limited(&mut file, 16 * 1024)?)?;
        ensure!(
            handle.id == id
                && handle.bundle == bundle
                && cgroup_paths(&self.inner.paths.cgroup_parent, id).contains(&handle.cgroup)
                && handle.bundle_inode == metadata.ino()
                && handle.profile == SECURITY_PROFILE,
            IdentityMismatch(format!("microVM identity mismatch for {id}"))
        );
        if let Some(cgroup) = existing_cgroup(&self.inner.paths.cgroup_parent, id)? {
            ensure!(
                cgroup == handle.cgroup
                    && fs::symlink_metadata(&cgroup)?.ino() == handle.cgroup_inode,
                IdentityMismatch(format!(
                    "microVM cgroup identity changed for {id}; refusing to signal a replacement"
                ))
            );
        }
        Ok(handle)
    }

    async fn api(&self, id: &str, method: &str, path: &str, body: Option<Value>) -> Result<Value> {
        #[cfg(test)]
        if method == "GET"
            && path == "/"
            && let Some(fixture) = &self.inner.observation_fixture
        {
            return fixture.state().await;
        }
        let socket = self.chroot(id)?.join(API_SOCKET);
        api::call(&socket, method, path, body.as_ref(), COMMAND_TIMEOUT).await
    }

    async fn state(&self, id: &str) -> Result<String> {
        let info = self.api(id, "GET", "/", None).await?;
        Ok(info["state"].as_str().unwrap_or_default().to_owned())
    }

    async fn set_state(&self, id: &str, state: &str) -> Result<()> {
        self.api(id, "PATCH", "/vm", Some(json!({ "state": state })))
            .await?;
        Ok(())
    }

    pub async fn pause(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        if let Some(balloon) = self.balloon_handle(id) {
            balloon.running(false).await;
        }
        self.inner.running.lock().unwrap().remove(id);
        self.set_state(id, "Paused").await?;
        ensure!(self.state(id).await? == "Paused", "microVM did not pause");
        Ok(())
    }

    pub async fn resume(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        self.set_state(id, "Resumed").await?;
        ensure!(self.state(id).await? == "Running", "microVM did not resume");
        self.inner.running.lock().unwrap().insert(id.into());
        if let Some(balloon) = self.balloon_handle(id) {
            balloon.running(true).await;
        }
        Ok(())
    }

    pub async fn recover_pause(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.load_handle(id)?;
        match self.state(id).await?.as_str() {
            "Paused" => {
                self.set_state(id, "Resumed").await?;
                ensure!(self.state(id).await? == "Running", "microVM did not resume");
            }
            "Running" => {}
            other => bail!("microVM is {other:?} after a failed pause"),
        }
        self.inner.running.lock().unwrap().insert(id.into());
        if let Some(balloon) = self.balloon_handle(id) {
            balloon.running(true).await;
        }
        Ok(())
    }

    /// Asks the guest to stop (the power port, then Ctrl-Alt-Del), then kills
    /// the cgroup; reaps the VMM and removes the cgroup. Keeps the bundle.
    pub async fn stop(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.stop_locked(id).await
    }

    async fn stop_locked(&self, id: &str) -> Result<()> {
        self.end(id, true).await
    }

    /// Ends an incarnation: asked to shut down first when `graceful`, then
    /// killed; reaped; its cgroup removed.
    async fn end(&self, id: &str, graceful: bool) -> Result<()> {
        validate_id(id)?;
        self.stop_balloon(id).await;
        self.inner.running.lock().unwrap().remove(id);
        // Closing a held freeze thaws the guest, which then can stop.
        drop(self.inner.frozen.lock().unwrap().remove(id));
        let existing = existing_cgroup(&self.inner.paths.cgroup_parent, id)?;
        if !self.bundle(id).try_exists()? {
            ensure!(
                existing.is_none(),
                "orphan microVM cgroup requires recovery: {id}"
            );
            ensure!(
                self.watched_process_exited(id, None)?,
                "owned VMM is still alive without its bundle"
            );
            return Ok(());
        }
        // A bundle without a decodable identity was never handed to the
        // jailer (bundle files are not synced, and no VM survives a host
        // crash), or its deletion was interrupted: only the cgroup can hold
        // anything, and it is ours by name. A decodable identity must match.
        let handle = self.load_handle(id);
        let torn = handle.is_err()
            && serde_json::from_slice::<RuntimeHandle>(
                &fs::read(self.bundle(id).join(IDENTITY)).unwrap_or_default(),
            )
            .is_err();
        let cgroup = if torn {
            existing.unwrap_or_else(|| self.cgroup(id))
        } else {
            handle?.cgroup
        };
        if cgroup.try_exists()? && populated(&cgroup)? {
            if !torn && graceful {
                self.shut_down(id, &cgroup).await;
            }
            if populated(&cgroup)? {
                write_control(&cgroup.join("cgroup.kill"), "1")?;
            }
            let end = Instant::now() + KILL_TIMEOUT;
            while populated(&cgroup)? {
                ensure!(
                    Instant::now() < end,
                    "microVM {id} cgroup remains populated after KILL; retained for recovery"
                );
                sleep(Duration::from_millis(20)).await;
            }
        }
        reap_owned_pidfds(&self.inner.reapers, id).await?;
        if cgroup.try_exists()? {
            remove_cgroup_tree(&cgroup)?;
        }
        Ok(())
    }

    /// Best effort, bounded: a clean guest shutdown flushes the guest's page
    /// cache to the disk, which the checkpoint after a suspension needs.
    async fn shut_down(&self, id: &str, cgroup: &Path) {
        let Ok(chroot) = self.chroot(id) else {
            return;
        };
        if self.state(id).await.ok().as_deref() == Some("Paused") {
            let _ = self.set_state(id, "Resumed").await;
        }
        let asked = async {
            use tokio::io::AsyncWriteExt;
            let mut stream =
                api::connect_vsock(&chroot.join(VSOCK_SOCKET), vm::CONTROL_PORT).await?;
            stream.write_all(vm::SHUTDOWN).await?;
            stream.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        };
        if !matches!(timeout(PROBE, asked).await, Ok(Ok(()))) {
            let _ = self
                .api(
                    id,
                    "PUT",
                    "/actions",
                    Some(json!({"action_type": "SendCtrlAltDel"})),
                )
                .await;
        }
        let end = Instant::now() + STOP_TIMEOUT;
        while Instant::now() < end && populated(cgroup).unwrap_or(false) {
            sleep(Duration::from_millis(20)).await;
        }
    }

    pub async fn delete(&self, id: &str) -> Result<()> {
        let _operation = self.inner.operations.lock(id).await;
        self.stop_locked(id).await?;
        let bundle = self.bundle(id);
        if bundle.try_exists()? {
            let directory = open_directory(&bundle)?.metadata()?;
            ensure!(
                directory.uid() == 0 && directory.mode() & 0o077 == 0,
                "unsafe microVM bundle"
            );
            // Identity last, so an interrupted deletion stays identifiable.
            for entry in fs::read_dir(&bundle)? {
                let entry = entry?;
                if entry.file_name() == IDENTITY {
                    continue;
                }
                // The VMM is gone and the jail was only ever mounted in its
                // namespace; removal never follows a symlink.
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
            let identity = bundle.join(IDENTITY);
            if identity.exists() {
                fs::remove_file(identity)?;
            }
            fs::remove_dir(&bundle)?;
            File::open(&self.inner.paths.vms)?.sync_all()?;
        }
        self.inner.watches.lock().unwrap().remove(id);
        Ok(())
    }
}

/// In the jailer's child, before it runs: join the incarnation's cgroup, then
/// a private mount namespace in which the disk, kernel and initramfs are
/// bound into the jail. The jailer's own mount namespace inherits them; the
/// host's never sees them. Only async-signal-safe calls.
fn jail_namespace(procs: &File, binds: &[(CString, CString, bool)]) -> std::io::Result<()> {
    let error = std::io::Error::last_os_error;
    unsafe {
        if libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1) != 1 {
            return Err(error());
        }
        if libc::unshare(libc::CLONE_NEWNS) != 0 {
            return Err(error());
        }
        let root = c"/";
        if libc::mount(
            std::ptr::null(),
            root.as_ptr(),
            std::ptr::null(),
            libc::MS_SLAVE | libc::MS_REC,
            std::ptr::null(),
        ) != 0
        {
            return Err(error());
        }
        for (source, target, readonly) in binds {
            if libc::mount(
                source.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                libc::MS_BIND,
                std::ptr::null(),
            ) != 0
            {
                return Err(error());
            }
            if *readonly
                && libc::mount(
                    std::ptr::null(),
                    target.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY,
                    std::ptr::null(),
                ) != 0
            {
                return Err(error());
            }
        }
    }
    Ok(())
}

/// Both legal placements remain recoverable when the pool is toggled. Never
/// migrate a resident VM or accept an arbitrary path from its identity file.
fn cgroup_paths(active_parent: &Path, id: &str) -> [PathBuf; 2] {
    crate::resources::cgroup_parents(active_parent)
        .map(|parent| parent.join(format!("bruh-vm-{id}")))
}

fn existing_cgroup(active_parent: &Path, id: &str) -> Result<Option<PathBuf>> {
    let mut found = None;
    for path in cgroup_paths(active_parent, id) {
        let parent = path.parent().context("microVM cgroup has no parent")?;
        match fs::symlink_metadata(parent) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                IdentityMismatch("unsafe microVM cgroup parent".into())
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).context("inspect microVM cgroup parent"),
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    metadata.is_dir(),
                    IdentityMismatch(format!("unsafe microVM cgroup {}", path.display()))
                );
                ensure!(
                    found.is_none(),
                    IdentityMismatch(format!(
                        "ambiguous microVM cgroups for {id}; refusing recovery"
                    ))
                );
                found = Some(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect microVM cgroup"),
        }
    }
    Ok(found)
}

fn configure_cgroup(path: &Path, limits: VmLimits) -> Result<()> {
    for (name, value) in limits.controls() {
        write_control(&path.join(name), &value)?;
    }
    for (name, value) in limits.controls() {
        ensure!(
            fs::read_to_string(path.join(name))?.trim() == value,
            "microVM resource limit {name} was not enforced"
        );
    }
    Ok(())
}

/// A host tool with a scrubbed environment, in its own process group.
fn tool(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LANG", "C.UTF-8")
        .current_dir("/")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    command
}

async fn version_of(program: &Path) -> Result<String> {
    let mut command = tool(program);
    command.arg("--version");
    let output = command_output(command, COMMAND_TIMEOUT).await?;
    ensure!(
        output.status.success(),
        "{} --version failed ({})",
        program.display(),
        output.status
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn cstring(value: &OsStr) -> Result<CString> {
    CString::new(value.as_bytes()).context("path contains NUL")
}

fn chown(path: &Path, uid: u32, gid: u32) -> Result<()> {
    std::os::unix::fs::lchown(path, Some(uid), Some(gid))
        .with_context(|| format!("chown {}", path.display()))
}

fn digest_file(mut file: File) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Publishes `bytes` as `directory/<sha256><suffix>`, read-only, once.
fn seal(bytes: &[u8], directory: &Path, suffix: &str) -> Result<PathBuf> {
    let digest = format!("{:x}", Sha256::digest(bytes));
    let target = directory.join(format!("{digest}{suffix}"));
    if target.try_exists()? {
        let file = open_regular_at(&open_directory(directory)?, target.file_name().unwrap())?;
        ensure!(
            digest_file(file)? == digest,
            "{} is damaged",
            target.display()
        );
        fs::set_permissions(&target, fs::Permissions::from_mode(0o444))?;
        return Ok(target);
    }
    let staging = directory.join(format!(".seal-{}", Uuid::new_v4()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&staging)?;
        // Explicitly: the service's umask (0077) narrows creation modes.
        file.set_permissions(fs::Permissions::from_mode(0o444))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&staging, &target)?;
        File::open(directory)?.sync_all()?;
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staging);
    }
    result?;
    Ok(target)
}

fn seal_kernel(kernel: &Path, kernels: &Path) -> Result<PathBuf> {
    let mut file = trusted_file(kernel, false).context("validate the microVM kernel")?;
    let bytes = read_limited(&mut file, KERNEL_LIMIT)?;
    ensure!(
        bytes.starts_with(b"\x7fELF"),
        "{} is not an uncompressed vmlinux (ELF)",
        kernel.display()
    );
    seal(&bytes, kernels, ".vmlinux")
}

fn seal_initrd(guestd: &Path, asset_id: &str, initrds: &Path) -> Result<PathBuf> {
    let mut file = File::open(guestd)?;
    let bytes = read_limited(&mut file, 256 << 20)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == asset_id,
        "guest daemon asset changed"
    );
    seal(&initramfs(&bytes), initrds, ".cpio")
}

// <linux/fs.h>
const FICLONE: libc::Ioctl = 0x4004_9409u32 as libc::Ioctl;
const FICLONERANGE: libc::Ioctl = 0x4020_940du32 as libc::Ioctl;

#[repr(C)]
struct CloneRange {
    src_fd: i64,
    src_offset: u64,
    src_length: u64,
    dest_offset: u64,
}

fn open_state_file(state_dir: &File, name: &OsStr, uid: u32) -> Result<Option<File>> {
    let name_c = cstring(name)?;
    let fd = unsafe {
        libc::openat(
            state_dir.as_raw_fd(),
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(error).with_context(|| format!("open saved state {}", name.to_string_lossy()));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.uid() == uid && metadata.nlink() == 1,
        "unsafe saved state file {}",
        name.to_string_lossy()
    );
    Ok(Some(file))
}

fn open_state_file_required(state_dir: &File, name: &OsStr, uid: u32) -> Result<File> {
    open_state_file(state_dir, name, uid)?
        .with_context(|| format!("missing saved state file {}", name.to_string_lossy()))
}

fn unlink_at(dir: &File, name: &OsStr, ignore_missing: bool) -> Result<()> {
    let name_c = cstring(name)?;
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name_c.as_ptr(), 0) } != 0 {
        let error = std::io::Error::last_os_error();
        if ignore_missing && error.kind() == std::io::ErrorKind::NotFound {
            return Ok(());
        }
        return Err(error).with_context(|| format!("unlink {}", name.to_string_lossy()));
    }
    Ok(())
}

fn rename_at(dir: &File, from: &OsStr, to: &OsStr) -> Result<()> {
    let from_c = cstring(from)?;
    let to_c = cstring(to)?;
    if unsafe {
        libc::renameat(
            dir.as_raw_fd(),
            from_c.as_ptr(),
            dir.as_raw_fd(),
            to_c.as_ptr(),
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).with_context(|| {
            format!(
                "rename {} to {}",
                from.to_string_lossy(),
                to.to_string_lossy()
            )
        });
    }
    Ok(())
}

fn create_state_file(dir: &File, name: &OsStr, uid: u32, gid: u32) -> Result<File> {
    let name_c = cstring(name)?;
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name_c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("create {}", name.to_string_lossy()));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    if unsafe { libc::fchown(file.as_raw_fd(), uid, gid) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("chown {}", name.to_string_lossy()));
    }
    Ok(file)
}

/// `merged_name` = `base_name` with every data range of the sparse
/// `dirty_name` on top, by reflinks only: a clone of `base_name` (O(1)), then
/// one `FICLONERANGE` per range of `dirty_name` (`SEEK_DATA`/`SEEK_HOLE`). No
/// byte is copied; `merged_name` shares its extents with both. Inputs are
/// opened relative to `state_dir` with `O_NOFOLLOW | O_NONBLOCK`, regular
/// single-link files owned by `uid`, and `merged_name` is created exclusively.
pub(crate) fn merge_memory_at(
    state_dir: &File,
    base_name: &OsStr,
    dirty_name: &OsStr,
    merged_name: &OsStr,
    uid: u32,
    gid: u32,
) -> Result<(u64, u64)> {
    let base = open_state_file_required(state_dir, base_name, uid)?;
    let dirty = open_state_file_required(state_dir, dirty_name, uid)?;
    let out = create_state_file(state_dir, merged_name, uid, gid)?;
    merge_memory_fds(&base, &dirty, &out)?;
    let meta = out.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn merge_memory_fds(base: &File, dirty: &File, out: &File) -> Result<()> {
    let cloned = unsafe { libc::ioctl(out.as_raw_fd(), FICLONE, base.as_raw_fd()) };
    ensure!(
        cloned == 0,
        "reflink the saved memory: {}",
        std::io::Error::last_os_error()
    );
    let length = dirty.metadata()?.len();
    let mut offset: i64 = 0;
    while (offset as u64) < length {
        let data = unsafe { libc::lseek(dirty.as_raw_fd(), offset, libc::SEEK_DATA) };
        if data < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ENXIO) {
                break;
            }
            return Err(error).context("find dirtied memory");
        }
        let hole = unsafe { libc::lseek(dirty.as_raw_fd(), data, libc::SEEK_HOLE) };
        ensure!(
            hole > data,
            "find the end of dirtied memory: {}",
            std::io::Error::last_os_error()
        );
        let range = CloneRange {
            src_fd: dirty.as_raw_fd() as i64,
            src_offset: data as u64,
            src_length: (hole - data) as u64,
            dest_offset: data as u64,
        };
        ensure!(
            unsafe { libc::ioctl(out.as_raw_fd(), FICLONERANGE, &range as *const CloneRange) } == 0,
            "reflink dirtied memory at {data}: {}",
            std::io::Error::last_os_error()
        );
        offset = hole;
    }
    if out.metadata()?.len() < length {
        out.set_len(length)?;
    }
    Ok(())
}

/// (read, write), both close-on-exec.
fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error()).context("create console pipe");
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Copies the VMM's output (the serial console, its log, the jailer's
/// errors) to `path` until EOF, keeping the first [`CONSOLE_LIMIT`] bytes.
fn spawn_console(reader: OwnedFd, path: &Path) -> Result<()> {
    let mut log = OpenOptions::new()
        .append(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .context("create the console log")?;
    let mut reader = tokio::net::unix::pipe::Receiver::from_owned_fd(reader)?;
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut written = 0u64;
        let mut buffer = vec![0; 16 * 1024];
        loop {
            let read = match reader.read(&mut buffer).await {
                Ok(0) | Err(_) => return,
                Ok(read) => read,
            };
            let keep = (CONSOLE_LIMIT.saturating_sub(written) as usize).min(read);
            if keep > 0 && log.write_all(&buffer[..keep]).is_ok() {
                written += keep as u64;
            }
        }
    });
    Ok(())
}

/// The end of an incarnation's console, for a launch error.
fn console_tail(bundle: &Path) -> String {
    let Ok(bytes) = fs::read(bundle.join(CONSOLE)) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(2048);
    let text = String::from_utf8_lossy(&bytes[start..]);
    match text.trim() {
        "" => String::new(),
        text => format!("; console:\n{text}"),
    }
}
