//! The client side of `bruh.web.v1.BruhService` on this machine (RFC 0028,
//! RFC 0037): a daemon's Unix socket, or a host in this process over an
//! in-memory pipe, with the same HTTP/2 gRPC framing either way.

use crate::connect::bruh::web::v1::BruhServiceClient;
use crate::pb;
use anyhow::{Context as _, Result, ensure};
use connectrpc::Protocol;
use connectrpc::client::{ClientConfig, Http2Connection, SharedHttp2Connection};
pub use connectrpc::{ConnectError, ErrorCode, ErrorDetail};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::net::UnixStream;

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
const BUFFER: usize = 1024;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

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
pub fn local_config(authority: http::Uri) -> ClientConfig {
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

    /// [`Channel::with_connector`] with a bound on establishing the
    /// connection, for tests of a peer that never answers.
    #[doc(hidden)]
    pub fn with_connector_timeout<C>(connector: C, establishment_timeout: Duration) -> Self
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
