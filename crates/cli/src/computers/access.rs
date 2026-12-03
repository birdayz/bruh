//! Session-owned controller access to managed sandboxes: loopback port forwards
//! and SSHFS mounts. Docker sandboxes use the Docker provider's managers;
//! `sandbox_host` sandboxes go through the host's `GuestService` proxy
//! (RFC 0026): one `Connect` per accepted connection, and `sshfs -o passive`
//! bridged to an `Exec` of the image's `sftp-server`. Both kinds hold the same
//! shared access lease, so `delete` (which takes it exclusively) is refused
//! while any of them is open. GCE mounts and forwards run over the VM's sshd
//! (`bruh_compute_gce::access`) under the same leases.
use anyhow::{Context, Result, bail};
use bruh_compute_sandbox::SandboxHost;
use bruh_sandbox_api::mount::{mounted, prepare_directory};
use bruh_sandbox_api::{client::Transport, service::GuestServiceClient};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    sync::{Mutex as AsyncMutex, Semaphore, oneshot},
    task::{JoinHandle, JoinSet},
};

/// Concurrent connections per forward, as for Docker.
const CONNECTIONS: usize = 32;
/// The directory a mount shows.
const WORKSPACE: &str = "/workspace";

/// Port forwards of every provider kind owned by this session.
#[derive(Default)]
pub struct Ports {
    pub docker: bruh_compute_docker::ports::Manager,
    pub sandbox: SandboxPorts,
    pub gce: bruh_compute_gce::access::Forwards,
}
impl Ports {
    pub async fn entries(&self) -> Vec<Value> {
        let mut entries = to_values(self.docker.entries().await);
        entries.extend(to_values(self.sandbox.entries().await));
        entries.extend(to_values(self.gce.entries().await));
        entries
    }
    pub async fn unforward(&self, computer: &str, local_port: u16) -> Result<()> {
        if self.sandbox.owns(computer, local_port).await {
            return self.sandbox.unforward(computer, local_port).await;
        }
        if self.gce.owns(computer, local_port).await {
            return self.gce.unforward(computer, local_port).await;
        }
        self.docker.unforward(computer, local_port).await
    }
    pub async fn close(&self) {
        self.sandbox.close().await;
        self.gce.close().await;
        self.docker.close().await;
    }
}

/// Mounts of every provider kind owned by this session.
#[derive(Default)]
pub struct Mounts {
    pub docker: bruh_compute_docker::mount::Manager,
    pub sandbox: SandboxMounts,
    pub gce: bruh_compute_gce::access::Mounts,
}
impl Mounts {
    pub async fn entries(&self) -> Vec<Value> {
        let mut entries = to_values(self.docker.entries().await);
        entries.extend(to_values(self.sandbox.entries().await));
        entries.extend(to_values(self.gce.entries().await));
        entries
    }
    pub async fn unmount(&self, computer: &str) -> Result<()> {
        if self.sandbox.owns(computer).await {
            return self.sandbox.unmount(computer).await;
        }
        if self.gce.owns(computer).await {
            return self.gce.unmount(computer).await;
        }
        self.docker.unmount(computer).await
    }
    pub async fn close(&self) -> Vec<String> {
        let mut errors = self.sandbox.close().await;
        errors.extend(self.gce.close().await);
        errors.extend(self.docker.close().await);
        errors
    }
}
fn to_values<T: Serialize>(entries: Vec<T>) -> Vec<Value> {
    entries
        .into_iter()
        .filter_map(|entry| serde_json::to_value(entry).ok())
        .collect()
}

// The access lease the Docker provider's mounts and forwards also hold: the
// same lock file, so deletion's exclusive lease excludes both kinds.
use bruh_compute_docker::mount::{Lease, mount_slot, shared_lease};

#[derive(Clone, Debug, Serialize)]
pub struct ForwardEntry {
    pub computer: String,
    pub request_id: String,
    pub endpoint: String,
    pub local_address: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub state: String,
    pub last_error: Option<String>,
}
struct Forward {
    entry: ForwardEntry,
    spec: bruh_compute_sandbox::Config,
    error: Arc<Mutex<Option<String>>>,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    _lease: Lease,
}
impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Loopback listeners into `sandbox_host` sandboxes.
#[derive(Default)]
pub struct SandboxPorts {
    forwards: AsyncMutex<BTreeMap<(String, u16), Forward>>,
}
impl SandboxPorts {
    pub async fn entries(&self) -> Vec<ForwardEntry> {
        self.forwards
            .lock()
            .await
            .values()
            .map(|f| {
                let mut entry = f.entry.clone();
                entry.last_error = f.error.lock().unwrap().clone();
                if f.task.is_finished() {
                    entry.state = "stopped".into();
                }
                entry
            })
            .collect()
    }
    async fn owns(&self, computer: &str, local_port: u16) -> bool {
        self.forwards
            .lock()
            .await
            .contains_key(&(computer.to_owned(), local_port))
    }
    /// Listen on the controller's loopback and carry each accepted connection
    /// to `127.0.0.1:remote_port` inside the sandbox over its own `Connect`.
    pub async fn forward(
        &self,
        computer: &str,
        host: &SandboxHost,
        request: &str,
        config: &Path,
        remote_port: u16,
        local_port: u16,
    ) -> Result<ForwardEntry> {
        if remote_port == 0 {
            bail!("remote_port must be between 1 and 65535");
        }
        let mut forwards = self.forwards.lock().await;
        for ((id, port), forward) in forwards.iter() {
            if id == computer
                && (forward.entry.request_id != request || forward.spec != host.config)
            {
                bail!(
                    "existing forwards belong to a different sandbox generation; unforward before accessing its replacement"
                );
            }
            if id == computer
                && forward.entry.remote_port == remote_port
                && (local_port == 0 || *port == local_port)
            {
                if forward.task.is_finished() {
                    bail!("forward has stopped; unforward_port before retrying");
                }
                return Ok(forward.entry.clone());
            }
        }
        let lease = shared_lease(config, request)?;
        // Fails unless the sandbox is running on the saved host.
        let guest = host.guest(request).await?;
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, local_port))
            .await
            .context("bind controller loopback port")?;
        let address = listener.local_addr()?;
        let entry = ForwardEntry {
            computer: computer.into(),
            request_id: request.into(),
            endpoint: host.config.endpoint.clone(),
            local_address: address.to_string(),
            local_port: address.port(),
            remote_port,
            state: "listening".into(),
            last_error: None,
        };
        let error = Arc::new(Mutex::new(None));
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(serve(listener, guest, remote_port, error.clone(), stopping));
        // Spawn and record are synchronous: cancellation never leaves an
        // unowned listener.
        forwards.insert(
            (computer.into(), address.port()),
            Forward {
                entry: entry.clone(),
                spec: host.config.clone(),
                error,
                stop: Some(stop),
                task,
                _lease: lease,
            },
        );
        Ok(entry)
    }
    pub async fn unforward(&self, computer: &str, local_port: u16) -> Result<()> {
        let mut forwards = self.forwards.lock().await;
        let key = (computer.to_owned(), local_port);
        let forward = forwards
            .get_mut(&key)
            .context("no port forward owned by this session for that computer/local_port")?;
        if let Some(stop) = forward.stop.take() {
            let _ = stop.send(());
        }
        let _ = (&mut forward.task).await;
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
async fn serve(
    listener: TcpListener,
    guest: GuestServiceClient<Transport>,
    remote_port: u16,
    reported: Arc<Mutex<Option<String>>>,
    mut stopping: oneshot::Receiver<()>,
) {
    let mut connections = JoinSet::new();
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        tokio::select! {
            _ = &mut stopping => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => {
                let (socket, _) = match accepted {
                    Ok(value) => value,
                    Err(error) => { *reported.lock().unwrap() = Some(error.to_string()); break; }
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    *reported.lock().unwrap() =
                        Some(format!("connection limit reached ({CONNECTIONS}); new connection rejected"));
                    continue;
                };
                let guest = guest.clone();
                let reported = reported.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    if let Err(error) =
                        bruh_sandbox_api::forward::forward(&guest, socket, "", remote_port).await
                    {
                        *reported.lock().unwrap() = Some(format!("{error:#}"));
                    }
                });
            }
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

#[derive(Clone, Debug, Serialize)]
pub struct MountEntry {
    pub computer: String,
    pub request_id: String,
    pub endpoint: String,
    pub mountpoint: PathBuf,
    pub read_only: bool,
    pub state: String,
    pub error: Option<String>,
}
struct Mount {
    entry: MountEntry,
    spec: bruh_compute_sandbox::Config,
    source: String,
    mount_id: Option<u64>,
    /// The bridge: sshfs's child and the `Exec` of sftp-server. `None` once its
    /// outcome has been taken.
    task: Option<JoinHandle<Result<()>>>,
    _lease: Lease,
    _slot: Lease,
}
impl Drop for Mount {
    fn drop(&mut self) {
        // Ends the Exec and drops sshfs's child (killed on drop).
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}
impl Mount {
    fn finished(&self) -> bool {
        self.task.as_ref().is_none_or(JoinHandle::is_finished)
    }
    /// The bridge's failure, once it has ended; taken at most once.
    async fn failure(&mut self) -> Option<String> {
        if !self.finished() {
            return None;
        }
        let reason = match self.task.take()?.await {
            Ok(Err(error)) => format!("{error:#}"),
            Ok(Ok(())) => "sshfs exited before mounting".into(),
            Err(error) => error.to_string(),
        };
        self.entry.error = Some(reason.clone());
        Some(reason)
    }
    /// Stop the bridge and wait until it is gone: sshfs is killed, so no mount
    /// can appear after this returns.
    async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
    fn refresh(&mut self) {
        if self.finished() {
            if self.entry.state != "disconnected" {
                self.entry.state = "disconnected".into();
                self.entry.error =
                    Some("SFTP transport or sshfs ended; unmount before retrying".into());
            }
            return;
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
    }
}

/// SSHFS views of `sandbox_host` workspaces. A mount survives tool disconnect
/// and ends with `unmount`, its transport, or the session.
#[derive(Default)]
pub struct SandboxMounts {
    mounts: AsyncMutex<BTreeMap<String, Mount>>,
}
impl SandboxMounts {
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
    async fn owns(&self, computer: &str) -> bool {
        self.mounts.lock().await.contains_key(computer)
    }
    pub async fn mount(
        &self,
        computer: &str,
        host: &SandboxHost,
        request: &str,
        config: &Path,
        mountpoint: &Path,
        read_only: bool,
    ) -> Result<MountEntry> {
        if !cfg!(target_os = "linux") {
            bail!("workspace mounting currently requires Linux SSHFS/FUSE");
        }
        let mut mounts = self.mounts.lock().await;
        if let Some(existing) = mounts.get_mut(computer) {
            if existing.entry.request_id != request || existing.spec != host.config {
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
        let slot = mount_slot(config, request)?;
        let mountpoint = prepare_directory(mountpoint)?;
        // Fail before starting a transport if this SSHFS cannot contain the
        // sandbox's symlinks.
        let help = tokio::process::Command::new("sshfs")
            .arg("--help")
            .stdin(std::process::Stdio::null())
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
        let guest = host.guest(request).await?;
        let source = source(request);
        let child = sshfs_command(&source, &mountpoint, read_only)
            .spawn()
            .context("start controller SSHFS")?;
        let task = tokio::spawn(async move {
            // Bounded as they arrive: the sandbox controls this stderr.
            let mut diagnostics = Capped::default();
            let result =
                bruh_sandbox_api::mount::run(&guest, child, WORKSPACE, read_only, &mut diagnostics)
                    .await;
            let text = String::from_utf8_lossy(&diagnostics.bytes)
                .trim()
                .to_owned();
            match result {
                Err(error) if !text.is_empty() => Err(error.context(text)),
                other => other,
            }
        });
        // No await between starting and recording ownership: a cancelled
        // readiness wait leaves a discoverable, removable mount.
        mounts.insert(
            computer.into(),
            Mount {
                entry: MountEntry {
                    computer: computer.into(),
                    request_id: request.into(),
                    endpoint: host.config.endpoint.clone(),
                    mountpoint,
                    read_only,
                    state: "starting".into(),
                    error: None,
                },
                spec: host.config.clone(),
                source,
                mount_id: None,
                task: Some(task),
                _lease: lease,
                _slot: slot,
            },
        );
        let mount = mounts.get_mut(computer).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            mount.refresh();
            if mount.entry.state == "mounted" {
                return Ok(mount.entry.clone());
            }
            if let Some(reason) = mount.failure().await {
                bail!("mount failed: {reason}; record retained, unmount before retrying");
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
            bail!("no mount owned by this session for {computer}");
        };
        mount.refresh();
        // Nothing mounted yet: stop sshfs first, so a mount cannot appear
        // after the leases are released, then look again.
        if mount.mount_id.is_none() && mounted(&mount.entry.mountpoint)?.is_none() {
            mount.stop().await;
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
        // sshfs exits once unmounted; the bridge then ends. Bounded, then forced.
        if let Some(task) = mount.task.as_mut()
            && tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .is_ok()
        {
            // Its outcome was taken; a JoinHandle cannot be awaited twice.
            mount.task = None;
        }
        mount.stop().await;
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

/// Keeps the first [`Capped::LIMIT`] bytes written and discards the rest.
#[derive(Default)]
struct Capped {
    bytes: Vec<u8>,
}
impl Capped {
    const LIMIT: usize = 16 * 1024;
}
impl tokio::io::AsyncWrite for Capped {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let keep = buf.len().min(Self::LIMIT - self.bytes.len());
        self.bytes.extend_from_slice(&buf[..keep]);
        std::task::Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// The `fsname` a mount shows in mountinfo; it identifies our own mounts.
fn source(request: &str) -> String {
    bruh_sandbox_api::mount::fsname(&format!("bruh-sandbox-{request}"))
}
/// `sshfs -o passive` on the controller with the shared hardened options
/// (contained symlinks, nodev/nosuid/noexec, no caching, controller-owned files).
fn sshfs_command(source: &str, mountpoint: &Path, read_only: bool) -> tokio::process::Command {
    bruh_sandbox_api::mount::sshfs_command(source, WORKSPACE, mountpoint, read_only)
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
