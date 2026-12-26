//! `GuestService` (`proto/bruh/sandbox/v1/guest.proto`), served on the
//! guest socket with ConnectRPC: Connect, gRPC and gRPC-Web, over h2c or
//! HTTP/1.1.
mod connect;
pub mod files;
pub mod gate;
mod process;
mod pty;

use bruh_sandbox_api::{pb, service::GuestServiceExt};
use connectrpc::{
    ConnectError, ConnectRpcService, InboundStream, RequestContext, Response, ServiceRequest,
    ServiceResult, ServiceStream,
};
use futures_util::{Stream, StreamExt};
pub use gate::Gate;
use std::{
    path::PathBuf,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::mpsc,
    task::JoinSet,
};

pub struct Guest {
    gate: Arc<Gate>,
    fence: bool,
}

/// The connectrpc service every connection is served with.
pub type Service = ConnectRpcService<connectrpc::Router>;

impl Guest {
    pub fn new(gate: Arc<Gate>) -> Arc<Self> {
        Arc::new(Self { gate, fence: true })
    }

    /// Without `Hold` and `Release` (`unimplemented`): for a transport whose
    /// drain fence is owned elsewhere, such as Substrate's checkpoint routes.
    pub fn without_fence(gate: Arc<Gate>) -> Arc<Self> {
        Arc::new(Self { gate, fence: false })
    }

    pub fn router(self: &Arc<Self>) -> connectrpc::Router {
        self.clone().register(connectrpc::Router::new())
    }

    pub fn service(self: &Arc<Self>) -> Service {
        ConnectRpcService::new(self.router())
    }

    fn fence(&self) -> Result<&Gate, ConnectError> {
        if self.fence {
            Ok(&self.gate)
        } else {
            Err(ConnectError::unimplemented(
                "this transport's drain fence is not GuestService Hold/Release",
            ))
        }
    }
}

use bruh_sandbox_api::client::{KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT};

/// The keepalive's timer counts time in steps of at most this. Freezing the
/// whole guest (`runsc pause`, as for a live snapshot) moves its monotonic
/// clock forward by the freeze's length, which must not expire a ping that
/// was in flight when it froze: only the step under way then ends early, so
/// the peer keeps all but one step of the timeout to answer after the thaw.
const KEEPALIVE_STEP: Duration = Duration::from_secs(1);

/// hyper's timer for keepalive: sleeps of [`KEEPALIVE_STEP`]s, each started
/// when the last ends, on Tokio's clock.
#[derive(Clone, Copy)]
struct SteppedTimer;

impl hyper::rt::Timer for SteppedTimer {
    fn sleep(&self, duration: Duration) -> Pin<Box<dyn hyper::rt::Sleep>> {
        let step = duration.min(KEEPALIVE_STEP);
        Box::pin(Stepped {
            remaining: duration - step,
            step: Box::pin(tokio::time::sleep(step)),
        })
    }

    fn sleep_until(&self, deadline: std::time::Instant) -> Pin<Box<dyn hyper::rt::Sleep>> {
        self.sleep(deadline.saturating_duration_since(self.now()))
    }

    fn now(&self) -> std::time::Instant {
        tokio::time::Instant::now().into_std()
    }
}

struct Stepped {
    remaining: Duration,
    step: Pin<Box<tokio::time::Sleep>>,
}

impl std::future::Future for Stepped {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            std::task::ready!(self.step.as_mut().poll(cx));
            if self.remaining.is_zero() {
                return Poll::Ready(());
            }
            let step = self.remaining.min(KEEPALIVE_STEP);
            self.remaining -= step;
            self.step.as_mut().reset(tokio::time::Instant::now() + step);
        }
    }
}

impl hyper::rt::Sleep for Stepped {}

/// Serves one connection (h2c or HTTP/1.1) until the peer closes it.
pub async fn serve_connection<I>(io: I, service: Service)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    builder
        .http2()
        .timer(SteppedTimer)
        .keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT);
    let _ = builder
        .serve_connection(
            hyper_util::rt::TokioIo::new(io),
            hyper_util::service::TowerToHyperService::new(service),
        )
        .await;
}

/// Maps a filesystem or process error to a Connect code.
pub(crate) fn error(error: std::io::Error, context: &str) -> ConnectError {
    use std::io::ErrorKind::*;
    let message = format!("{context}: {error}");
    match error.kind() {
        NotFound => ConnectError::not_found(message),
        PermissionDenied | ReadOnlyFilesystem => ConnectError::permission_denied(message),
        AlreadyExists => ConnectError::already_exists(message),
        InvalidInput | InvalidFilename => ConnectError::invalid_argument(message),
        NotADirectory | IsADirectory | DirectoryNotEmpty | ExecutableFileBusy => {
            ConnectError::failed_precondition(message)
        }
        StorageFull | QuotaExceeded | FileTooLarge => ConnectError::resource_exhausted(message),
        _ => ConnectError::internal(message),
    }
}

pub(crate) fn absolute(path: &str) -> Result<PathBuf, ConnectError> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(ConnectError::invalid_argument(format!(
            "{path:?} is not an absolute path"
        )));
    }
    Ok(path.into())
}

fn events<T: Send + 'static>(
    events: mpsc::Receiver<Result<pb::ProcessEvent, ConnectError>>,
    wrap: fn(pb::ProcessEvent) -> T,
) -> impl Stream<Item = Result<T, ConnectError>> + Send + 'static {
    futures_util::stream::unfold(events, |mut events| async move {
        events.recv().await.map(|event| (event, events))
    })
    .map(move |event| event.map(wrap))
}

// Concrete return types: the generated trait allows any encodable body.
#[allow(refining_impl_trait)]
impl bruh_sandbox_api::service::GuestService for Guest {
    async fn exec(
        &self,
        _ctx: RequestContext,
        mut requests: InboundStream<pb::ExecRequest>,
    ) -> ServiceResult<ServiceStream<pb::ExecResponse>> {
        use pb::__buffa::oneof::exec_request::Input;
        let active = self.gate.admit()?;
        let start = match requests.next().await {
            Some(Ok(request)) => match request.to_owned_message().input {
                Some(Input::Start(start)) => *start,
                _ => {
                    return Err(ConnectError::invalid_argument(
                        "the first Exec request must carry start",
                    ));
                }
            },
            Some(Err(e)) => return Err(e),
            None => return Err(ConnectError::invalid_argument("Exec without start")),
        };
        let process = process::Process::spawn(process::Spec::parse(start, true)?)?;
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(process::supervise(
            process,
            process::Inputs::Exec(requests),
            tx,
            self.gate.clone(),
            active,
        ));
        Ok(Response::stream(events(rx, |event| pb::ExecResponse {
            event: event.into(),
            ..Default::default()
        })))
    }

    async fn run(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pb::RunRequest>,
    ) -> ServiceResult<ServiceStream<pb::RunResponse>> {
        let active = self.gate.admit()?;
        let request = request.to_owned_message();
        let spec = request
            .process
            .into_option()
            .ok_or_else(|| ConnectError::invalid_argument("Run without a process"))?;
        let process = process::Process::spawn(process::Spec::parse(spec, false)?)?;
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(process::supervise(
            process,
            process::Inputs::Run(request.stdin),
            tx,
            self.gate.clone(),
            active,
        ));
        Ok(Response::stream(events(rx, |event| pb::RunResponse {
            event: event.into(),
            ..Default::default()
        })))
    }

    async fn read_file(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pb::ReadFileRequest>,
    ) -> ServiceResult<ServiceStream<pb::ReadFileResponse>> {
        let active = self.gate.admit()?;
        let path = absolute(request.path)?;
        if request.probe_entry {
            let exists = files::blocking(&active, move || match std::fs::symlink_metadata(&path) {
                Ok(_) => Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(error(e, &format!("stat {}", path.display()))),
            })
            .await?;
            let response = pb::ReadFileResponse {
                entry_exists: Some(exists),
                ..Default::default()
            };
            return Ok(Response::stream(futures_util::stream::once(async move {
                let _active = active;
                Ok(response)
            })));
        }
        let chunks = files::read(path, request.offset, request.length, active).await?;
        Ok(Response::stream(futures_util::stream::unfold(
            chunks,
            |mut chunks| async move { chunks.recv().await.map(|chunk| (chunk, chunks)) },
        )))
    }

    async fn write_file(
        &self,
        _ctx: RequestContext,
        requests: InboundStream<pb::WriteFileRequest>,
    ) -> ServiceResult<pb::WriteFileResponse> {
        let active = self.gate.admit()?;
        let bytes_written = files::write(requests, active).await?;
        Response::ok(pb::WriteFileResponse {
            bytes_written,
            ..Default::default()
        })
    }

    async fn make_directory(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pb::MakeDirectoryRequest>,
    ) -> ServiceResult<pb::MakeDirectoryResponse> {
        let active = self.gate.admit()?;
        let path = absolute(request.path)?;
        let parents = request.parents;
        files::blocking(&active, move || files::make_directory(&path, parents)).await?;
        Response::ok(pb::MakeDirectoryResponse::default())
    }

    async fn connect(
        &self,
        _ctx: RequestContext,
        requests: InboundStream<pb::ConnectRequest>,
    ) -> ServiceResult<ServiceStream<pb::ConnectResponse>> {
        let active = self.gate.admit()?;
        let responses = connect::open(requests, self.gate.clone(), active).await?;
        Ok(Response::stream(futures_util::stream::unfold(
            responses,
            |mut responses| async move { responses.recv().await.map(|r| (r, responses)) },
        )))
    }

    async fn get_guest(
        &self,
        _ctx: RequestContext,
        _request: ServiceRequest<'_, pb::GetGuestRequest>,
    ) -> ServiceResult<pb::GetGuestResponse> {
        let (active_calls, hold) = self.gate.status();
        Response::ok(pb::GetGuestResponse {
            version: env!("CARGO_PKG_VERSION").into(),
            active_calls,
            hold_token: hold.unwrap_or_default(),
            read_entry_probe: true,
            ..Default::default()
        })
    }

    async fn hold(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pb::HoldRequest>,
    ) -> ServiceResult<pb::HoldResponse> {
        self.fence()?.hold(request.token)?;
        Response::ok(pb::HoldResponse::default())
    }

    async fn release(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, pb::ReleaseRequest>,
    ) -> ServiceResult<pb::ReleaseResponse> {
        self.fence()?.release(request.token)?;
        Response::ok(pb::ReleaseResponse::default())
    }
}

/// Connections served at once; a further one is closed at once. Each holds a
/// descriptor; calls are bounded separately by [`gate::MAX_ACTIVE`].
pub const MAX_CONNECTIONS: usize = 64;

/// Where [`serve`] takes connections from: the guest's Unix socket, or (in a
/// microVM) a vsock port.
pub trait Incoming {
    fn next(&self) -> impl std::future::Future<Output = std::io::Result<UnixStream>> + Send;
}

impl Incoming for UnixListener {
    async fn next(&self) -> std::io::Result<UnixStream> {
        self.accept().await.map(|(stream, _)| stream)
    }
}

#[cfg(target_os = "linux")]
impl Incoming for crate::vsock::Listener {
    async fn next(&self) -> std::io::Result<UnixStream> {
        self.accept().await
    }
}

/// Serves `GuestService` on `listener` until `shutdown`, then closes every
/// connection, stops running processes and waits until nothing is active
/// (process groups drained, blocking file work returned).
///
/// A failed `accept` (descriptors or memory exhausted for a moment) is not a
/// reason to end every running call: it is logged and retried.
pub async fn serve(
    listener: &impl Incoming,
    gate: Arc<Gate>,
    shutdown: impl std::future::Future<Output = ()>,
) {
    let service = Guest::new(gate.clone()).service();
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.next() => {
                let stream = match accepted {
                    Ok(stream) => stream,
                    Err(error) => {
                        eprintln!("bruh-sandbox-guestd: accept: {error}; retrying");
                        tokio::select! {
                            _ = &mut shutdown => break,
                            _ = tokio::time::sleep(ACCEPT_BACKOFF) => continue,
                        }
                    }
                };
                if connections.len() >= MAX_CONNECTIONS {
                    // Refused by closing: the client sees a connection error.
                    drop(stream);
                    continue;
                }
                connections.spawn(serve_connection(stream, service.clone()));
            }
        }
    }
    gate.stop();
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    gate.idle().await;
}

const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(100);
