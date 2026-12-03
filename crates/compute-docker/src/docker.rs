use crate::{DockerConfig, Filesystem, Instance, Provider};
use anyhow::{Context, Result, bail};
use bruh_compute::client::{GuestComputer, bridge_with_keepalive};
use bruh_core::computer::Computer;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    path::Path,
    process::{Output, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::process::{Child, Command};

pub(crate) const OWNER: &str = "dev.bruh.compute.owner";
pub(crate) const REQUEST: &str = "dev.bruh.compute.request";
const SPEC: &str = "dev.bruh.compute.spec";
pub(crate) const FILESYSTEM: &str = "dev.bruh.compute.filesystem";
pub(crate) const WORKSPACE: &str = "/workspace";
/// The guest daemon in the sandbox image.
const GUEST: &str = "/usr/local/bin/bruh-sandbox-guestd";
/// How long a lifecycle command may run ([`command_output`]). A snapshot's
/// `container commit --pause=true` is one, so the controller holds a running
/// sandbox paused for at most this long.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
/// The guest bridge's keepalive timeout: a paused container answers no pings,
/// so it outlasts the longest commit pause, and a call in flight during a
/// snapshot stalls through it instead of failing. A silent bridge for another
/// reason (a lost remote Docker context) is found after the same time.
const BRIDGE_KEEPALIVE_TIMEOUT: Duration =
    COMMAND_TIMEOUT.saturating_add(bruh_sandbox_api::client::KEEPALIVE_TIMEOUT);

#[derive(Clone)]
pub struct Docker {
    pub name: String,
    pub config: DockerConfig,
    cli: std::path::PathBuf,
    /// How long `connect` waits for the guest to answer.
    ready: Duration,
}
impl DockerConfig {
    pub fn validate(&self) -> Result<()> {
        self.validate_runtime()?;
        if self.context.is_empty()
            || self.context.starts_with('-')
            || self.context.chars().any(char::is_control)
        {
            bail!("Docker requires an explicit context");
        }
        if self.image.is_empty()
            || self.image.starts_with('-')
            || self.image.chars().any(char::is_whitespace)
        {
            bail!("invalid Docker image");
        }
        if let Some(snapshot) = &self.snapshot {
            crate::snapshots::validate_id(snapshot)?;
            if self.filesystem != Filesystem::Image || self.image != *snapshot {
                bail!(
                    "Docker snapshot origin requires image-backed storage pinned to that image ID"
                );
            }
        }
        if self.cpu_millis == Some(0) || self.memory_bytes == Some(0) || self.pids_limit == 0 {
            bail!("Docker resource limits must be positive");
        }
        match &self.filesystem {
            Filesystem::Bind { source }
                if !Path::new(source).is_absolute() || source.contains([',', '\n', '\r']) =>
            {
                bail!("bind source must be an absolute Docker-host path without commas or newlines")
            }
            Filesystem::Tmpfs { size_bytes: 0 } => bail!("tmpfs needs a positive size"),
            _ => Ok(()),
        }
    }
}
pub(crate) fn token(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid compute identity");
    }
    Ok(())
}
fn container(request: &str) -> Result<String> {
    token(request)?;
    Ok(format!("bruh-{request}"))
}
fn volume(request: &str) -> Result<String> {
    token(request)?;
    Ok(format!("bruh-{request}-workspace"))
}

/// A lifecycle command's child: dropped before it finished (timeout,
/// cancellation), its whole process group is killed.
struct KillGroupOnDrop {
    child: Child,
    /// Cleared once the child exited, so a reused PID is never signalled.
    pid: Option<u32>,
}
impl Drop for KillGroupOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.start_kill();
    }
}

impl Docker {
    pub fn new(name: String, config: DockerConfig) -> Result<Self> {
        token(&name)?;
        config.validate()?;
        Ok(Self {
            name,
            config,
            cli: "docker".into(),
            ready: Duration::from_secs(10),
        })
    }
    /// Resolve creation options inside the provider, before the caller persists
    /// the resulting spec. No I/O: provisioning still happens after reservation.
    pub fn with_create_options(
        mut self,
        filesystem: Option<Filesystem>,
        snapshot: Option<String>,
    ) -> Result<Self> {
        let explicit_filesystem = filesystem.is_some();
        if let Some(filesystem) = filesystem {
            self.config.filesystem = filesystem;
        }
        if let Some(snapshot) = snapshot {
            self.config.image = snapshot.clone();
            self.config.snapshot = Some(snapshot);
            if !explicit_filesystem {
                self.config.filesystem = Filesystem::Image;
            }
        }
        self.config.validate()?;
        Ok(self)
    }
    /// Pin an access broker to the inspected container ID, never a reusable name.
    pub(crate) async fn stdio_target(
        &self,
        request: &str,
    ) -> Result<(std::path::PathBuf, String, String)> {
        let instance = self
            .inspect(request)
            .await?
            .context("sandbox is missing; access never provisions")?;
        if instance.state != "running" {
            bail!("sandbox is {}; access does not start it", instance.state);
        }
        Ok((self.cli.clone(), self.config.context.clone(), instance.id))
    }
    fn command(&self) -> Command {
        let mut command = Command::new(&self.cli);
        command.args(["--context", &self.config.context]);
        command
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .process_group(0);
        command
    }
    async fn output(&self, args: &[String]) -> Result<Output> {
        let mut command = self.command();
        command.args(args);
        command_output(command).await
    }
    pub(crate) async fn run(&self, args: Vec<String>) -> Result<Vec<u8>> {
        let output = self.output(&args).await?;
        if !output.status.success() {
            bail!(
                "Docker {}: {}",
                args.first().map(String::as_str).unwrap_or("operation"),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(output.stdout)
    }
    fn spec_hash(&self) -> Result<String> {
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&self.config)?)
        ))
    }
    pub(crate) async fn raw_inspect(
        &self,
        kind: &str,
        name: &str,
    ) -> Result<Option<serde_json::Value>> {
        let output = self
            .output(&[kind.into(), "inspect".into(), name.into()])
            .await?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            if output
                .stdout
                .iter()
                .filter(|b| !b.is_ascii_whitespace())
                .copied()
                .collect::<Vec<_>>()
                == b"[]"
                && (err.contains("No such") || err.contains("no such"))
            {
                return Ok(None);
            }
            bail!("Docker inspect: {}", err.trim());
        }
        let mut values: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout)?;
        if values.len() != 1 {
            bail!("Docker inspect returned unexpected inventory");
        }
        Ok(values.pop())
    }
    pub(crate) fn owned(&self, labels: &serde_json::Value, request: &str) -> Result<()> {
        if labels[OWNER].as_str() != Some(&self.name) || labels[REQUEST].as_str() != Some(request) {
            bail!("refusing to manage a Docker resource not owned by this provider/request");
        }
        Ok(())
    }
    async fn remove_volume(&self, request: &str) -> Result<()> {
        let name = volume(request)?;
        if let Some(v) = self.raw_inspect("volume", &name).await? {
            self.owned(&v["Labels"], request)?;
            self.run(vec!["volume".into(), "rm".into(), name]).await?;
        }
        if self.config.dind {
            self.remove_dind_storage(request).await?;
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Provider for Docker {
    fn capabilities(&self) -> crate::Capabilities {
        crate::Capabilities {
            // A DinD snapshot captures the sandbox but not the nested Docker
            // state: that lives on its own volume, which commit omits, and a
            // clone gets a fresh empty one.
            snapshot: self.config.filesystem == Filesystem::Image,
            snapshot_connected: self.config.filesystem == Filesystem::Image,
            list_snapshots: true,
            create_from_snapshot: true,
            delete_snapshot: true,
        }
    }
    async fn snapshot(&self, request: &str, name: &str) -> Result<crate::Snapshot> {
        self.capture_snapshot(request, name).await
    }
    async fn list_snapshots(&self) -> Result<Vec<crate::Snapshot>> {
        self.snapshots().await
    }
    async fn create_from_snapshot(&self, request: &str, snapshot: &str) -> Result<Instance> {
        self.clone_snapshot(request, snapshot).await
    }
    async fn delete_snapshot(&self, snapshot: &str) -> Result<()> {
        self.remove_snapshot(snapshot).await
    }
    async fn inspect(&self, request: &str) -> Result<Option<Instance>> {
        let Some(value) = self.raw_inspect("container", &container(request)?).await? else {
            return Ok(None);
        };
        let labels = &value["Config"]["Labels"];
        self.owned(labels, request)?;
        Ok(Some(Instance {
            id: value["Id"].as_str().context("missing Docker ID")?.into(),
            request_id: request.into(),
            state: value["State"]["Status"]
                .as_str()
                .context("missing Docker state")?
                .into(),
            workspace: WORKSPACE.into(),
            filesystem: serde_json::from_str(
                labels[FILESYSTEM]
                    .as_str()
                    .context("missing workspace ownership")?,
            )?,
        }))
    }
    async fn list(&self) -> Result<Vec<Instance>> {
        let bytes = self
            .run(vec![
                "container".into(),
                "ls".into(),
                "--all".into(),
                "--filter".into(),
                format!("label={OWNER}={}", self.name),
                "--format".into(),
                "{{json .}}".into(),
            ])
            .await?;
        #[derive(Deserialize)]
        struct Row {
            #[serde(rename = "Names")]
            names: String,
        }
        let mut instances = Vec::new();
        for line in String::from_utf8(bytes)?.lines() {
            let row: Row = serde_json::from_str(line)?;
            let request = row
                .names
                .strip_prefix("bruh-")
                .context("invalid managed Docker name")?;
            if let Some(instance) = self.inspect(request).await? {
                instances.push(instance);
            }
        }
        Ok(instances)
    }
    async fn create(&self, request: &str) -> Result<Instance> {
        self.config.validate()?;
        if let Some(snapshot) = &self.config.snapshot {
            self.check_snapshot(snapshot).await?;
        }
        let name = container(request)?;
        let spec = self.spec_hash()?;
        if let Some(existing) = self.raw_inspect("container", &name).await? {
            self.owned(&existing["Config"]["Labels"], request)?;
            if existing["Config"]["Labels"][SPEC].as_str() != Some(&spec) {
                bail!("creation request already exists with a different specification");
            }
        } else {
            let image = self
                .raw_inspect("image", &self.config.image)
                .await?
                .context("image is missing; no implicit pull")?;
            self.config.check_runtime_image(&image)?;
            if self.config.filesystem == Filesystem::Image {
                self.check_image_workspace(&self.config.image).await?;
            }
            let creation: Result<()> = async {
                let mut args = vec![
                    "container".into(),
                    "create".into(),
                    "--pull=never".into(),
                    "--init".into(),
                    "--name".into(),
                    name.clone(),
                    "--label".into(),
                    format!("{OWNER}={}", self.name),
                    "--label".into(),
                    format!("{REQUEST}={request}"),
                    "--label".into(),
                    format!("{SPEC}={spec}"),
                    "--label".into(),
                    format!(
                        "{FILESYSTEM}={}",
                        serde_json::to_string(&self.config.filesystem)?
                    ),
                    "--pids-limit".into(),
                    self.config.pids_limit.to_string(),
                    "--workdir".into(),
                    WORKSPACE.into(),
                ];
                if self.config.privileged {
                    args.push("--privileged".into());
                } else {
                    args.extend(["--security-opt".into(), "no-new-privileges=true".into(), "--cap-drop=ALL".into()]);
                }
                if self.config.dind {
                    let data = self.ensure_dind_storage(request).await?;
                    args.extend(["--cgroupns=private".into(), "--env".into(), "BRUH_DIND=1".into(),
                        "--tmpfs".into(), "/run:rw,exec,nosuid,nodev,size=67108864,mode=0755".into(),
                        "--mount".into(), format!("type=volume,src={data},dst=/var/lib/docker")]);
                }
                match &self.config.filesystem {
                    Filesystem::Image => {}
                    Filesystem::Volume => {
                        let volume = volume(request)?;
                        if let Some(existing) = self.raw_inspect("volume", &volume).await? {
                            self.owned(&existing["Labels"], request)?;
                        } else {
                            self.run(vec!["volume".into(), "create".into(), "--label".into(), format!("{OWNER}={}", self.name), "--label".into(), format!("{REQUEST}={request}"), volume.clone()]).await?;
                        }
                        args.extend(["--mount".into(), format!("type=volume,src={volume},dst={WORKSPACE}")]);
                    }
                    Filesystem::Tmpfs { size_bytes } => args.extend(["--tmpfs".into(), format!("{WORKSPACE}:rw,exec,nosuid,nodev,size={size_bytes},uid=1000,gid=1000,mode=0755")]),
                    Filesystem::Bind { source } => args.extend(["--mount".into(), format!("type=bind,src={source},dst={WORKSPACE}")]),
                }
                if let Some(cpu) = self.config.cpu_millis {
                    args.extend(["--cpus".into(), format!("{}.{:03}", cpu / 1000, cpu % 1000)]);
                }
                if let Some(memory) = self.config.memory_bytes {
                    args.extend(["--memory".into(), memory.to_string()]);
                }
                args.push(self.config.image.clone());
                self.run(args).await?;
                Ok(())
            }.await;
            if let Err(error) = creation {
                // On an uncertain result, preserve recoverable resources. Only
                // reclaim when an independent inspect proves no container exists.
                if matches!(self.raw_inspect("container", &name).await, Ok(None)) {
                    self.remove_volume(request)
                        .await
                        .context(format!("{error:#}; reclaim workspace"))?;
                }
                return Err(error);
            }
        }
        self.run(vec!["container".into(), "start".into(), name.clone()])
            .await?;
        if self.config.dind {
            self.wait_for_dind(&name).await?;
        }
        self.inspect(request)
            .await?
            .context("created container disappeared")
    }
    async fn delete(&self, request: &str) -> Result<()> {
        if let Some(instance) = self.inspect(request).await? {
            self.run(vec![
                "container".into(),
                "rm".into(),
                "--force".into(),
                "--volumes".into(),
                instance.id,
            ])
            .await?;
        }
        // Deterministic volume identity allows retry after a crash between the two
        // removals, even when the container no longer exists. Never prune globally.
        self.remove_volume(request).await
    }
    async fn connect(&self, request: &str) -> Result<Arc<dyn Computer>> {
        let instance = self
            .inspect(request)
            .await?
            .context("sandbox is missing; connect never provisions")?;
        if instance.state != "running" {
            bail!("sandbox is {}; connect does not start it", instance.state);
        }
        let protocol = self
            .raw_inspect("container", &instance.id)
            .await?
            .and_then(|v| {
                v["Config"]["Labels"][crate::setup::PROTOCOL_LABEL]
                    .as_str()
                    .map(String::from)
            });
        if protocol.as_deref() != Some(crate::setup::PROTOCOL) {
            bail!(
                "this sandbox was created from an image speaking sandbox protocol {} \
                 ({}), not GuestService ({}); recreate this sandbox from the new image",
                protocol.as_deref().unwrap_or("unknown"),
                crate::setup::PROTOCOL_LABEL,
                crate::setup::PROTOCOL
            );
        }
        // One HTTP/2 connection per connected computer, over `docker exec`
        // stdio. A bridge that dies fails only its in-flight calls; the next
        // call starts a new bridge. Nothing is replayed.
        let (cli, context, id) = (self.cli.clone(), self.config.context.clone(), instance.id);
        let channel = bridge_with_keepalive(
            move || {
                let mut command = Command::new(&cli);
                command
                    .args(["--context", &context])
                    .args(["exec", "-i", "--user", "1000:1000", &id])
                    .args([GUEST, "connect", bruh_sandbox_api::GUEST_SOCKET])
                    .stderr(Stdio::null())
                    .process_group(0);
                command
            },
            bruh_sandbox_api::client::KEEPALIVE_INTERVAL,
            BRIDGE_KEEPALIVE_TIMEOUT,
        );
        let computer = GuestComputer::new(channel.guest_service());
        // The guest may still be starting right after `create`.
        // Each check is bounded too: a bridge that never answers must not
        // outlive the deadline.
        let deadline = tokio::time::Instant::now() + self.ready;
        loop {
            let check = tokio::time::timeout_at(deadline, computer.check()).await;
            match check {
                Ok(Ok(_)) => return Ok(Arc::new(computer)),
                Ok(Err(error)) if tokio::time::Instant::now() >= deadline => {
                    return Err(error.context("connect to the sandbox guest"));
                }
                Err(_) => bail!(
                    "connect to the sandbox guest: no answer within {} s",
                    self.ready.as_secs()
                ),
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }
}

/// Shared bounded, cancellable command runner for lifecycle and setup probes.
/// Retry only a failed exec caused by an executable still open for writing.
/// No child program has started on ETXTBSY; once spawn returns a child, neither
/// its exit status nor a wait/output failure is ever eligible for replay.
async fn spawn_before_exec(
    mut spawn: impl FnMut() -> std::io::Result<Child>,
) -> std::io::Result<Child> {
    for attempt in 0..4 {
        match spawn() {
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < 3 => {
                tokio::time::sleep(Duration::from_millis(10 << attempt)).await;
            }
            result => return result,
        }
    }
    unreachable!("the final spawn attempt always returns")
}

pub(crate) async fn command_output(mut command: Command) -> Result<Output> {
    command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .process_group(0);
    let program = command
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn_before_exec(|| command.spawn())
        .await
        .with_context(|| format!("start {program}"))?;
    let pid = child.id();
    let stdout = child.stdout.take().context("command stdout")?;
    let stderr = child.stderr.take().context("command stderr")?;
    let mut guard = KillGroupOnDrop { child, pid };
    use tokio::io::AsyncReadExt;
    // Bound lifecycle command output too; excessive output is an error, never
    // silently truncated JSON. A killed CLI does not prove a daemon operation failed.
    let collect = |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| async move {
        let mut data = Vec::new();
        stream
            .take(8 * 1024 * 1024 + 1)
            .read_to_end(&mut data)
            .await?;
        if data.len() > 8 * 1024 * 1024 {
            bail!("command response too large");
        }
        Ok::<_, anyhow::Error>(data)
    };
    let (status, stdout, stderr) = tokio::time::timeout(COMMAND_TIMEOUT, async {
        tokio::try_join!(
            async { Ok::<_, anyhow::Error>(guard.child.wait().await?) },
            collect(Box::new(stdout)),
            collect(Box::new(stderr))
        )
    })
    .await
    .context("command timed out; outcome may be uncertain")??;
    guard.pid = None;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn busy_exec_retry_starts_the_program_only_once() {
        let dir = tempfile::tempdir().unwrap();
        let effects = dir.path().join("effects");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf x >> \"$1\"", "fixture"])
            .arg(&effects);
        let mut attempts = 0;
        let mut child = spawn_before_exec(|| {
            attempts += 1;
            if attempts == 1 {
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                command.spawn()
            }
        })
        .await
        .unwrap();
        assert!(child.wait().await.unwrap().success());
        assert_eq!(attempts, 2);
        assert_eq!(std::fs::read(effects).unwrap(), b"x");
    }

    #[tokio::test]
    async fn busy_exec_retry_is_bounded_and_other_spawn_errors_are_not_retried() {
        for (errno, expected) in [(libc::ETXTBSY, 4), (libc::ENOENT, 1), (libc::EACCES, 1)] {
            let mut attempts = 0;
            let error = spawn_before_exec(|| {
                attempts += 1;
                Err(std::io::Error::from_raw_os_error(errno))
            })
            .await
            .unwrap_err();
            assert_eq!(error.raw_os_error(), Some(errno));
            assert_eq!(attempts, expected);
        }
    }

    #[tokio::test]
    async fn a_started_command_with_a_failed_exit_is_never_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let effects = dir.path().join("effects");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "printf x >> \"$1\"; exit 7", "fixture"])
            .arg(&effects);
        let output = command_output(command).await.unwrap();
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(std::fs::read(effects).unwrap(), b"x");
    }

    #[test]
    fn validates_resource_and_path_boundaries() {
        let mut cfg = DockerConfig {
            context: "fixture".into(),
            image: "bruh-sandbox:dev".into(),
            filesystem: Filesystem::Volume,
            cpu_millis: None,
            memory_bytes: None,
            pids_limit: 4096,
            snapshot: None,
            privileged: false,
            dind: false,
        };
        assert!(cfg.validate().is_ok());
        cfg.filesystem = Filesystem::Bind {
            source: "/work,readonly=false".into(),
        };
        assert!(cfg.validate().is_err());
        assert!(container("../../other").is_err());
        assert_eq!(volume("request-123").unwrap(), "bruh-request-123-workspace");
    }
    #[test]
    fn docker_resolves_snapshot_origin_and_storage_without_generic_config_rules() {
        let (_dir, docker) = fixture();
        let id = format!("sha256:{}", "a".repeat(64));
        let prepared = docker
            .clone()
            .with_create_options(None, Some(id.clone()))
            .unwrap();
        assert_eq!(prepared.config.filesystem, Filesystem::Image);
        assert_eq!(prepared.config.image, id);
        assert_eq!(prepared.config.snapshot.as_ref(), Some(&id));
        assert_eq!(
            prepared
                .clone()
                .with_create_options(None, None)
                .unwrap()
                .config,
            prepared.config
        );
        assert!(
            docker
                .clone()
                .with_create_options(Some(Filesystem::Volume), Some(id))
                .is_err()
        );
        assert!(
            docker
                .clone()
                .with_create_options(None, Some("mutable:tag".into()))
                .is_err()
        );
        assert!(
            prepared
                .clone()
                .with_create_options(Some(Filesystem::Volume), None)
                .is_err()
        );
        let mut wrong = prepared.config.clone();
        wrong.image = "other".into();
        assert!(wrong.validate().is_err());
        assert_eq!(docker.config.filesystem, Filesystem::Volume);
        assert!(
            !serde_json::to_value(&docker.config)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("snapshot")
        );
    }

    #[test]
    fn deletion_requires_exact_ownership() {
        let docker = Docker::new(
            "fixture".into(),
            DockerConfig {
                context: "fixture".into(),
                image: "image".into(),
                filesystem: Filesystem::Volume,
                cpu_millis: None,
                memory_bytes: None,
                pids_limit: 4096,
                snapshot: None,
                privileged: false,
                dind: false,
            },
        )
        .unwrap();
        assert!(
            docker
                .owned(&serde_json::json!({OWNER: "fixture", REQUEST: "a"}), "a")
                .is_ok()
        );
        assert!(
            docker
                .owned(&serde_json::json!({OWNER: "other", REQUEST: "a"}), "a")
                .is_err()
        );
    }
    fn fixture() -> (tempfile::TempDir, Docker) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("docker");
        std::fs::write(&cli, include_str!("../tests/fixtures/docker.py")).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut docker = Docker::new(
            "fixture".into(),
            DockerConfig {
                context: "fixture".into(),
                image: "image".into(),
                filesystem: Filesystem::Volume,
                cpu_millis: Some(2500),
                memory_bytes: Some(1024 * 1024 * 1024),
                pids_limit: 1000,
                snapshot: None,
                privileged: false,
                dind: false,
            },
        )
        .unwrap();
        docker.cli = cli;
        (dir, docker)
    }
    fn set_protocol(dir: &Path, container: &str, protocol: Option<&str>) {
        let path = dir.join("state");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let labels = state["container"][container]["Config"]["Labels"]
            .as_object_mut()
            .unwrap();
        match protocol {
            Some(value) => labels.insert(crate::setup::PROTOCOL_LABEL.into(), value.into()),
            None => labels.remove(crate::setup::PROTOCOL_LABEL),
        };
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    }
    fn calls(dir: &Path) -> Vec<Vec<String>> {
        std::fs::read_to_string(dir.join("calls"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    #[tokio::test]
    async fn connect_refuses_a_sandbox_without_the_guest_protocol_before_any_exec() {
        let (dir, docker) = fixture();
        docker.create("request").await.unwrap();
        // Fixture images carry no protocol label; an older image declares 1.
        for protocol in [None, Some("1")] {
            set_protocol(dir.path(), "bruh-request", protocol);
            let error = docker.connect("request").await.err().unwrap();
            assert!(error.to_string().contains("not GuestService"), "{error:#}");
        }
        assert!(!calls(dir.path()).iter().any(|c| c[2] == "exec"));
    }
    #[tokio::test]
    async fn connect_gives_up_on_a_guest_bridge_that_never_answers() {
        let (dir, mut docker) = fixture();
        docker.ready = Duration::from_secs(1);
        docker.create("request").await.unwrap();
        set_protocol(dir.path(), "bruh-request", Some(crate::setup::PROTOCOL));
        let started = tokio::time::Instant::now();
        let error = tokio::time::timeout(Duration::from_secs(30), docker.connect("request"))
            .await
            .expect("connect outlived its deadline")
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("no answer within 1 s"),
            "{error:#}"
        );
        assert!(started.elapsed() >= docker.ready);
        // One bridge, into the guest's socket as the workload user...
        let bridges: Vec<_> = calls(dir.path())
            .into_iter()
            .filter(|c| c[2] == "exec")
            .collect();
        assert_eq!(
            bridges,
            [[
                "--context",
                "fixture",
                "exec",
                "-i",
                "--user",
                "1000:1000",
                "bruh-request",
                GUEST,
                "connect",
                bruh_sandbox_api::GUEST_SOCKET
            ]]
        );
        // ...which does not outlive the failed connect.
        let pid = std::fs::read_to_string(dir.path().join("bridges")).unwrap();
        let stat = format!("/proc/{}/stat", pid.trim());
        tokio::time::timeout(Duration::from_secs(5), async {
            while std::fs::read_to_string(&stat)
                .is_ok_and(|s| s.rsplit_once(") ").unwrap().1.as_bytes()[0] != b'Z')
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the guest bridge outlived connect");
    }
    #[tokio::test]
    async fn lifecycle_is_retryable_and_reclaims_only_owned_storage() {
        let (dir, docker) = fixture();
        let first = docker.create("request").await.unwrap();
        assert_eq!(docker.create("request").await.unwrap().id, first.id);
        assert_eq!(docker.list().await.unwrap().len(), 1);
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let calls: Vec<Vec<String>> = calls
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let creates: Vec<_> = calls
            .iter()
            .filter(|c| c[2..4] == ["container", "create"])
            .collect();
        assert_eq!(creates.len(), 1);
        assert!(creates[0].windows(2).any(|a| a == ["--cpus", "2.500"]));
        assert!(creates[0].iter().any(|a| a == "--init"));
        assert!(!creates[0].iter().any(|a| a.contains("docker.sock")));
        let mut changed = docker.clone();
        changed.config.cpu_millis = Some(1000);
        assert!(changed.create("request").await.is_err());
        std::fs::write(dir.path().join("fail-delete"), "").unwrap();
        assert!(docker.delete("request").await.is_err());
        assert!(
            docker
                .raw_inspect("volume", "bruh-request-workspace")
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(dir.path().join("fail-delete")).unwrap();
        docker.delete("request").await.unwrap();
        docker.delete("request").await.unwrap();
        assert!(docker.inspect("request").await.unwrap().is_none());
        assert!(
            docker
                .raw_inspect("volume", "bruh-request-workspace")
                .await
                .unwrap()
                .is_none()
        );
    }
    #[tokio::test]
    async fn failed_creation_reclaims_volume_but_outage_is_not_absence() {
        let (dir, docker) = fixture();
        std::fs::write(dir.path().join("fail-create"), "").unwrap();
        assert!(docker.create("request").await.is_err());
        assert!(
            docker
                .raw_inspect("volume", "bruh-request-workspace")
                .await
                .unwrap()
                .is_none()
        );
        std::fs::write(dir.path().join("unavailable"), "").unwrap();
        assert!(docker.inspect("request").await.is_err());
        assert!(docker.delete("request").await.is_err());
    }
    #[tokio::test]
    async fn deletion_recovers_orphan_volume_and_refuses_foreign_ownership() {
        let (dir, docker) = fixture();
        docker.create("request").await.unwrap();
        docker
            .run(vec!["container".into(), "rm".into(), "bruh-request".into()])
            .await
            .unwrap();
        let path = dir.path().join("state");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["volume"]["bruh-request-workspace"]["Labels"][OWNER] = "foreign".into();
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(docker.delete("request").await.is_err());
        state["volume"]["bruh-request-workspace"]["Labels"][OWNER] = "fixture".into();
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        docker.delete("request").await.unwrap();
        assert!(
            docker
                .raw_inspect("volume", "bruh-request-workspace")
                .await
                .unwrap()
                .is_none()
        );
    }
    #[tokio::test]
    async fn bind_workspaces_are_not_owned_or_deleted() {
        let (dir, mut docker) = fixture();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::write(workspace.join("keep"), "user data").unwrap();
        docker.config.filesystem = Filesystem::Bind {
            source: workspace.to_str().unwrap().into(),
        };
        docker.create("request").await.unwrap();
        docker.delete("request").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(workspace.join("keep")).unwrap(),
            "user data"
        );
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(!calls.contains("\"volume\", \"create\""));
        assert!(!calls.contains("\"volume\", \"rm\""));
    }

    #[tokio::test]
    async fn snapshots_are_immutable_retryable_and_clones_use_pinned_images() {
        let (dir, mut docker) = fixture();
        docker.config.filesystem = Filesystem::Image;
        assert!(docker.capabilities().snapshot);
        docker.create("source").await.unwrap();
        let first = docker.snapshot("source", "base").await.unwrap();
        assert_eq!(docker.snapshot("source", "base").await.unwrap(), first);
        docker.create("other").await.unwrap();
        assert!(docker.snapshot("other", "base").await.is_err());
        let second = docker.snapshot("source", "later").await.unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(
            docker.list_snapshots().await.unwrap(),
            vec![first.clone(), second.clone()]
        );
        docker
            .create_from_snapshot("clone", &first.id)
            .await
            .unwrap();
        docker
            .create_from_snapshot("clone", &first.id)
            .await
            .unwrap();
        assert!(
            docker
                .create_from_snapshot("clone", &second.id)
                .await
                .is_err()
        );
        assert!(docker.delete_snapshot(&first.id).await.is_err());
        docker.delete("source").await.unwrap();
        assert_eq!(docker.list_snapshots().await.unwrap().len(), 2);
        let calls: Vec<Vec<String>> = std::fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(
            calls
                .iter()
                .filter(|c| c[2..4] == ["container", "commit"])
                .count(),
            2
        );
        let clone = calls
            .iter()
            .find(|c| c[2..4] == ["container", "create"] && c.iter().any(|s| s == "bruh-clone"))
            .unwrap();
        assert_eq!(clone.last(), Some(&first.id));
        assert!(clone.iter().any(|s| s == "--cap-drop=ALL"));
        assert!(!calls.iter().any(|c| c[2..4] == ["volume", "create"]));
        docker.delete("clone").await.unwrap();
        docker.delete("other").await.unwrap();
        docker.delete_snapshot(&first.id).await.unwrap();
        docker.delete_snapshot(&first.id).await.unwrap();
        docker.delete_snapshot(&second.id).await.unwrap();
        assert!(docker.list_snapshots().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn snapshots_refuse_incomplete_storage_and_foreign_images() {
        let (dir, mut docker) = fixture();
        for fs in [
            Filesystem::Volume,
            Filesystem::Tmpfs { size_bytes: 1024 },
            Filesystem::Bind {
                source: "/work".into(),
            },
        ] {
            docker.config.filesystem = fs;
            assert!(!docker.capabilities().snapshot);
            assert!(docker.snapshot("missing", "base").await.is_err());
        }
        assert!(!dir.path().join("calls").exists());
        docker.config.filesystem = Filesystem::Image;
        docker.create("source").await.unwrap();
        assert!(docker.snapshot("source", "--unsafe").await.is_err());
        assert!(
            docker
                .create_from_snapshot("bad", "some:tag")
                .await
                .is_err()
        );
        assert!(docker.delete_snapshot("some:tag").await.is_err());
        let path = dir.path().join("state");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["container"]["bruh-source"]["Mounts"] = serde_json::json!([{"Type":"bind"}]);
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(docker.snapshot("source", "mounted").await.is_err());
        state["container"]["bruh-source"]["Mounts"] = serde_json::json!([]);
        state["image"]["image"]["Config"]["Volumes"] = serde_json::json!({"/workspace":{}});
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(docker.create("hidden-volume").await.is_err());
        let snapshot = docker.snapshot("source", "base").await.unwrap();
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["image"][&snapshot.id]["Config"]["Labels"][OWNER] = "foreign".into();
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(
            docker
                .create_from_snapshot("clone", &snapshot.id)
                .await
                .is_err()
        );
        assert!(docker.delete_snapshot(&snapshot.id).await.is_err());
        assert!(docker.snapshot("source", "base").await.is_err());
        std::fs::write(dir.path().join("unavailable"), "").unwrap();
        assert!(docker.list_snapshots().await.is_err());
        assert!(docker.delete_snapshot(&snapshot.id).await.is_err());
    }

    #[tokio::test]
    async fn lost_snapshot_result_is_discoverable_and_recoverable() {
        let (dir, mut docker) = fixture();
        docker.config.filesystem = Filesystem::Image;
        docker.create("source").await.unwrap();
        std::fs::write(dir.path().join("lose-commit-result"), "").unwrap();
        assert!(docker.snapshot("source", "base").await.is_err());
        let snapshots = docker.list_snapshots().await.unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            docker.snapshot("source", "base").await.unwrap(),
            snapshots[0]
        );
    }
    #[test]
    fn runtime_flags_are_explicit_and_legacy_specs_are_unchanged() {
        let config: DockerConfig =
            serde_json::from_value(serde_json::json!({"context":"fixture"})).unwrap();
        assert!(!config.privileged && !config.dind);
        let value = serde_json::to_value(&config).unwrap();
        assert!(value.get("privileged").is_none() && value.get("dind").is_none());
        assert!(
            config
                .clone()
                .with_runtime_options(None, Some(true), None)
                .is_err()
        );
        let mut dind = config
            .with_runtime_options(Some(true), Some(true), None)
            .unwrap();
        assert_eq!(dind.image, crate::dind::DEFAULT_IMAGE);
        dind.filesystem = Filesystem::Image;
        dind.validate().unwrap();
        let provider = Docker::new(
            "fixture".into(),
            serde_json::from_value(serde_json::json!({
                "context":"fixture","privileged":true,"dind":true,"image":crate::dind::DEFAULT_IMAGE
            }))
            .unwrap(),
        )
        .unwrap();
        // Volume-backed by default: nothing for commit to capture.
        assert!(!provider.capabilities().snapshot && provider.capabilities().create_from_snapshot);
        assert!(
            provider
                .clone()
                .with_create_options(None, Some(format!("sha256:{}", "a".repeat(64))))
                .is_ok()
        );
    }

    #[tokio::test]
    async fn dind_uses_private_daemon_storage_and_reclaims_orphans() {
        let (dir, mut docker) = fixture();
        docker.config.privileged = true;
        docker.config.dind = true;
        docker.config.image = crate::dind::DEFAULT_IMAGE.into();
        let first = docker.create("nested").await.unwrap();
        assert_eq!(docker.create("nested").await.unwrap().id, first.id);
        let calls: Vec<Vec<String>> = std::fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let create = calls
            .iter()
            .find(|c| c[2..4] == ["container", "create"])
            .unwrap();
        assert!(create.contains(&"--privileged".into()));
        assert!(create.contains(&"--cgroupns=private".into()));
        assert!(!create.iter().any(|v| v.contains("no-new-privileges")
            || v.contains("cap-drop")
            || v.contains("docker.sock")));
        assert!(
            create
                .iter()
                .any(|v| v == "type=volume,src=bruh-nested-docker-data,dst=/var/lib/docker")
        );
        docker
            .run(vec!["container".into(), "rm".into(), first.id])
            .await
            .unwrap();
        docker.delete("nested").await.unwrap();
        docker.delete("nested").await.unwrap();
        assert!(
            docker
                .raw_inspect("volume", "bruh-nested-docker-data")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            docker
                .raw_inspect("volume", "bruh-nested-workspace")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn dind_snapshots_capture_the_sandbox_but_not_nested_docker() {
        let (dir, mut docker) = fixture();
        docker.config.privileged = true;
        docker.config.dind = true;
        docker.config.image = crate::dind::DEFAULT_IMAGE.into();
        docker.config.filesystem = Filesystem::Image;
        assert!(docker.capabilities().snapshot && docker.capabilities().create_from_snapshot);
        docker.create("nested").await.unwrap();
        let snapshot = docker.snapshot("nested", "base").await.unwrap();

        // The clone is DinD too, with its own empty Docker data, not the source's.
        let clone = docker
            .create_from_snapshot("copy", &snapshot.id)
            .await
            .unwrap();
        assert!(
            docker
                .raw_inspect("volume", "bruh-copy-docker-data")
                .await
                .unwrap()
                .is_some()
        );
        let calls: Vec<Vec<String>> = std::fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let create = calls
            .iter()
            .find(|c| c[2..4] == ["container", "create"] && c.iter().any(|s| s == "bruh-copy"))
            .unwrap();
        assert_eq!(create.last(), Some(&snapshot.id));
        assert!(create.contains(&"--privileged".into()));
        assert!(
            create
                .iter()
                .any(|v| v == "type=volume,src=bruh-copy-docker-data,dst=/var/lib/docker")
        );
        assert!(!create.iter().any(|v| v.contains("bruh-nested-docker-data")));
        assert!(!calls.iter().any(
            |c| c[2..4] == ["volume", "create"] && c.iter().any(|s| s.ends_with("-workspace"))
        ));

        // The image-recorded runtime cannot be dropped: an ordinary sandbox
        // refuses a DinD snapshot.
        let mut plain = docker.clone();
        plain.config.dind = false;
        plain.config.privileged = false;
        assert!(
            plain
                .create_from_snapshot("plain", &snapshot.id)
                .await
                .is_err()
        );

        // Any mount beyond its own Docker data is still refused.
        let path = dir.path().join("state");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["container"][&clone.id]["Mounts"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"Type":"bind","Name":"","Destination":"/data"}));
        std::fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(docker.snapshot("copy", "again").await.is_err());
    }

    #[tokio::test]
    async fn dind_validates_image_reclaims_failed_creation_and_retains_failed_startup() {
        let (dir, mut docker) = fixture();
        docker.config.image = crate::dind::DEFAULT_IMAGE.into();
        assert!(docker.create("bad").await.is_err()); // A root DinD image is not an ordinary sandbox.
        docker.config.privileged = true;
        docker.config.dind = true;
        docker.config.image = "image".into();
        assert!(docker.create("bad").await.is_err());
        docker.config.image = crate::dind::DEFAULT_IMAGE.into();
        for flag in ["fail-create", "fail-workspace-volume"] {
            std::fs::write(dir.path().join(flag), "").unwrap();
            assert!(docker.create("bad").await.is_err());
            assert!(
                docker
                    .raw_inspect("volume", "bruh-bad-docker-data")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                docker
                    .raw_inspect("volume", "bruh-bad-workspace")
                    .await
                    .unwrap()
                    .is_none()
            );
            std::fs::remove_file(dir.path().join(flag)).unwrap();
        }
        std::fs::write(dir.path().join("fail-ready"), "").unwrap();
        assert!(docker.create("slow").await.is_err());
        assert!(docker.inspect("slow").await.unwrap().is_some());
        assert!(
            docker
                .raw_inspect("volume", "bruh-slow-docker-data")
                .await
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(dir.path().join("fail-ready")).unwrap();
        docker.create("slow").await.unwrap();
        let path = dir.path().join("state");
        let mut state: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        state["volume"]["bruh-slow-docker-data"]["Labels"][OWNER] = "foreign".into();
        std::fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(docker.delete("slow").await.is_err());
        assert!(
            docker
                .raw_inspect("volume", "bruh-slow-docker-data")
                .await
                .unwrap()
                .is_some()
        );
    }
}
