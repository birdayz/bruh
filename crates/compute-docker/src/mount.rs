//! Session-owned SSHFS mounts. The provider brokers SFTP directly over Docker's
//! authenticated stdio transport; there is no nested SSH authentication layer.
use crate::{
    broker::Broker,
    docker::{Docker, WORKSPACE, command_output},
};
use anyhow::{Context, Result, bail};
use bruh_sandbox_api::mount::{mounted, prepare_directory, sshfs_args};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::File,
    os::{
        fd::OwnedFd,
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::Mutex as AsyncMutex,
    task::JoinSet,
};

#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub computer: String,
    pub request_id: String,
    pub docker_context: String,
    pub mountpoint: PathBuf,
    pub read_only: bool,
    pub state: String,
    pub error: Option<String>,
}
struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        if let Some(pid) = self.0.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.0.start_kill();
    }
}
struct Mount {
    entry: Entry,
    spec: crate::DockerConfig,
    source: String,
    mount_id: Option<u64>,
    sshfs: Process,
    transport: Process,
    errors: Arc<Mutex<Vec<u8>>>,
    _drains: JoinSet<()>,
    broker: Option<Broker>,
    _lease: Lease,
    _mount_slot: Lease,
}
impl Mount {
    fn refresh(&mut self) {
        if self.broker.as_ref().is_some_and(Broker::is_finished) {
            self.entry.state = "disconnected".into();
            self.entry.error = Some("sandbox broker lease ended; unmount before retrying".into());
            return;
        }
        for process in [&mut self.sshfs, &mut self.transport] {
            match process.0.try_wait() {
                Ok(None) => {}
                result => {
                    self.entry.state = "disconnected".into();
                    let stderr = self.errors.lock().unwrap();
                    self.entry.error = Some(format!(
                        "Mount process ended ({result:?}): {}. Unmount before retrying.",
                        String::from_utf8_lossy(&stderr).trim()
                    ));
                    return;
                }
            }
        }
        match mounted(&self.entry.mountpoint) {
            Ok(Some(info))
                if info.source == self.source
                    && info.kind == "fuse.sshfs"
                    && self.mount_id.is_none_or(|id| id == info.id) =>
            {
                self.mount_id = Some(info.id);
                self.entry.state = "mounted".into();
                self.entry.error = None;
            }
            Ok(None) if self.mount_id.is_none() => {}
            result => {
                self.entry.state = "disconnected".into();
                self.entry.error =
                    Some(format!("Mount identity changed or disappeared: {result:?}"));
            }
        }
    }
}

#[derive(Default)]
pub struct Manager {
    mounts: AsyncMutex<BTreeMap<String, Mount>>,
}
impl Manager {
    pub async fn entries(&self) -> Vec<Entry> {
        let mut mounts = self.mounts.lock().await;
        mounts
            .values_mut()
            .map(|mount| {
                mount.refresh();
                mount.entry.clone()
            })
            .collect()
    }
    pub async fn mount(
        &self,
        computer: &str,
        docker: &Docker,
        request: &str,
        config: &Path,
        mountpoint: &Path,
        read_only: bool,
    ) -> Result<Entry> {
        if !cfg!(target_os = "linux") {
            bail!("workspace mounting currently requires Linux SSHFS/FUSE");
        }
        let mut mounts = self.mounts.lock().await;
        if let Some(existing) = mounts.get_mut(computer) {
            if existing.entry.request_id != request || existing.spec != docker.config {
                bail!(
                    "existing mount belongs to a different sandbox generation; unmount before mounting its replacement"
                );
            }
            existing.refresh();
            if existing.entry.mountpoint != mountpoint || existing.entry.read_only != read_only {
                bail!(
                    "computer already has a mount; unmount it before changing mountpoint or access"
                );
            }
            if existing.entry.state == "mounted" {
                return Ok(existing.entry.clone());
            }
            bail!(
                "mount is {}; unmount before retrying: {:?}",
                existing.entry.state,
                existing.entry.error
            );
        }
        let lease = shared_lease(config, request)?;
        let mount_slot = mount_slot(config, request)?;
        let mountpoint = prepare_directory(mountpoint)?;

        // Fail before starting transport if this SSHFS cannot contain host symlinks.
        let mut help = Command::new("sshfs");
        help.arg("--help");
        let output = command_output(help)
            .await
            .context("SSHFS is required on the controller")?;
        let text = [output.stdout, output.stderr].concat();
        if !output.status.success() || !String::from_utf8_lossy(&text).contains("contain_symlinks")
        {
            bail!(
                "controller requires SSHFS with contain_symlinks support; upgrade SSHFS explicitly, then retry"
            );
        }
        let broker =
            Broker::start(docker, request, "sftp", if read_only { "ro" } else { "rw" }).await?;
        let mut command = broker.command();
        let source = format!("bruh-compute-{request}");
        let (server, client) = UnixStream::pair()?;
        let mut sshfs = Command::new("sshfs");
        sshfs.args(sshfs_args(&source, WORKSPACE, &mountpoint, read_only));
        command
            .stdin(Stdio::from(OwnedFd::from(server.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(server)));
        sshfs
            .stdin(Stdio::from(OwnedFd::from(client.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(client)));
        let mut transport = Process(
            command
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .process_group(0)
                .spawn()
                .context("start sandbox SFTP transport")?,
        );
        let mut sshfs = Process(
            sshfs
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .process_group(0)
                .spawn()
                .context("start controller SSHFS")?,
        );
        let errors = Arc::new(Mutex::new(Vec::new()));
        let mut drains = JoinSet::new();
        for mut stream in [
            transport.0.stderr.take().unwrap(),
            sshfs.0.stderr.take().unwrap(),
        ] {
            let errors = errors.clone();
            drains.spawn(async move {
                let mut buf = [0; 4096];
                while let Ok(n) = stream.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut errors = errors.lock().unwrap();
                    let keep = n.min(16_384usize.saturating_sub(errors.len()));
                    errors.extend_from_slice(&buf[..keep]);
                }
            });
        }
        // No await between starting the processes and recording ownership. A
        // cancelled readiness wait leaves a discoverable, explicitly removable mount.
        mounts.insert(
            computer.into(),
            Mount {
                entry: Entry {
                    computer: computer.into(),
                    request_id: request.into(),
                    docker_context: docker.config.context.clone(),
                    mountpoint,
                    read_only,
                    state: "starting".into(),
                    error: None,
                },
                spec: docker.config.clone(),
                source,
                mount_id: None,
                sshfs,
                transport,
                errors,
                _drains: drains,
                broker: Some(broker),
                _lease: lease,
                _mount_slot: mount_slot,
            },
        );
        let mount = mounts.get_mut(computer).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            mount.refresh();
            if mount.entry.state == "mounted" {
                return Ok(mount.entry.clone());
            }
            if mount.entry.state == "disconnected" {
                bail!(
                    "mount failed: {}",
                    mount.entry.error.as_deref().unwrap_or("transport closed")
                );
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "mount readiness timed out; record retained, use list/unmount before retrying"
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    pub async fn unmount(&self, computer: &str) -> Result<()> {
        let mut mounts = self.mounts.lock().await;
        let Some(mount) = mounts.get_mut(computer) else {
            bail!(
                "no mount owned by this session for {computer}; inspect other sessions or use fusermount3 -u for a stale mount"
            );
        };
        mount.refresh();
        if mount.mount_id.is_none() && mounted(&mount.entry.mountpoint)?.is_none() {
            // Stop a pending mount before checking mountinfo again, so it cannot
            // appear after we release its lease. Ordinary mounted/busy sessions
            // are never killed before the non-lazy unmount succeeds.
            if let Some(pid) = mount.sshfs.0.id() {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let _ = mount.sshfs.0.start_kill();
            tokio::time::timeout(Duration::from_secs(5), mount.sshfs.0.wait())
                .await
                .context("SSHFS startup cancellation did not settle; record retained")??;
        }
        if let Some(info) = mounted(&mount.entry.mountpoint)? {
            if info.source != mount.source
                || info.kind != "fuse.sshfs"
                || mount.mount_id.is_some_and(|id| id != info.id)
            {
                bail!(
                    "refusing to unmount a different filesystem at {}",
                    mount.entry.mountpoint.display()
                );
            }
            let mut command = Command::new("fusermount3");
            command.arg("-u").arg("--").arg(&mount.entry.mountpoint);
            let output = command_output(command)
                .await
                .context("unmount requires fusermount3 on the controller")?;
            if !output.status.success() {
                bail!(
                    "unmount failed; mount retained (close open files/cwds and retry): {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            if mounted(&mount.entry.mountpoint)?.is_some() {
                bail!("mount is still present; record and processes retained");
            }
        }
        if let Some(broker) = mounts.get_mut(computer).unwrap().broker.take() {
            broker.close().await;
        }
        mounts.remove(computer); // Drop kills/reaps transport and releases lease.
        Ok(())
    }
    pub async fn close(&self) -> Vec<String> {
        let names: Vec<_> = self.mounts.lock().await.keys().cloned().collect();
        let mut errors = Vec::new();
        for name in names {
            if let Err(error) = self.unmount(&name).await {
                errors.push(format!("{name}: {error:#}"));
            }
        }
        // On exit failed/busy mounts become disconnected rather than lazily
        // exposing the underlying local directory to existing users.
        let mut mounts = self.mounts.lock().await;
        for mount in mounts.values_mut() {
            if let Some(broker) = mount.broker.take() {
                broker.close().await;
            }
        }
        mounts.clear();
        errors
    }
}

/// An owned access lock. Forked children may briefly inherit the descriptor
/// before exec closes it; they do not own the lease and must not extend it.
#[derive(Debug)]
pub struct Lease(File);
impl Drop for Lease {
    fn drop(&mut self) {
        // Closing alone only unlocks when the last inherited descriptor closes.
        // Explicit unlock ends this owner's lease, not separately opened leases
        // held by other mounts/forwards. The file cannot be cloned through Lease.
        let _ = self.0.unlock();
    }
}

/// Exclusive deletion guard; mounts and forwards instead hold shared leases.
///
/// Every provider's mounts and forwards on a saved computer hold these same
/// lock files (`<config>.access-<request>.lock`), so one deletion lease
/// excludes them all.
pub fn lease(config: &Path, request: &str) -> Result<Lease> {
    lock(config, request, "access", false)
}
/// A mount's or forward's shared access lease.
pub fn shared_lease(config: &Path, request: &str) -> Result<Lease> {
    lock(config, request, "access", true)
}
/// The exclusive slot of a computer's one mount.
pub fn mount_slot(config: &Path, request: &str) -> Result<Lease> {
    lock(config, request, "mount-slot", false)
}
fn lock(config: &Path, request: &str, kind: &str, shared: bool) -> Result<Lease> {
    if request.is_empty()
        || request.len() > 64
        || !request
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        bail!("invalid sandbox access identity");
    }
    let mut path = config.as_os_str().to_owned();
    path.push(format!(".{kind}-{request}.lock"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if shared { file.try_lock_shared() } else { file.try_lock() }
        .context("sandbox has an active mount/port-forward or lifecycle lease; unmount/unforward before deletion, or wait for the other operation")?;
    Ok(Lease(file))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn access_leases_allow_mount_plus_forwards_but_exclude_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let mount = shared_lease(&config, "instance").unwrap();
        let forward = shared_lease(&config, "instance").unwrap();
        assert!(lease(&config, "instance").is_err());
        let slot = lock(&config, "instance", "mount-slot", false).unwrap();
        assert!(lock(&config, "instance", "mount-slot", false).is_err());
        drop(slot);
        drop(mount);
        drop(forward);
        let deleting = lease(&config, "instance").unwrap();
        assert!(shared_lease(&config, "instance").is_err());
        drop(deleting);
        assert!(shared_lease(&config, "instance").is_ok());
        assert!(lease(&config, "../escape").is_err());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_leases_releases_locks_while_a_fork_child_holds_the_fds() {
        use std::{
            io::{Read, Write},
            os::fd::AsRawFd,
        };

        // Isolate the fork from parallel fixture writers: retaining their open
        // executable files would itself manufacture unrelated ETXTBSY failures.
        const HELPER: &str = "BRUH_TEST_FORK_LEASE_BARRIER";
        if std::env::var_os(HELPER).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "mount::tests::dropping_leases_releases_locks_while_a_fork_child_holds_the_fds",
                    "--test-threads=1",
                ])
                .env(HELPER, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        // A child held before exec retains CLOEXEC descriptors and their flock
        // open-file descriptions. Keep it alive until every lock is checked.
        struct ChildBarrier {
            stream: Option<UnixStream>,
            pid: libc::pid_t,
        }
        impl Drop for ChildBarrier {
            fn drop(&mut self) {
                drop(self.stream.take());
                unsafe {
                    libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.yaml");
        let mount = shared_lease(&config, "instance").unwrap();
        let forward = shared_lease(&config, "instance").unwrap();
        let slot = lock(&config, "instance", "mount-slot", false).unwrap();
        let deleting = lease(&config, "other").unwrap();
        let (parent, child) = UnixStream::pair().unwrap();
        let parent_fd = parent.as_raw_fd();
        let child_fd = child.as_raw_fd();
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // Only async-signal-safe calls after fork in the multithreaded test
            // process. Never run Rust destructors for inherited lease owners.
            unsafe {
                libc::close(parent_fd);
                let byte = 1u8;
                libc::write(child_fd, (&byte as *const u8).cast(), 1);
                let mut release = 0u8;
                libc::read(child_fd, (&mut release as *mut u8).cast(), 1);
                libc::_exit(0);
            }
        }
        drop(child);
        let mut child = ChildBarrier {
            stream: Some(parent),
            pid,
        };
        child.stream.as_mut().unwrap().read_exact(&mut [0]).unwrap();
        drop(mount);
        assert!(
            lease(&config, "instance").is_err(),
            "forward still owns its lease"
        );
        drop(forward);
        let released_access = lease(&config, "instance");
        drop(slot);
        let released_slot = lock(&config, "instance", "mount-slot", false);
        drop(deleting);
        let released_deletion = shared_lease(&config, "other");
        child.stream.as_mut().unwrap().write_all(&[1]).unwrap();
        drop(child);
        assert!(
            released_access.is_ok(),
            "inherited fd retained access lock: {released_access:?}"
        );
        assert!(
            released_slot.is_ok(),
            "inherited fd retained slot lock: {released_slot:?}"
        );
        assert!(
            released_deletion.is_ok(),
            "inherited fd retained deletion lock: {released_deletion:?}"
        );
    }
    // Workspace mounts (SSHFS/FUSE, /proc/self/mountinfo) are Linux-only.
    #[cfg(target_os = "linux")]
    #[test]
    fn safe_mountpoint_and_options() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mount");
        assert_eq!(prepare_directory(&path).unwrap(), path);
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
        std::fs::write(path.join("keep"), "data").unwrap();
        assert!(prepare_directory(&path).is_err());
        assert_eq!(std::fs::read(path.join("keep")).unwrap(), b"data");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(prepare_directory(&link).is_err());
        assert!(prepare_directory(Path::new("relative")).is_err());
        let args = sshfs_args("bruh-compute-instance", WORKSPACE, &path, true);
        assert_eq!(args[3], "sandbox:/workspace");
        let options = args[2].to_str().unwrap();
        for required in [
            "passive",
            "contain_symlinks",
            "nodev",
            "nosuid",
            "noexec",
            "ro",
        ] {
            assert!(options.split(',').any(|s| s == required));
        }
        for forbidden in [
            "allow_other",
            "auto_unmount",
            "reconnect",
            "follow_symlinks",
        ] {
            assert!(!options.contains(forbidden));
        }
    }
}
