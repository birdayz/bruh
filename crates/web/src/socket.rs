//! Unix socket transport for `bruh.web.v1.BruhService` (RFC 0028).
//!
//! The daemon serves the same `BruhService` on `$XDG_RUNTIME_DIR/bruh/daemon.sock`
//! (or `~/.bruh/run/daemon.sock`) over HTTP/2 (h2c), checking `SO_PEERCRED` on
//! both ends so only our own UID can connect. Standalone session-messaging
//! owners use the same transport on their private per-owner sockets.

use crate::connect::bruh::web::v1::BruhServiceClient;
use crate::proto::bruh::web::v1 as pb;
use anyhow::{Context as _, Result, ensure};
use connectrpc::Protocol;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
pub use connectrpc::{ConnectError, ErrorCode};
use std::future::Future;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};

/// The transport the generated `BruhServiceClient` uses over a Unix socket.
pub type Transport = SharedHttp2Connection;

/// A `Watch` call's stream of updates, as a client reads it.
pub type WatchStream = connectrpc::client::ServerStream<
    <Transport as connectrpc::client::ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchResponseView<'static>,
>;

pub const AUTHORITY: &str = "http://localhost";
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
const BUFFER: usize = 1024;
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Where the daemon listens: `$XDG_RUNTIME_DIR/bruh/daemon.sock` when
/// `XDG_RUNTIME_DIR` is set and absolute, else `~/.bruh/run/daemon.sock`.
pub fn default_socket_path() -> PathBuf {
    socket_path_from(
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
}

fn socket_path_from(runtime: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    match runtime.filter(|dir| dir.is_absolute()) {
        Some(runtime) => runtime.join("bruh").join("daemon.sock"),
        None => home
            .unwrap_or_else(|| PathBuf::from("/"))
            .join(".bruh")
            .join("run")
            .join("daemon.sock"),
    }
}

/// Where an attaching client looks when it is given no `--socket`: the
/// default path, unless nothing answers there and the home fallback
/// (`~/.bruh/run/daemon.sock`) does. A system service (`bruh service install
/// --system`) has no `XDG_RUNTIME_DIR` and listens on the fallback.
pub fn discover_socket_path() -> PathBuf {
    discover_socket_path_from(
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
        |path| probe(path).unwrap_or(false),
    )
}

fn discover_socket_path_from(
    runtime: Option<PathBuf>,
    home: Option<PathBuf>,
    answers: impl Fn(&Path) -> bool,
) -> PathBuf {
    let primary = socket_path_from(runtime, home.clone());
    let fallback = socket_path_from(None, home);
    if primary != fallback && !answers(&primary) && answers(&fallback) {
        fallback
    } else {
        primary
    }
}

/// Create the socket's directory, its ancestors as needed, with mode `0700`.
/// Refuses a directory that is a symlink or owned by another UID; one of ours
/// that others can enter is tightened to `0700`.
pub fn prepare_socket_dir(socket: &Path) -> Result<()> {
    let dir = socket
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .with_context(|| format!("socket path {} has no directory", socket.display()))?;
    if let Some(ancestors) = dir.parent() {
        std::fs::create_dir_all(ancestors)
            .with_context(|| format!("create {}", ancestors.display()))?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error).with_context(|| format!("create {}", dir.display())),
    }
    let metadata =
        std::fs::symlink_metadata(dir).with_context(|| format!("inspect {}", dir.display()))?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "refusing the socket directory {}: it is a symlink",
        dir.display()
    );
    ensure!(
        metadata.is_dir(),
        "refusing the socket directory {}: it is not a directory",
        dir.display()
    );
    let uid = unsafe { libc::geteuid() };
    ensure!(
        metadata.uid() == uid,
        "refusing the socket directory {}: it is owned by UID {}, not {uid}",
        dir.display(),
        metadata.uid()
    );
    if metadata.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("restrict {}", dir.display()))?;
    }
    Ok(())
}

/// Connect to the bruh Unix service at `path`, refusing a peer whose UID is not our own
/// effective UID.
pub async fn connect(path: &Path) -> Result<UnixStream> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connect to the bruh service at {}", path.display()))?;
    let peer = stream
        .peer_cred()
        .context("read the Unix service socket's peer credentials")?;
    let ours = unsafe { libc::geteuid() };
    let uid = peer.uid();
    ensure!(
        uid == ours,
        "{} is served by UID {uid}, not by us (UID {ours}); refusing to talk to it as a bruh service",
        path.display()
    );
    Ok(stream)
}

/// Probe discovery without taking an owner lease or waiting for the accept loop.
/// Resource pressure is an error, not proof that a live owner disappeared.
pub(crate) fn probe(path: &Path) -> Result<bool> {
    probe_with_peer_uid(path, peer_uid)
}

#[cfg(test)]
pub(crate) fn probe_with_uid(path: &Path, uid: libc::uid_t) -> Result<bool> {
    probe_with_peer_uid(path, |_| Ok(uid))
}

fn probe_with_peer_uid(
    path: &Path,
    read_peer_uid: impl FnOnce(&socket2::Socket) -> std::io::Result<libc::uid_t>,
) -> Result<bool> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    match socket.connect(&socket2::SockAddr::unix(path)?) {
        Ok(()) => {
            let uid = read_peer_uid(&socket)?;
            let ours = unsafe { libc::geteuid() };
            ensure!(
                uid == ours,
                "messaging socket is served by UID {uid}, not {ours}"
            );
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error).context("messaging owner liveness could not be confirmed"),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_uid(socket: &socket2::Socket) -> std::io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd as _;
    let mut credentials: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of_val(&credentials) as libc::socklen_t;
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if length as usize != std::mem::size_of_val(&credentials) {
        return Err(std::io::Error::other("invalid peer credential size"));
    }
    Ok(credentials.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid(socket: &socket2::Socket) -> std::io::Result<libc::uid_t> {
    use std::os::fd::AsRawFd as _;
    let (mut uid, mut gid) = (0, 0);
    if unsafe { libc::getpeereid(socket.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
)))]
fn peer_uid(_: &socket2::Socket) -> std::io::Result<libc::uid_t> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "messaging peer credentials are unavailable on this platform",
    ))
}

/// Bind a bruh Unix-service socket at `path` with mode `0600`.
pub fn bind(path: &Path) -> Result<UnixListener> {
    prepare_socket_dir(path)?;
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        ensure!(
            metadata.file_type().is_socket(),
            "refusing to replace {}: it is not a socket",
            path.display()
        );
        let ours = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == ours,
            "refusing to replace {}: it is owned by UID {}, not {ours}",
            path.display(),
            metadata.uid()
        );
        // Only connection refusal proves this is stale. Permission or resource
        // failures must not unlink a socket that may still have a live owner.
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => anyhow::bail!("another bruh service is listening on {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            Err(error) => return Err(error).with_context(|| format!("probe {}", path.display())),
        }
        std::fs::remove_file(path)
            .with_context(|| format!("remove stale socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restrict {}", path.display()))?;
    Ok(listener)
}

/// Retry accept errors without spinning; shutdown interrupts accept and backoff.
async fn accept_with_backoff<T, A, F>(
    mut accept: A,
    shutdown: impl Future<Output = ()>,
) -> Option<T>
where
    A: FnMut() -> F,
    F: Future<Output = std::io::Result<T>>,
{
    tokio::select! {
        biased;
        _ = shutdown => None,
        accepted = async {
            loop {
                match accept().await {
                    Ok(accepted) => return accepted,
                    Err(error) => {
                        eprintln!(
                            "bruh service: Unix socket accept failed: {error}; retrying in {} ms",
                            ACCEPT_RETRY_DELAY.as_millis(),
                        );
                        tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                    }
                }
            }
        } => Some(accepted),
    }
}

/// Serve `service` over HTTP/2 (h2c) on `listener` until `shutdown` resolves.
/// Connections from another UID are dropped before reading a byte.
pub async fn serve_unix<S, B>(
    listener: UnixListener,
    service: S,
    shutdown: impl Future<Output = ()>,
) -> Result<()>
where
    S: tower::Service<http::Request<hyper::body::Incoming>, Response = http::Response<B>>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    S::Error: Into<BoxError>,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let ours = unsafe { libc::geteuid() };
    let stop = tokio_util::sync::CancellationToken::new();
    let mut connections = tokio::task::JoinSet::new();
    tokio::pin!(shutdown);
    'serving: loop {
        // Keep this future alive while reaping connections, so their completion
        // cannot reset an in-progress accept backoff.
        let accepting = accept_with_backoff(|| listener.accept(), &mut shutdown);
        tokio::pin!(accepting);
        let (stream, _) = loop {
            tokio::select! {
                Some(_) = connections.join_next(), if !connections.is_empty() => {}
                accepted = &mut accepting => match accepted {
                    Some(accepted) => break accepted,
                    None => break 'serving,
                },
            }
        };
        if !stream.peer_cred().is_ok_and(|cred| cred.uid() == ours) {
            continue;
        }
        connections.spawn(serve_connection(
            stream,
            service.clone(),
            stop.clone(),
            true,
        ));
    }
    stop.cancel();
    while connections.join_next().await.is_some() {}
    Ok(())
}

/// Serve `service` over HTTP/2 (h2c) on one connected stream, a Unix
/// socket's or an in-memory pipe's (RFC 0037), until the peer goes or `stop`
/// is cancelled; then in-flight calls get [`SHUTDOWN_GRACE`]. `keepalive`
/// pings the peer to notice one that vanished; an in-memory peer is this
/// process and cannot.
pub async fn serve_connection<S, B, I>(
    stream: I,
    service: S,
    stop: tokio_util::sync::CancellationToken,
    keepalive: bool,
) where
    S: tower::Service<http::Request<hyper::body::Incoming>, Response = http::Response<B>>
        + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
    S::Error: Into<BoxError>,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let service = hyper_util::service::TowerToHyperService::new(service);
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    let mut http2 = builder.http2();
    http2.timer(hyper_util::rt::TokioTimer::new());
    if keepalive {
        http2
            .keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT);
    }
    let io = hyper_util::rt::TokioIo::new(stream);
    let conn = builder.serve_connection(io, service);
    tokio::pin!(conn);
    tokio::select! {
        _ = &mut conn => {}
        _ = stop.cancelled() => {
            conn.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, &mut conn).await;
        }
    }
}

/// How much one direction of an in-memory connection holds before its
/// writer waits for the reader (RFC 0037): backpressure as a socket's buffer
/// gives it, sized like one.
pub const IN_MEMORY_BUFFER: usize = 256 * 1024;

/// gRPC over a socket on this machine. Accepting no compression keeps the
/// daemon from gzipping every update and transcript page for a peer that is
/// a memory copy away, and this end from inflating them.
///
/// The transcript window never splits an entry, so one tool result carrying
/// many screenshots can make a snapshot far larger than connectrpc's 4 MiB
/// default; the peer is our own daemon, so the limits only stop runaway sizes.
fn local_config(authority: http::Uri) -> ClientConfig {
    ClientConfig::new(authority)
        .with_protocol(Protocol::Grpc)
        .with_compression(connectrpc::CompressionRegistry::new())
        .with_default_max_message_size(LOCAL_MAX_MESSAGE)
        .with_default_element_memory_limit(LOCAL_MAX_MESSAGE)
}

const LOCAL_MAX_MESSAGE: usize = 256 * 1024 * 1024;

#[derive(Clone)]
pub struct Channel {
    transport: Transport,
    config: ClientConfig,
}

#[cfg(test)]
#[path = "socket_tests.rs"]
mod tests;

impl Channel {
    /// A bruh Unix-service socket. Must be called within a Tokio runtime.
    pub fn unix(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let connector = tower::service_fn(move |_uri: http::Uri| {
            let path = path.clone();
            async move {
                connect(&path)
                    .await
                    .map(hyper_util::rt::TokioIo::new)
                    .map_err(|error| -> BoxError { error.into() })
            }
        });
        Self::with_connector(connector)
    }

    pub fn with_connector<C>(connector: C) -> Self
    where
        C: tower::Service<http::Uri> + Send + 'static,
        C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
        C::Error: Into<BoxError>,
        C::Future: Send + 'static,
    {
        let authority: http::Uri = AUTHORITY.parse().expect("static authority");
        let connection = Http2Connection::builder()
            .keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .lazy_with_connector(connector, authority.clone());
        Self {
            transport: connection.shared(BUFFER),
            config: local_config(authority),
        }
    }

    /// A connection to a host in this process (RFC 0037): the same framing,
    /// without keepalive pings, since the peer cannot vanish on its own.
    pub fn in_memory<C>(connector: C) -> Self
    where
        C: tower::Service<http::Uri> + Send + 'static,
        C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
        C::Error: Into<BoxError>,
        C::Future: Send + 'static,
    {
        let authority: http::Uri = AUTHORITY.parse().expect("static authority");
        let connection =
            Http2Connection::builder().lazy_with_connector(connector, authority.clone());
        Self {
            transport: connection.shared(BUFFER),
            config: local_config(authority),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_connector_timeout<C>(connector: C, establishment_timeout: Duration) -> Self
    where
        C: tower::Service<http::Uri> + Send + 'static,
        C::Response: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
        C::Error: Into<BoxError>,
        C::Future: Send + 'static,
    {
        let authority: http::Uri = AUTHORITY.parse().expect("static authority");
        let connection = Http2Connection::builder()
            .keep_alive_interval(KEEPALIVE_INTERVAL)
            .keep_alive_timeout(KEEPALIVE_TIMEOUT)
            .keep_alive_while_idle(true)
            .establishment_timeout(establishment_timeout)
            .lazy_with_connector(connector, authority.clone());
        Self {
            transport: connection.shared(BUFFER),
            config: local_config(authority),
        }
    }

    pub fn client(&self) -> BruhServiceClient<Transport> {
        BruhServiceClient::new(self.transport.clone(), self.config.clone())
    }
}
