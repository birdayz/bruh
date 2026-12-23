//! Session-owned workspace mounts and loopback port forwards over the VM's own
//! sshd, with the options and pinned host keys of `connect`: SSHFS in
//! passive mode on an `ssh` child running the image's SFTP server, and an
//! `ssh -N -L` child per forward.
use crate::{Config, Gce};
use anyhow::{Context, Result, bail};
use bruh_sandbox_api::mount::{fsname, mounted, prepare_directory, sftp_server, sshfs_args};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::Mutex as AsyncMutex,
    task::JoinSet,
};

/// The directory a mount shows.
pub const WORKSPACE: &str = "/workspace";
/// How long a mount or forward may take to come up, SSH handshake (and IAP tunnel) included.
const READY: Duration = Duration::from_secs(60);
const STDERR: usize = 16 * 1024;

/// Whatever keeps a mount or forward's leases; dropped with its record.
pub type Guard = Box<dyn Send + Sync>;

/// A pinned SSH endpoint of one RUNNING VM.
pub(crate) struct Ssh {
    pub(crate) options: Vec<String>,
    pub(crate) target: String,
    pub(crate) host: String,
    pub(crate) token: Option<Arc<Mutex<String>>>,
}
impl Ssh {
    /// `ssh -T <options> <extra> <target> <remote>`.
    pub(crate) fn args(&self, extra: &[&str], remote: &[&str]) -> Vec<String> {
        let mut args = vec!["-T".to_string()];
        args.extend(self.options.iter().cloned());
        args.extend(extra.iter().map(|s| s.to_string()));
        args.push(self.target.clone());
        args.extend(remote.iter().map(|s| s.to_string()));
        args
    }
    /// `program` (with its leading arguments) and `args`, the IAP tunnel's token in its environment.
    pub(crate) fn command(&self, program: &[OsString], args: &[String]) -> Command {
        let mut command = Command::new(&program[0]);
        command.args(&program[1..]).args(args).stdin(Stdio::null());
        if let Some(token) = &self.token {
            command.env("CLOUDSDK_AUTH_ACCESS_TOKEN", &*token.lock().unwrap());
        }
        command
    }
}

fn sftp_args(ssh: &Ssh, remote_path: &str, read_only: bool) -> Vec<String> {
    ssh.args(&[], &[&sftp_server(remote_path, read_only).shell])
}

fn forward_args(ssh: &Ssh, local_port: u16, remote_port: u16) -> Vec<String> {
    // sshd tries every address of "localhost", so a service on ::1 only is reached too.
    let spec = format!("127.0.0.1:{local_port}:localhost:{remote_port}");
    ssh.args(&["-N", "-o", "ExitOnForwardFailure=yes", "-L", &spec], &[])
}

/// The `fsname` of a mount; it identifies our own in mountinfo.
fn source(request: &str) -> String {
    fsname(&format!("bruh-gce-{request}"))
}

/// An owned child and its process group (the IAP ProxyCommand included).
struct Process(Child);
impl Process {
    fn spawn(command: &mut Command, what: &str) -> Result<Self> {
        Ok(Self(
            command
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .process_group(0)
                .spawn()
                .with_context(|| format!("start {what}"))?,
        ))
    }
    fn kill(&mut self) {
        if let Some(pid) = self.0.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.0.start_kill();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Keeps the last [`STDERR`] bytes of a child's diagnostics; the VM controls them.
fn drain(
    drains: &mut JoinSet<()>,
    mut stream: impl AsyncRead + Unpin + Send + 'static,
    kept: Arc<Mutex<Vec<u8>>>,
) {
    drains.spawn(async move {
        let mut buf = [0; 4096];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut kept = kept.lock().unwrap();
            kept.extend_from_slice(&buf[..n]);
            let excess = kept.len().saturating_sub(STDERR);
            kept.drain(..excess);
        }
    });
}
fn text(bytes: &Mutex<Vec<u8>>) -> String {
    String::from_utf8_lossy(&bytes.lock().unwrap())
        .trim()
        .to_owned()
}

#[derive(Clone, Debug, Serialize)]
pub struct MountEntry {
    pub computer: String,
    pub request_id: String,
    pub instance: String,
    pub mountpoint: PathBuf,
    pub read_only: bool,
    pub state: String,
    pub error: Option<String>,
}
struct Mount {
    entry: MountEntry,
    spec: Config,
    source: String,
    mount_id: Option<u64>,
    sshfs: Process,
    transport: Process,
    errors: Arc<Mutex<Vec<u8>>>,
    _drains: JoinSet<()>,
    _guard: Guard,
}
impl Mount {
    /// Look again; `true` when a process has ended (as opposed to the mount
    /// changing under live processes), whose stderr may still be in the pipe.
    fn refresh(&mut self) -> bool {
        for process in [&mut self.sshfs, &mut self.transport] {
            match process.0.try_wait() {
                Ok(None) => {}
                result => {
                    self.entry.state = "disconnected".into();
                    self.entry.error = Some(format!(
                        "mount process ended ({result:?}): {}. Unmount before retrying.",
                        text(&self.errors)
                    ));
                    return true;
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
                    Some(format!("mount identity changed or disappeared: {result:?}"));
            }
        }
        false
    }
}

/// SSHFS views of GCE workspaces. A mount survives tool disconnect and ends
/// with `unmount`, its SSH connection, or the session.
pub struct Mounts {
    mounts: AsyncMutex<BTreeMap<String, Mount>>,
    ssh: Vec<OsString>,
    sshfs: Vec<OsString>,
}
impl Default for Mounts {
    fn default() -> Self {
        Self {
            mounts: Default::default(),
            ssh: vec!["ssh".into()],
            sshfs: vec!["sshfs".into()],
        }
    }
}
impl Mounts {
    pub async fn entries(&self) -> Vec<MountEntry> {
        let mut mounts = self.mounts.lock().await;
        mounts
            .values_mut()
            .map(|mount| {
                mount.refresh();
                mount.entry.clone()
            })
            .collect()
    }
    pub async fn owns(&self, computer: &str) -> bool {
        self.mounts.lock().await.contains_key(computer)
    }
    /// Mount the VM's `/workspace` at `mountpoint`. `leases` is taken only
    /// when a new mount starts, after the idempotent-repeat check.
    pub async fn mount(
        &self,
        computer: &str,
        gce: &Gce,
        request: &str,
        mountpoint: &Path,
        read_only: bool,
        leases: impl FnOnce() -> Result<Guard>,
    ) -> Result<MountEntry> {
        if !cfg!(target_os = "linux") {
            bail!("workspace mounting currently requires Linux SSHFS/FUSE");
        }
        let mut mounts = self.mounts.lock().await;
        if let Some(existing) = mounts.get_mut(computer) {
            if existing.entry.request_id != request || existing.spec != gce.config {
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
        let guard = leases()?;
        let instance = gce.instance_name(request)?;
        let mountpoint = prepare_directory(mountpoint)?;
        let help = Command::new(&self.sshfs[0])
            .args(&self.sshfs[1..])
            .arg("--help")
            .stdin(Stdio::null())
            .output()
            .await
            .context("SSHFS is required on the controller")?;
        if !String::from_utf8_lossy(&[help.stdout, help.stderr].concat())
            .contains("contain_symlinks")
        {
            bail!(
                "controller requires SSHFS with contain_symlinks support; upgrade SSHFS explicitly, then retry"
            );
        }
        let ssh = gce
            .ssh(request, tokio::time::Instant::now() + gce.ready())
            .await?;
        let source = source(request);
        let (server, client) = UnixStream::pair()?;
        let mut transport = ssh.command(&self.ssh, &sftp_args(&ssh, WORKSPACE, read_only));
        transport
            .stdin(Stdio::from(OwnedFd::from(server.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(server)));
        let mut sshfs = Command::new(&self.sshfs[0]);
        sshfs
            .args(&self.sshfs[1..])
            .args(sshfs_args(&source, WORKSPACE, &mountpoint, read_only))
            .stdin(Stdio::from(OwnedFd::from(client.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(client)));
        let mut transport = Process::spawn(&mut transport, "the SFTP connection over SSH")?;
        let mut sshfs = Process::spawn(&mut sshfs, "controller SSHFS")?;
        let errors = Arc::new(Mutex::new(Vec::new()));
        let mut drains = JoinSet::new();
        drain(
            &mut drains,
            transport.0.stderr.take().unwrap(),
            errors.clone(),
        );
        drain(&mut drains, sshfs.0.stderr.take().unwrap(), errors.clone());
        // No await between starting the processes and recording ownership: a
        // cancelled readiness wait leaves a discoverable, removable mount.
        mounts.insert(
            computer.into(),
            Mount {
                entry: MountEntry {
                    computer: computer.into(),
                    request_id: request.into(),
                    instance,
                    mountpoint,
                    read_only,
                    state: "starting".into(),
                    error: None,
                },
                spec: gce.config.clone(),
                source,
                mount_id: None,
                sshfs,
                transport,
                errors,
                _drains: drains,
                _guard: guard,
            },
        );
        let mount = mounts.get_mut(computer).unwrap();
        let deadline = tokio::time::Instant::now() + READY;
        loop {
            let ended = mount.refresh();
            match mount.entry.state.as_str() {
                "mounted" => return Ok(mount.entry.clone()),
                "disconnected" => {
                    // A process ended, but its stderr may still be in the pipe
                    // (as with a forward's ssh). The ended process's drain is
                    // the one that reaches end-of-file first; wait for it,
                    // bounded, since a child of it could hold the pipe open.
                    // A changed mount under live processes has nothing to wait
                    // for, and this holds the mounts lock.
                    if ended {
                        let _ =
                            tokio::time::timeout(Duration::from_secs(2), mount._drains.join_next())
                                .await;
                        mount.refresh();
                    }
                    bail!(
                        "mount failed: {}; record retained, unmount before retrying",
                        mount.entry.error.as_deref().unwrap_or("transport closed")
                    )
                }
                _ if tokio::time::Instant::now() >= deadline => {
                    bail!(
                        "mount readiness timed out; record retained, use list/unmount before retrying"
                    )
                }
                _ => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    }
    pub async fn unmount(&self, computer: &str) -> Result<()> {
        let mut mounts = self.mounts.lock().await;
        let Some(mount) = mounts.get_mut(computer) else {
            bail!("no mount owned by this session for {computer}");
        };
        mount.refresh();
        // Nothing mounted yet: stop sshfs first, so a mount cannot appear after
        // the leases are released, then look again.
        if mount.mount_id.is_none() && mounted(&mount.entry.mountpoint)?.is_none() {
            mount.sshfs.kill();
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
            bruh_sandbox_api::mount::unmount(&mount.entry.mountpoint)
                .await
                .context("unmount failed; mount retained (close open files/cwds and retry)")?;
            if mounted(&mount.entry.mountpoint)?.is_some() {
                bail!("mount is still present; record and transport retained");
            }
        }
        mounts.remove(computer);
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
        // Busy mounts become disconnected (their transport ends) rather than
        // lazily exposing the local directory underneath.
        self.mounts.lock().await.clear();
        errors
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ForwardEntry {
    pub computer: String,
    pub request_id: String,
    pub instance: String,
    pub local_address: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub state: String,
    pub last_error: Option<String>,
}
struct Forward {
    entry: ForwardEntry,
    spec: Config,
    process: Process,
    errors: Arc<Mutex<Vec<u8>>>,
    _drains: JoinSet<()>,
    _guard: Guard,
}
impl Forward {
    fn exited(&mut self) -> bool {
        !matches!(self.process.0.try_wait(), Ok(None))
    }
    fn entry(&mut self) -> ForwardEntry {
        let mut entry = self.entry.clone();
        if self.exited() {
            entry.state = "stopped".into();
        }
        entry.last_error = Some(text(&self.errors)).filter(|s| !s.is_empty());
        entry
    }
}

/// Controller-loopback listeners into GCE VMs, one `ssh -L` child each.
pub struct Forwards {
    forwards: AsyncMutex<BTreeMap<(String, u16), Forward>>,
    ssh: Vec<OsString>,
}
impl Default for Forwards {
    fn default() -> Self {
        Self {
            forwards: Default::default(),
            ssh: vec!["ssh".into()],
        }
    }
}
impl Forwards {
    pub async fn entries(&self) -> Vec<ForwardEntry> {
        self.forwards
            .lock()
            .await
            .values_mut()
            .map(Forward::entry)
            .collect()
    }
    pub async fn owns(&self, computer: &str, local_port: u16) -> bool {
        self.forwards
            .lock()
            .await
            .contains_key(&(computer.to_owned(), local_port))
    }
    /// Listen on controller `127.0.0.1:local_port` (0: a free port) and carry
    /// each connection to `localhost:remote_port` (`::1` or `127.0.0.1`) in the VM. Returns once listening.
    pub async fn forward(
        &self,
        computer: &str,
        gce: &Gce,
        request: &str,
        remote_port: u16,
        local_port: u16,
        leases: impl FnOnce() -> Result<Guard>,
    ) -> Result<ForwardEntry> {
        if remote_port == 0 {
            bail!("remote_port must be between 1 and 65535");
        }
        let mut forwards = self.forwards.lock().await;
        for ((id, port), forward) in forwards.iter_mut() {
            if id != computer {
                continue;
            }
            if forward.entry.request_id != request || forward.spec != gce.config {
                bail!(
                    "existing forwards belong to a different sandbox generation; unforward before accessing its replacement"
                );
            }
            if forward.entry.remote_port == remote_port && (local_port == 0 || *port == local_port)
            {
                if forward.exited() {
                    bail!("forward has stopped; unforward_port before retrying");
                }
                return Ok(forward.entry());
            }
        }
        let guard = leases()?;
        let instance = gce.instance_name(request)?;
        let ssh = gce
            .ssh(request, tokio::time::Instant::now() + gce.ready())
            .await?;
        // ssh binds the port itself; this checks it is free, or picks one.
        let port = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, local_port))
            .and_then(|probe| probe.local_addr())
            .context("bind controller loopback port")?
            .port();
        let mut process = Process::spawn(
            &mut ssh.command(&self.ssh, &forward_args(&ssh, port, remote_port)),
            "the SSH port forward",
        )?;
        let errors = Arc::new(Mutex::new(Vec::new()));
        let mut drains = JoinSet::new();
        drain(
            &mut drains,
            process.0.stderr.take().unwrap(),
            errors.clone(),
        );
        let key = (computer.to_owned(), port);
        forwards.insert(
            key.clone(),
            Forward {
                entry: ForwardEntry {
                    computer: computer.into(),
                    request_id: request.into(),
                    instance,
                    local_address: format!("127.0.0.1:{port}"),
                    local_port: port,
                    remote_port,
                    state: "starting".into(),
                    last_error: None,
                },
                spec: gce.config.clone(),
                process,
                errors,
                _drains: drains,
                _guard: guard,
            },
        );
        let deadline = tokio::time::Instant::now() + READY;
        loop {
            let forward = forwards.get_mut(&key).unwrap();
            if forward.exited() {
                // ssh is gone, but its stderr may still be in the pipe: read it
                // to the end (bounded, a child of ssh could hold it open).
                let mut forward = forwards.remove(&key).unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    while forward._drains.join_next().await.is_some() {}
                })
                .await;
                let reason = text(&forward.errors);
                drop(forward);
                bail!(
                    "port forward failed: {}",
                    if reason.is_empty() {
                        "ssh exited"
                    } else {
                        &reason
                    }
                );
            }
            if listening(port) {
                forward.entry.state = "listening".into();
                return Ok(forward.entry());
            }
            if tokio::time::Instant::now() >= deadline {
                forwards.remove(&key);
                bail!(
                    "port forward did not start listening within {} s",
                    READY.as_secs()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    pub async fn unforward(&self, computer: &str, local_port: u16) -> Result<()> {
        let mut forwards = self.forwards.lock().await;
        let key = (computer.to_owned(), local_port);
        let forward = forwards
            .get_mut(&key)
            .context("no port forward owned by this session for that computer/local_port")?;
        forward.process.kill();
        // Keep the record if this wait is cancelled; a retry finishes cleanup.
        let _ = tokio::time::timeout(Duration::from_secs(5), forward.process.0.wait()).await;
        forwards.remove(&key);
        Ok(())
    }
    pub async fn close(&self) {
        let keys: Vec<_> = self.forwards.lock().await.keys().cloned().collect();
        for (computer, port) in keys {
            let _ = self.unforward(&computer, port).await;
        }
    }
}

/// A TCP listener on controller `127.0.0.1:port`, found without connecting to it
/// (a probe connection would reach the VM's service).
fn listening(port: u16) -> bool {
    let local = [
        format!("0100007F:{port:04X}"),
        format!("7F000001:{port:04X}"),
    ];
    match std::fs::read_to_string("/proc/net/tcp") {
        Ok(table) => table.lines().skip(1).any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields
                .get(1)
                .is_some_and(|address| local.iter().any(|l| l == address))
                && fields.get(3) == Some(&"0A")
        }),
        Err(_) => std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).is_ok(),
    }
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
