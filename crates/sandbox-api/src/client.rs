//! Connections to a host or guest. A [`Channel`] is one HTTP/2 connection,
//! opened lazily on the first call and multiplexing every call made through
//! the clients it hands out; cloning it shares the connection.

use crate::service::{
    GuestServiceClient, HostServiceClient, OperationServiceClient, SandboxServiceClient,
    SnapshotServiceClient,
};
use anyhow::{Context, Result};
use connectrpc::Protocol;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// The transport every generated client here is built on.
pub type Transport = SharedHttp2Connection;

/// How often an HTTP/2 connection pings its peer, idle or not.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
/// How long a ping may go unanswered before the connection is given up.
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Requests waiting for the connection's worker before callers back off.
const BUFFER: usize = 1024;

#[derive(Clone)]
pub struct Channel {
    transport: Transport,
    config: ClientConfig,
}

impl Channel {
    /// A host's socket. Refuses a peer that is not root: a host runs as root,
    /// and a socket bound by anyone else at that path is not one.
    /// Must be called within a Tokio runtime.
    pub fn host(path: impl Into<PathBuf>) -> Self {
        Self::unix(path.into(), true)
    }

    /// A guest's socket. The guest runs as the sandbox's workload user, so
    /// its owner is not checked. Must be called within a Tokio runtime.
    pub fn guest(path: impl Into<PathBuf>) -> Self {
        Self::unix(path.into(), false)
    }

    /// Any byte stream: a bridge into a guest, an in-memory pipe in tests, a
    /// TLS stream. Must be called within a Tokio runtime.
    pub fn with_connector<C>(connector: C) -> Self
    where
        C: tower::Service<http::Uri> + Send + 'static,
        C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
        C::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        C::Future: Send + 'static,
    {
        Self::with_connector_keepalive(connector, KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT)
    }

    /// [`Channel::with_connector`] with other keepalive timings; tests use
    /// short ones. A ping unanswered for `timeout` fails the connection and
    /// its calls, so a bridge into a guest that is frozen on purpose (a paused
    /// snapshot) needs a `timeout` above the longest freeze.
    pub fn with_connector_keepalive<C>(connector: C, interval: Duration, timeout: Duration) -> Self
    where
        C: tower::Service<http::Uri> + Send + 'static,
        C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
        C::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        C::Future: Send + 'static,
    {
        let authority: http::Uri = crate::AUTHORITY.parse().expect("static authority");
        // Keepalive pings find a peer that stopped answering without closing
        // (a sleeping laptop under ssh://, a lost network, a dead bridge):
        // the connection then fails, its calls with it, and the next call
        // opens a new one.
        let connection = Http2Connection::builder()
            .keep_alive_interval(interval)
            .keep_alive_timeout(timeout)
            .keep_alive_while_idle(true)
            .lazy_with_connector(connector, authority.clone());
        Self {
            transport: connection.shared(BUFFER),
            config: ClientConfig::new(authority).with_protocol(Protocol::Grpc),
        }
    }

    /// A host as an [`Endpoint`] names it: its socket, or a machine reached
    /// over SSH (see [`Channel::ssh`]). `remote_command` is the program run
    /// there; `None` means [`DEFAULT_REMOTE_COMMAND`].
    /// Must be called within a Tokio runtime.
    pub fn connect(endpoint: &Endpoint, remote_command: Option<&str>) -> Self {
        match endpoint {
            Endpoint::Unix(path) => Self::host(path.clone()),
            Endpoint::Ssh { user, host, port } => Self::ssh(
                user.as_deref(),
                host,
                *port,
                remote_command.unwrap_or(DEFAULT_REMOTE_COMMAND),
            ),
        }
    }

    /// A host on another machine: each connection runs
    /// `ssh -o BatchMode=yes -o ServerAliveInterval=15 -o ServerAliveCountMax=3
    /// -T -e none [-p PORT] -- [USER@]HOST 'REMOTE_COMMAND dial-stdio'` (see
    /// [`ssh_args`]) and speaks HTTP/2 over its stdin and stdout. The user's SSH
    /// configuration, agent and `known_hosts` apply; nothing is prompted for.
    /// What ssh prints on stderr becomes the connection's error. The ssh
    /// process group is killed when the connection drops.
    /// Must be called within a Tokio runtime.
    pub fn ssh(user: Option<&str>, host: &str, port: Option<u16>, remote_command: &str) -> Self {
        let args = ssh_args(user, host, port, remote_command);
        Self::with_connector(tower::service_fn(move |_: http::Uri| {
            let args = args.clone();
            async move {
                SshStream::spawn(&args)
                    .map(hyper_util::rt::TokioIo::new)
                    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> { error.into() })
            }
        }))
    }

    fn unix(path: PathBuf, require_root: bool) -> Self {
        Self::with_connector(tower::service_fn(move |_: http::Uri| {
            let path = path.clone();
            async move { connect_unix(&path, require_root).await }
        }))
    }

    pub fn hosts(&self) -> HostServiceClient<Transport> {
        HostServiceClient::new(self.transport.clone(), self.config.clone())
    }

    pub fn sandboxes(&self) -> SandboxServiceClient<Transport> {
        SandboxServiceClient::new(self.transport.clone(), self.config.clone())
    }

    pub fn snapshots(&self) -> SnapshotServiceClient<Transport> {
        SnapshotServiceClient::new(self.transport.clone(), self.config.clone())
    }

    pub fn operations(&self) -> OperationServiceClient<Transport> {
        OperationServiceClient::new(self.transport.clone(), self.config.clone())
    }

    /// The `GuestService` of this channel's peer: a guest, when the channel is
    /// connected to one directly.
    pub fn guest_service(&self) -> GuestServiceClient<Transport> {
        GuestServiceClient::new(self.transport.clone(), self.config.clone())
    }

    /// A host's `GuestService` proxy, routed to one sandbox (an ID or name).
    pub fn sandbox_guest(&self, sandbox: &str) -> GuestServiceClient<Transport> {
        let config = self
            .config
            .clone()
            .with_default_header(crate::SANDBOX_HEADER, sandbox);
        GuestServiceClient::new(self.transport.clone(), config)
    }
}

/// Connect to a host's socket on this machine, refusing a peer that is not
/// root. What `bruh sandbox dial-stdio` relays.
pub async fn host_stream(path: &std::path::Path) -> Result<tokio::net::UnixStream> {
    connect_unix(path, true)
        .await
        .map(|io| io.into_inner())
        .map_err(|error| anyhow::anyhow!(error))
}

async fn connect_unix(
    path: &std::path::Path,
    require_root: bool,
) -> Result<hyper_util::rt::TokioIo<tokio::net::UnixStream>, Box<dyn std::error::Error + Send + Sync>>
{
    let stream = tokio::net::UnixStream::connect(path)
        .await
        .with_context(|| format!("connect to {}", path.display()))?;
    if require_root {
        let uid = stream
            .peer_cred()
            .context("read socket peer credentials")?
            .uid();
        if uid != 0 {
            return Err(anyhow::anyhow!(
                "{} is served by UID {uid}, not root; refusing to talk to it as a sandbox host",
                path.display()
            )
            .into());
        }
    }
    Ok(hyper_util::rt::TokioIo::new(stream))
}

/// Parse `unix:///path` or a bare absolute path.
pub fn socket_path(endpoint: &str) -> Result<PathBuf> {
    let path = endpoint.strip_prefix("unix://").unwrap_or(endpoint);
    anyhow::ensure!(
        path.starts_with('/') && !path.contains('\0'),
        "expected an absolute Unix socket path or unix:///path, got {endpoint:?}"
    );
    Ok(path.into())
}

/// The program `Channel::ssh` runs on the remote machine, followed by
/// `dial-stdio`.
pub const DEFAULT_REMOTE_COMMAND: &str = "bruh sandbox";

/// Where a host is: its Unix socket, or a machine reached over SSH whose
/// `bruh sandbox dial-stdio` relays to the socket there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    Ssh {
        user: Option<String>,
        host: String,
        port: Option<u16>,
    },
}

impl Endpoint {
    /// `/abs/path`, `unix:///abs/path` or `ssh://[user@]host[:port]`.
    pub fn parse(endpoint: &str) -> Result<Self> {
        let Some(rest) = endpoint.strip_prefix("ssh://") else {
            return socket_path(endpoint).map(Self::Unix);
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (user, authority) = match rest.rsplit_once('@') {
            Some((user, authority)) => (Some(user), authority),
            None => (None, rest),
        };
        let (host, port) = match authority.strip_prefix('[') {
            // [v6]:port
            Some(bracketed) => {
                let (host, after) = bracketed
                    .split_once(']')
                    .with_context(|| format!("unclosed [ in {endpoint:?}"))?;
                let port = match after {
                    "" => None,
                    after => Some(
                        after
                            .strip_prefix(':')
                            .with_context(|| format!("expected :PORT after ] in {endpoint:?}"))?,
                    ),
                };
                (host, port)
            }
            None => match authority.rsplit_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            },
        };
        let port = port
            .map(|port| {
                port.parse::<u16>()
                    .ok()
                    .filter(|&port| port != 0)
                    .with_context(|| format!("bad port {port:?} in {endpoint:?}"))
            })
            .transpose()?;
        let valid = |part: &str| {
            !part.is_empty()
                && !part.starts_with('-')
                && !part
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control() || "/@\\'\"`$;&|<>".contains(c))
        };
        anyhow::ensure!(valid(host), "bad host {host:?} in {endpoint:?}");
        if let Some(user) = user {
            anyhow::ensure!(valid(user), "bad user {user:?} in {endpoint:?}");
        }
        Ok(Self::Ssh {
            user: user.map(str::to_string),
            host: host.to_string(),
            port,
        })
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(path) => write!(f, "{}", path.display()),
            Endpoint::Ssh { user, host, port } => {
                write!(f, "ssh://")?;
                if let Some(user) = user {
                    write!(f, "{user}@")?;
                }
                if host.contains(':') {
                    write!(f, "[{host}]")?;
                } else {
                    write!(f, "{host}")?;
                }
                if let Some(port) = port {
                    write!(f, ":{port}")?;
                }
                Ok(())
            }
        }
    }
}

/// The arguments of the `ssh` that [`Channel::ssh`] runs for each connection.
/// The remote command is one argument: the remote shell splits it, so it may
/// be a path or carry a prefix such as `sudo -n`.
pub fn ssh_args(
    user: Option<&str>,
    host: &str,
    port: Option<u16>,
    remote_command: &str,
) -> Vec<String> {
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        // ssh's own liveness check, below the HTTP/2 pings.
        "-o".to_string(),
        "ServerAliveInterval=15".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-T".to_string(),
        "-e".to_string(),
        "none".to_string(),
    ];
    if let Some(port) = port {
        args.extend(["-p".to_string(), port.to_string()]);
    }
    args.push("--".into());
    args.push(match user {
        Some(user) => format!("{user}@{host}"),
        None => host.to_string(),
    });
    args.push(format!("{remote_command} dial-stdio"));
    args
}

/// stderr kept from ssh for the error message.
const STDERR_LIMIT: usize = 4096;

/// One ssh process's stdout and stdin as a byte stream. When its stdout ends
/// with something on stderr, reading fails with that text instead of a clean
/// end, so "Permission denied" or "Host key verification failed" reaches the
/// caller. Dropping it kills the process group.
pub struct SshStream {
    stdout: tokio::process::ChildStdout,
    /// `None` once shut down: closing the pipe is ssh's end of file.
    stdin: Option<tokio::process::ChildStdin>,
    child: tokio::process::Child,
    stderr: Arc<Mutex<StderrState>>,
}

#[derive(Default)]
struct StderrState {
    text: Vec<u8>,
    done: bool,
    waker: Option<std::task::Waker>,
}

impl SshStream {
    /// Start `ssh ARGS`. Must be called within a Tokio runtime.
    pub fn spawn(args: &[String]) -> Result<Self> {
        Self::spawn_program("ssh", args)
    }

    /// Start any program; tests use a stand-in for ssh.
    pub fn spawn_program(program: &str, args: &[String]) -> Result<Self> {
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("run {program}"))?;
        let stdout = child.stdout.take().context("ssh stdout")?;
        let stdin = child.stdin.take().context("ssh stdin")?;
        let mut stderr_pipe = child.stderr.take().context("ssh stderr")?;
        let stderr = Arc::new(Mutex::new(StderrState::default()));
        let state = stderr.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let mut buffer = [0u8; 1024];
            loop {
                match stderr_pipe.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut state = state.lock().unwrap();
                        let room = STDERR_LIMIT.saturating_sub(state.text.len());
                        state.text.extend_from_slice(&buffer[..n.min(room)]);
                    }
                }
            }
            let mut state = state.lock().unwrap();
            state.done = true;
            if let Some(waker) = state.waker.take() {
                waker.wake();
            }
        });
        Ok(Self {
            stdout,
            stdin: Some(stdin),
            child,
            stderr,
        })
    }
}

impl Drop for SshStream {
    fn drop(&mut self) {
        if let Some(pid) = self.child.id() {
            // The group ssh leads: ssh and anything it started (ProxyCommand).
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
}

impl AsyncRead for SshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.stdout).poll_read(cx, buf) {
            Poll::Ready(Ok(())) if buf.filled().len() == before => {
                // End of stdout: wait for stderr to be complete, then report it.
                let mut state = self.stderr.lock().unwrap();
                if !state.done {
                    state.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                let text = String::from_utf8_lossy(&state.text).trim().to_string();
                if text.is_empty() {
                    Poll::Ready(Ok(()))
                } else {
                    // ssh prefixes some messages itself.
                    let text = text.strip_prefix("ssh: ").unwrap_or(&text);
                    Poll::Ready(Err(std::io::Error::other(format!("ssh: {text}"))))
                }
            }
            other => other,
        }
    }
}

impl AsyncWrite for SshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_write(cx, buf),
            None => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        match self.stdin.as_mut() {
            Some(stdin) => Pin::new(stdin).poll_flush(cx),
            None => Poll::Ready(Ok(())),
        }
    }
    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        if let Some(stdin) = self.stdin.as_mut() {
            std::task::ready!(Pin::new(stdin).poll_flush(cx))?;
        }
        self.stdin = None;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod tests;
