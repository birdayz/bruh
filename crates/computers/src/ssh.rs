use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bruh_core::computer::{Computer, ExecOutput, ExecRequest};
use russh::{Channel, ChannelMsg, client, keys};
use russh_sftp::{
    client::{SftpSession, error::Error as SftpError},
    protocol::{OpenFlags, StatusCode},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SshConfig {
    pub host: String,
    pub user: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub cwd: Option<PathBuf>,
    pub identity_file: Option<PathBuf>,
    pub known_hosts: Option<PathBuf>,
}
fn default_port() -> u16 {
    22
}
#[async_trait]
impl crate::Connector for SshConfig {
    async fn connect(&self) -> Result<crate::Connected> {
        let ssh = Ssh::connect(self).await?;
        Ok(crate::Connected {
            cwd: ssh.cwd.clone(),
            computer: Arc::new(ssh),
        })
    }
}
impl SshConfig {
    pub fn destination(destination: &str) -> Result<Self> {
        let (user, host) = destination
            .split_once('@')
            .context("SSH destination must be user@host")?;
        let config = Self {
            host: host.into(),
            user: user.into(),
            port: 22,
            cwd: None,
            identity_file: None,
            known_hosts: None,
        };
        config.validate()?;
        Ok(config)
    }
    pub fn endpoint(&self) -> String {
        format!("ssh://{}@{}:{}", self.user, self.host, self.port)
    }
    pub fn validate(&self) -> Result<()> {
        if self.host.is_empty()
            || self.user.is_empty()
            || self.port == 0
            || self
                .host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || self
                .user
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            bail!("SSH requires a nonempty user and hostname, and a nonzero port");
        }
        if self.cwd.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("SSH cwd must be absolute");
        }
        Ok(())
    }
}

struct VerifyHost {
    host: String,
    port: u16,
    known_hosts: Option<PathBuf>,
}
impl client::Handler for VerifyHost {
    type Error = anyhow::Error;
    async fn check_server_key(&mut self, key: &keys::PublicKeyOrCertificate) -> Result<bool> {
        if key.certificate().is_some() {
            bail!("SSH host certificates are not supported");
        }
        let key = key.public_key();
        let trusted = match &self.known_hosts {
            Some(path) => keys::check_known_hosts_path(&self.host, self.port, &key, path),
            None => keys::check_known_hosts(&self.host, self.port, &key),
        }
        .context("SSH host-key verification failed")?;
        if !trusted {
            bail!(
                "unknown SSH host key for {}:{}; verify and add it to known_hosts outside bruh first",
                self.host,
                self.port
            );
        }
        Ok(true)
    }
}

pub struct Ssh {
    config: SshConfig,
    connection: tokio::sync::Mutex<Arc<Connection>>,
    pub cwd: PathBuf,
}

impl Ssh {
    pub async fn connect(config: &SshConfig) -> Result<Self> {
        let connection = Connection::connect(config).await?;
        let cwd = connection.cwd.clone();
        let mut config = config.clone();
        config.cwd = Some(cwd.clone());
        Ok(Self {
            config,
            connection: tokio::sync::Mutex::new(Arc::new(connection)),
            cwd,
        })
    }

    async fn connection(&self) -> Result<Arc<Connection>> {
        live_connection(
            &self.connection,
            |connection| connection.session.is_closed(),
            || Connection::connect(&self.config),
        )
        .await
    }
}

async fn live_connection<T, F: std::future::Future<Output = Result<T>>>(
    slot: &tokio::sync::Mutex<Arc<T>>,
    is_closed: impl FnOnce(&T) -> bool,
    connect: impl FnOnce() -> F,
) -> Result<Arc<T>> {
    let mut connection = slot.lock().await;
    if is_closed(&connection) {
        *connection = Arc::new(connect().await?);
    }
    Ok(Arc::clone(&connection))
}

#[async_trait]
impl Computer for Ssh {
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        self.connection().await?.read(path).await
    }
    async fn entry_exists(&self, path: &Path) -> Result<bool> {
        self.connection().await?.entry_exists(path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.connection().await?.write(path, bytes).await
    }
    async fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.connection().await?.write_new(path, bytes).await
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        self.connection().await?.create_dir_all(path).await
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        self.connection().await?.exec(request).await
    }
}

struct Connection {
    session: client::Handle<VerifyHost>,
    sftp: SftpSession,
    pub cwd: PathBuf,
}
impl Connection {
    pub async fn connect(config: &SshConfig) -> Result<Self> {
        config.validate()?;
        tokio::time::timeout(Duration::from_secs(20), Self::connect_inner(config))
            .await
            .context("SSH connection/authentication timed out")?
    }
    async fn connect_inner(config: &SshConfig) -> Result<Self> {
        let handler = VerifyHost {
            host: config.host.clone(),
            port: config.port,
            known_hosts: config.known_hosts.clone(),
        };
        let mut session = client::connect(
            Arc::new(client::Config {
                keepalive_interval: Some(Duration::from_secs(10)),
                keepalive_max: 3,
                ..Default::default()
            }),
            (config.host.as_str(), config.port),
            handler,
        )
        .await?;
        let hash = session.best_supported_rsa_hash().await?.flatten();
        let mut authenticated = false;
        if let Some(path) = &config.identity_file {
            let key = keys::load_secret_key(path, None)
                .context("load SSH identity (use ssh-agent for encrypted keys)")?;
            authenticated = session
                .authenticate_publickey(
                    &config.user,
                    keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await?
                .success();
        } else {
            #[cfg(unix)]
            {
                if let Ok(mut agent) = keys::agent::client::AgentClient::connect_env().await {
                    for identity in agent.request_identities().await? {
                        if let keys::agent::AgentIdentity::PublicKey { key, .. } = identity
                            && session
                                .authenticate_publickey_with(&config.user, key, hash, &mut agent)
                                .await?
                                .success()
                        {
                            authenticated = true;
                            break;
                        }
                    }
                }
            }
            if !authenticated && let Some(home) = std::env::home_dir() {
                for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                    let path = home.join(".ssh").join(name);
                    if !path.exists() {
                        continue;
                    }
                    let key = keys::load_secret_key(&path, None).with_context(|| {
                        format!("load {}; use ssh-agent for encrypted keys", path.display())
                    })?;
                    if session
                        .authenticate_publickey(
                            &config.user,
                            keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                        )
                        .await?
                        .success()
                    {
                        authenticated = true;
                        break;
                    }
                }
            }
        }
        if !authenticated {
            bail!(
                "SSH public-key authentication failed for {}@{}",
                config.user,
                config.host
            );
        }
        let channel = session.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        let sftp = SftpSession::new(channel.into_stream()).await?;
        let cwd = sftp
            .canonicalize(
                config
                    .cwd
                    .as_ref()
                    .map(|p| path_string(p))
                    .transpose()?
                    .unwrap_or("."),
            )
            .await?;
        if !sftp.metadata(cwd.clone()).await?.is_dir() {
            bail!("SSH working directory is not a directory: {cwd}");
        }
        let ssh = Self {
            session,
            sftp,
            cwd: cwd.into(),
        };
        let check = ssh
            .exec(ExecRequest {
                command: "true".into(),
                cwd: ssh.cwd.clone(),
                timeout: Duration::from_secs(5),
            })
            .await?;
        if check.exit_code != 0 {
            bail!(
                "SSH execution requires python3 and bash: {}",
                String::from_utf8_lossy(&check.output)
            );
        }
        Ok(ssh)
    }
}

fn path_string(path: &Path) -> Result<&str> {
    let path = path.to_str().context("SSH paths must be UTF-8")?;
    if path.contains('\0') {
        bail!("SSH paths cannot contain NUL");
    }
    Ok(path)
}
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

// Unlike SSH signals (which many servers ignore), stdin EOF is a portable lease.
// The supervisor remains outside the command group and always reaps its child.
const SUPERVISOR: &str = r#"import os,sys,subprocess,selectors,time,signal
p=subprocess.Popen(['bash','-lc',sys.argv[1]],cwd=sys.argv[2],stdin=subprocess.DEVNULL,start_new_session=True)
s=selectors.DefaultSelector()
s.register(sys.stdin,selectors.EVENT_READ)
deadline=time.monotonic()+float(sys.argv[3])
code=None
try:
 while p.poll() is None:
  remaining=deadline-time.monotonic()
  if remaining<=0:
   print('command timed out',file=sys.stderr,flush=True)
   code=124
   break
  if s.select(min(remaining,0.1)) and not os.read(0,1024):
   code=125
   break
finally:
 try: os.killpg(p.pid,signal.SIGKILL)
 except ProcessLookupError: pass
 p.wait()
sys.exit(code if code is not None else (p.returncode if p.returncode>=0 else 128-p.returncode))
"#;

struct Lease {
    channel: Option<Channel<client::Msg>>,
    runtime: tokio::runtime::Handle,
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            self.runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    let _ = channel.eof().await;
                    let _ = channel.close().await;
                })
                .await;
            });
        }
    }
}

fn sftp_not_found(error: &SftpError) -> bool {
    matches!(error, SftpError::Status(status) if status.status_code == StatusCode::NoSuchFile)
}

async fn sftp_read(sftp: &SftpSession, path: &Path) -> Result<Vec<u8>> {
    sftp.read(path_string(path)?).await.map_err(|e| {
        if sftp_not_found(&e) {
            std::io::Error::new(std::io::ErrorKind::NotFound, e).into()
        } else {
            e.into()
        }
    })
}

async fn sftp_entry_exists(sftp: &SftpSession, path: &Path) -> Result<bool> {
    match sftp.symlink_metadata(path_string(path)?).await {
        Ok(_) => Ok(true),
        Err(e) if sftp_not_found(&e) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

async fn sftp_write_new(sftp: &SftpSession, path: &Path, bytes: &[u8]) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut file = sftp
        .open_with_flags(
            path_string(path)?,
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
        )
        .await?;
    file.write_all(bytes)
        .await
        .context("remote create failed; read the destination before retrying")?;
    file.shutdown()
        .await
        .context("remote create completion unknown; read the destination before retrying")?;
    Ok(())
}

#[async_trait]
impl Computer for Connection {
    async fn read(&self, path: &Path) -> Result<Vec<u8>> {
        sftp_read(&self.sftp, path).await
    }
    async fn entry_exists(&self, path: &Path) -> Result<bool> {
        sftp_entry_exists(&self.sftp, path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let mut file = self.sftp.create(path_string(path)?).await?;
        file.write_all(bytes).await.context(
            "remote write failed; the file may be partially written, read it before retrying",
        )?;
        file.shutdown()
            .await
            .context("remote write completion unknown; read the file before retrying")?;
        Ok(())
    }
    async fn write_new(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        sftp_write_new(&self.sftp, path, bytes).await
    }
    async fn create_dir_all(&self, path: &Path) -> Result<()> {
        let mut ancestors: Vec<_> = path
            .ancestors()
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        ancestors.reverse();
        for dir in ancestors {
            let name = path_string(dir)?;
            if let Err(error) = self.sftp.create_dir(name).await
                && !self
                    .sftp
                    .metadata(name)
                    .await
                    .is_ok_and(|meta| meta.is_dir())
            {
                return Err(error.into());
            }
        }
        Ok(())
    }
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput> {
        if request.command.contains('\0') {
            bail!("commands cannot contain NUL");
        }
        let timeout = request.timeout;
        let work = async {
            let mut lease = Lease {
                channel: Some(self.session.channel_open_session().await?),
                runtime: tokio::runtime::Handle::current(),
            };
            let channel = lease.channel.as_mut().expect("owned channel");
            let command = format!(
                "exec python3 -u -c {} {} {} {}",
                quote(SUPERVISOR),
                quote(&request.command),
                quote(path_string(&request.cwd)?),
                timeout.as_secs_f64()
            );
            channel.exec(true, command).await?;
            let mut output = Vec::new();
            let mut truncated = false;
            let mut code = None;
            while let Some(message) = channel.wait().await {
                match message {
                    ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. } => {
                        let keep = data.len().min(60_000usize.saturating_sub(output.len()));
                        output.extend_from_slice(&data[..keep]);
                        truncated |= keep < data.len();
                    }
                    ChannelMsg::Failure => bail!("SSH server rejected the command request"),
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                    ChannelMsg::ExitSignal { .. } => code = Some(255),
                    _ => {}
                }
            }
            Ok(ExecOutput {
                output,
                exit_code: code.context(
                    "SSH channel closed without an exit status; command outcome unknown",
                )?,
                // The Python supervisor and SSH layer can report overlapping
                // exit codes for timeouts, signals and launch failures.
                shell_exited: false,
                truncated,
            })
        };
        tokio::time::timeout(timeout.saturating_add(Duration::from_secs(5)), work)
            .await
            .context("SSH command transport timed out; lifetime lease revoked")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn sftp_patch_creation_preserves_status_and_requests_exclusive_open() {
        use russh_sftp::{
            protocol::{Attrs, FileAttributes, Handle, Status},
            server::{self, Handler},
        };
        fn ok(id: u32) -> Status {
            Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            }
        }
        struct Peer(
            Arc<std::sync::Mutex<Option<u32>>>,
            Arc<std::sync::Mutex<Vec<u8>>>,
        );
        impl Handler for Peer {
            type Error = StatusCode;
            fn unimplemented(&self) -> Self::Error {
                StatusCode::OpUnsupported
            }
            async fn open(
                &mut self,
                _: u32,
                name: String,
                flags: OpenFlags,
                _: FileAttributes,
            ) -> Result<Handle, Self::Error> {
                let code = match name.as_str() {
                    "/missing" => {
                        assert_eq!(flags.bits(), OpenFlags::READ.bits());
                        StatusCode::NoSuchFile
                    }
                    "/denied" => StatusCode::PermissionDenied,
                    "/dangling" => {
                        *self.0.lock().unwrap() = Some(flags.bits());
                        StatusCode::Failure
                    }
                    "/new" => {
                        assert_eq!(
                            flags.bits(),
                            (OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE).bits()
                        );
                        return Ok(Handle {
                            id: 0,
                            handle: name,
                        });
                    }
                    _ => panic!("unexpected path: {name}"),
                };
                Err(code)
            }
            async fn write(
                &mut self,
                id: u32,
                _: String,
                offset: u64,
                data: Vec<u8>,
            ) -> Result<Status, Self::Error> {
                let mut written = self.1.lock().unwrap();
                assert_eq!(offset, written.len() as u64);
                written.extend(data);
                Ok(ok(id))
            }
            async fn close(&mut self, id: u32, _: String) -> Result<Status, Self::Error> {
                Ok(ok(id))
            }
            async fn lstat(&mut self, id: u32, name: String) -> Result<Attrs, Self::Error> {
                match name.as_str() {
                    "/missing" => Err(StatusCode::NoSuchFile),
                    "/denied" => Err(StatusCode::PermissionDenied),
                    "/dangling" => Ok(Attrs {
                        id,
                        attrs: FileAttributes::default(),
                    }),
                    _ => panic!("unexpected path: {name}"),
                }
            }
        }
        let (client, peer) = tokio::io::duplex(16_384);
        let dangling_flags = Arc::new(std::sync::Mutex::new(None));
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        server::run(peer, Peer(dangling_flags.clone(), written.clone())).await;
        let sftp = SftpSession::new(client).await.unwrap();
        let missing = Path::new("/missing");
        let denied = Path::new("/denied");
        let dangling = Path::new("/dangling");
        let error = sftp_read(&sftp, missing).await.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        let error = sftp_read(&sftp, denied).await.unwrap_err();
        assert!(error.downcast_ref::<SftpError>().is_some());
        assert!(!sftp_entry_exists(&sftp, missing).await.unwrap());
        assert!(sftp_entry_exists(&sftp, denied).await.is_err());
        assert!(sftp_entry_exists(&sftp, dangling).await.unwrap());
        let error = sftp_write_new(&sftp, dangling, b"new").await.unwrap_err();
        assert!(
            matches!(error.downcast_ref::<SftpError>(), Some(SftpError::Status(status)) if status.status_code == StatusCode::Failure),
            "{error:#}"
        );
        assert_eq!(
            *dangling_flags.lock().unwrap(),
            Some((OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE).bits())
        );
        sftp_write_new(&sftp, Path::new("/new"), b"created")
            .await
            .unwrap();
        assert_eq!(*written.lock().unwrap(), b"created");
        sftp.close().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_callers_replace_a_closed_connection_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let old = Arc::new(false);
        let slot = Arc::new(tokio::sync::Mutex::new(old.clone()));
        let attempts = Arc::new(AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..24 {
            let slot = slot.clone();
            let attempts = attempts.clone();
            tasks.spawn(async move {
                live_connection(
                    &slot,
                    |live| !live,
                    || async {
                        attempts.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                        Ok(true)
                    },
                )
                .await
                .unwrap()
            });
        }
        let current = tasks.join_next().await.unwrap().unwrap();
        while let Some(result) = tasks.join_next().await {
            assert!(Arc::ptr_eq(&current, &result.unwrap()));
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(*current);
        assert!(!*old);
    }

    #[tokio::test]
    async fn failed_reconnect_is_reported_and_next_call_can_recover() {
        let old = Arc::new(false);
        let slot = tokio::sync::Mutex::new(old.clone());
        let error = live_connection(&slot, |live| !live, || async { bail!("host key changed") })
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "host key changed");
        assert!(Arc::ptr_eq(&old, &*slot.lock().await));
        let current = live_connection(&slot, |live| !live, || async { Ok(true) })
            .await
            .unwrap();
        let reused = live_connection(
            &slot,
            |live| !live,
            || async { panic!("live connection must not reconnect") },
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&current, &reused));
    }

    #[tokio::test]
    async fn cancelled_reconnect_leaves_the_slot_available() {
        let slot = tokio::sync::Mutex::new(Arc::new(false));
        {
            let attempt = live_connection(
                &slot,
                |live| !live,
                || async { std::future::pending::<Result<bool>>().await },
            );
            tokio::pin!(attempt);
            tokio::select! {
                biased;
                _ = &mut attempt => panic!("reconnect should still be waiting"),
                _ = tokio::task::yield_now() => {}
            }
            assert!(slot.try_lock().is_err());
        }
        assert!(slot.try_lock().is_ok());
        assert!(
            *live_connection(&slot, |live| !live, || async { Ok(true) })
                .await
                .unwrap()
        );
    }

    #[test]
    fn validates_destination_and_cwd() {
        assert!(SshConfig::destination("user@host").is_ok());
        for invalid in ["host", "@host", "user@", "user@bad host"] {
            assert!(SshConfig::destination(invalid).is_err());
        }
        let mut config = SshConfig::destination("user@host").unwrap();
        config.cwd = Some("relative".into());
        assert!(config.validate().is_err());
    }
    #[test]
    fn quotes_shell_metacharacters_as_data() {
        assert_eq!(quote("a'b; $(touch x)\n"), "'a'\\''b; $(touch x)\n'");
    }
    #[tokio::test]
    async fn host_keys_are_strict_including_nonstandard_ports() {
        use russh::client::Handler;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let key = keys::parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ",
        )
        .unwrap();
        let different = keys::parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF",
        )
        .unwrap();
        std::fs::write(&path, "[fixture]:2222 ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ\n").unwrap();
        let mut verify = VerifyHost {
            host: "fixture".into(),
            port: 2222,
            known_hosts: Some(path),
        };
        assert!(verify.check_server_key(&key.clone().into()).await.unwrap());
        assert!(verify.check_server_key(&different.into()).await.is_err());
        verify.port = 22;
        assert!(verify.check_server_key(&key.into()).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn supervisor_exit_timeout_and_eof_lease_are_tested_without_network() {
        use std::process::Stdio;
        let dir = tempfile::tempdir().unwrap();
        for (command, deadline, revoke, expected) in [
            ("printf out; printf err >&2; exit 7", "5", false, 7),
            ("sleep 0.5; touch timeout-leak", "0.1", false, 124),
            ("sleep 0.5; touch lease-leak", "5", true, 125),
        ] {
            let mut child = tokio::process::Command::new("python3")
                .args([
                    "-u",
                    "-c",
                    SUPERVISOR,
                    command,
                    dir.path().to_str().unwrap(),
                    deadline,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mut lease = child.stdin.take();
            if revoke {
                drop(lease.take());
            }
            let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(expected),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if expected == 7 {
                assert_eq!(output.stdout, b"out");
                assert_eq!(output.stderr, b"err");
            }
            drop(lease);
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!dir.path().join("timeout-leak").exists());
        assert!(!dir.path().join("lease-leak").exists());
    }
}
