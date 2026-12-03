//! The host's ConnectRPC surface on its Unix socket: `HostService`,
//! `SandboxService`, `SnapshotService`, `OperationService`, and the
//! `GuestService` proxy. Mutations persist desired intent and enqueue controller
//! keys; slow work uses independent worker forks and per-sandbox effect locks.
//! Proxied guest calls are admitted by [`Gates`] and never take catalog authority.

use crate::controller::Controller;
use crate::error::to_connect;
use crate::guest::{Admission, Gates};
use crate::host::{Host, HostConfig, Intent};
use crate::records::Spec;
use anyhow::{Context, Result, ensure};
use bruh_sandbox_api::pb;
use bruh_sandbox_api::service::{
    GuestService, GuestServiceExt, HostService, HostServiceExt, OperationService,
    OperationServiceExt, SandboxService, SandboxServiceExt, SnapshotService, SnapshotServiceExt,
};
use connectrpc::client::CallOptions;
use connectrpc::{
    ConnectError, ConnectRpcService, InboundStream, RequestContext, Response, Router,
    ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::{fs, sync::Arc, time::Duration};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::task::JoinSet;

/// Concurrent client connections.
const CONNECTIONS: usize = 256;
/// How long shutdown waits for the operation in flight and for recovery.
const SHUTDOWN: Duration = Duration::from_secs(45);
/// How often the FULL networking firewall is checked between launches.
const FIREWALL_CHECK: Duration = Duration::from_secs(30);
use bruh_sandbox_api::client::{KEEPALIVE_INTERVAL, KEEPALIVE_TIMEOUT};

fn failure(error: anyhow::Error) -> ConnectError {
    to_connect(&error)
}

/// Host services, sharing one engine.
pub struct HostApi {
    host: Arc<Mutex<Host>>,
    controller: Arc<Controller>,
    operations: Arc<RwLock<()>>,
}

impl HostApi {
    pub fn new(host: Arc<Mutex<Host>>) -> Self {
        let controller = Controller::start(host.clone());
        Self {
            host,
            controller,
            operations: Arc::default(),
        }
    }

    /// Service-owned work survives a caller disconnect. The shared Host is
    /// locked only to fork its catalog connection/dependencies, never across
    /// external work. A lifetime lease lets shutdown drain even detached
    /// provisioning and snapshots before it tears down runtime ownership.
    async fn run<T, F>(&self, work: F) -> Result<T, ConnectError>
    where
        T: Send + 'static,
        F: for<'a> FnOnce(&'a mut Host) -> BoxFuture<'a, anyhow::Result<T>> + Send + 'static,
    {
        let host = self.host.clone();
        let operations = self.operations.clone();
        tokio::spawn(async move {
            let _owned_work = operations.read_owned().await;
            let mut worker = host.lock().await.fork()?;
            if worker.closing().load(std::sync::atomic::Ordering::SeqCst) {
                return Err(crate::error::fault(
                    crate::error::Code::Unavailable,
                    "host is shutting down",
                ));
            }
            work(&mut worker).await
        })
        .await
        .map_err(|error| ConnectError::internal(format!("host operation failed: {error}")))?
        .map_err(failure)
    }
}

/// Stop controller workers and drain service-owned work before recovering
/// runtime ownership. The service's shared Host mutex is held only to fork;
/// recovery uses an independent connection after every operation lease ends.
async fn drain_and_recover(
    host: &Mutex<Host>,
    controller: &Controller,
    operations: &RwLock<()>,
) -> Result<()> {
    controller.shutdown().await;
    let _drained = operations.write().await;
    let mut worker = host.lock().await.fork()?;
    worker.recover().await
}

fn intent(
    sandbox_id: String,
    name: String,
    labels: impl IntoIterator<Item = (String, String)>,
    spec: Option<&pb::SandboxSpec>,
    execution: pb::SandboxExecution,
) -> Result<Intent, ConnectError> {
    if let Some(spec) = spec {
        let requested = spec.execution.to_i32();
        if requested != 0 && requested != execution as i32 {
            return Err(ConnectError::invalid_argument(
                "spec.execution conflicts with this RPC's execution target",
            ));
        }
    }
    Ok(Intent {
        sandbox_id,
        name,
        labels: labels.into_iter().collect(),
        spec: Spec::from_pb(spec).map_err(failure)?,
    })
}

#[allow(refining_impl_trait)]
impl HostService for HostApi {
    async fn get_host(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetHostRequest>,
    ) -> ServiceResult<pb::GetHostResponse> {
        let check = request.to_owned_message().check;
        // The full check creates and deletes probe subvolumes.
        let host = self.run(move |host| Box::pin(host.get_host(check))).await?;
        Response::ok(pb::GetHostResponse {
            host: buffa::MessageField::some(host),
            ..Default::default()
        })
    }

    async fn top(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::TopRequest>,
    ) -> ServiceResult<pb::TopResponse> {
        let sandbox = request.to_owned_message().sandbox;
        let response = self.host.lock().await.top(&sandbox).map_err(failure)?;
        Response::ok(response)
    }
}

#[allow(refining_impl_trait)]
impl SandboxService for HostApi {
    async fn reserve_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReserveSandboxRequest>,
    ) -> ServiceResult<pb::ReserveSandboxResponse> {
        let r = request.to_owned_message();
        let intent = intent(
            r.sandbox_id,
            r.name,
            r.labels,
            r.spec.as_option(),
            pb::SandboxExecution::SANDBOX_EXECUTION_RESERVED,
        )?;
        let sandbox = self.run(move |host| Box::pin(host.reserve(intent))).await?;
        Response::ok(pb::ReserveSandboxResponse {
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }

    async fn create_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateSandboxRequest>,
    ) -> ServiceResult<pb::CreateSandboxResponse> {
        let r = request.to_owned_message();
        let intent = intent(
            r.sandbox_id,
            r.name,
            r.labels,
            r.spec.as_option(),
            pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING,
        )?;
        let sandbox = self.run(move |host| Box::pin(host.create(intent))).await?;
        self.controller.enqueue(sandbox.id.clone());
        let operation = self
            .host
            .lock()
            .await
            .operation(&crate::host::operation_id("create", &sandbox.id))
            .map_err(failure)?;
        Response::ok(pb::CreateSandboxResponse {
            operation: buffa::MessageField::some(operation),
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }

    async fn get_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetSandboxRequest>,
    ) -> ServiceResult<pb::GetSandboxResponse> {
        let sandbox = self
            .host
            .lock()
            .await
            .get(request.sandbox)
            .map_err(failure)?;
        Response::ok(pb::GetSandboxResponse {
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }

    async fn list_sandboxes(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListSandboxesRequest>,
    ) -> ServiceResult<pb::ListSandboxesResponse> {
        let r = request.to_owned_message();
        let labels = r.labels.into_iter().collect();
        let sandboxes = self
            .host
            .lock()
            .await
            .list(&labels, r.show_deleted)
            .map_err(failure)?;
        Response::ok(pb::ListSandboxesResponse {
            sandboxes,
            ..Default::default()
        })
    }

    async fn delete_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DeleteSandboxRequest>,
    ) -> ServiceResult<pb::DeleteSandboxResponse> {
        let value = request.sandbox.to_owned();
        let sandbox = self
            .run(move |host| {
                Box::pin(async move {
                    let sandbox = host.get(&value)?;
                    host.delete(&sandbox.id).await?;
                    Ok(sandbox)
                })
            })
            .await?;
        self.controller.enqueue(sandbox.id.clone());
        let operation = self
            .host
            .lock()
            .await
            .operation(&crate::host::operation_id("delete", &sandbox.id))
            .map_err(failure)?;
        Response::ok(pb::DeleteSandboxResponse {
            operation: buffa::MessageField::some(operation),
            ..Default::default()
        })
    }

    async fn pause_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::PauseSandboxRequest>,
    ) -> ServiceResult<pb::PauseSandboxResponse> {
        let r = request.to_owned_message();
        let (sandbox, operation) = self
            .lifecycle("pause", &r.sandbox, &r.request_id, r.expected_revision)
            .await?;
        Response::ok(pb::PauseSandboxResponse {
            operation: buffa::MessageField::some(operation),
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }

    async fn start_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StartSandboxRequest>,
    ) -> ServiceResult<pb::StartSandboxResponse> {
        let r = request.to_owned_message();
        let (sandbox, operation) = self
            .lifecycle("start", &r.sandbox, &r.request_id, r.expected_revision)
            .await?;
        Response::ok(pb::StartSandboxResponse {
            operation: buffa::MessageField::some(operation),
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }

    async fn suspend_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SuspendSandboxRequest>,
    ) -> ServiceResult<pb::SuspendSandboxResponse> {
        let r = request.to_owned_message();
        // Memory suspension: runtimes that can save memory (Firecracker);
        // the host refuses the others with `unimplemented`.
        let action = match r.mode.as_known() {
            Some(
                pb::SuspendMode::SUSPEND_MODE_UNSPECIFIED
                | pb::SuspendMode::SUSPEND_MODE_FILESYSTEM,
            ) => "suspend",
            Some(pb::SuspendMode::SUSPEND_MODE_MEMORY) => "suspend-memory",
            _ => return Err(ConnectError::invalid_argument("unknown suspend mode")),
        };
        let (sandbox, operation) = self
            .lifecycle(action, &r.sandbox, &r.request_id, r.expected_revision)
            .await?;
        Response::ok(pb::SuspendSandboxResponse {
            operation: buffa::MessageField::some(operation),
            sandbox: buffa::MessageField::some(sandbox),
            ..Default::default()
        })
    }
}

impl HostApi {
    async fn lifecycle(
        &self,
        action: &str,
        sandbox: &str,
        request_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<(pb::Sandbox, pb::Operation), ConnectError> {
        let (action, sandbox) = (action.to_owned(), sandbox.to_owned());
        let request_id = if request_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            request_id.to_owned()
        };
        let op = request_id.clone();
        let sandbox = self
            .run(move |host| {
                Box::pin(async move {
                    host.lifecycle(&action, &sandbox, &request_id, expected_revision)
                        .await
                })
            })
            .await?;
        self.controller.enqueue(sandbox.id.clone());
        let operation = self.host.lock().await.operation(&op).map_err(failure)?;
        Ok((sandbox, operation))
    }
}

#[allow(refining_impl_trait)]
impl SnapshotService for HostApi {
    async fn create_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateSnapshotRequest>,
    ) -> ServiceResult<pb::CreateSnapshotResponse> {
        let r = request.to_owned_message();
        let controller = self.controller.clone();
        let snapshot = self
            .run(move |host| {
                Box::pin(async move {
                    let id = host.get(&r.sandbox)?.id;
                    let _serial = controller.lock_sandbox(&id).await;
                    host.create_snapshot(&id, &r.name).await
                })
            })
            .await?;
        Response::ok(pb::CreateSnapshotResponse {
            snapshot: buffa::MessageField::some(snapshot),
            ..Default::default()
        })
    }

    async fn get_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetSnapshotRequest>,
    ) -> ServiceResult<pb::GetSnapshotResponse> {
        let snapshot = self
            .host
            .lock()
            .await
            .get_snapshot(request.snapshot)
            .map_err(failure)?;
        Response::ok(pb::GetSnapshotResponse {
            snapshot: buffa::MessageField::some(snapshot),
            ..Default::default()
        })
    }

    async fn list_snapshots(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListSnapshotsRequest>,
    ) -> ServiceResult<pb::ListSnapshotsResponse> {
        let snapshots = self.host.lock().await.list_snapshots().map_err(failure)?;
        Response::ok(pb::ListSnapshotsResponse {
            snapshots,
            ..Default::default()
        })
    }

    async fn delete_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DeleteSnapshotRequest>,
    ) -> ServiceResult<pb::DeleteSnapshotResponse> {
        let snapshot = request.snapshot.to_owned();
        let controller = self.controller.clone();
        self.run(move |host| {
            Box::pin(async move {
                // IDs include tombstones so failed cleanup and completed
                // deletion remain retryable. Freeze a name's resolved ID before
                // waiting for its source lock; a reused name is a new snapshot.
                let (id, source) = host.snapshot_for_delete(&snapshot)?;
                let _serial = controller.lock_sandbox(&source).await;
                host.delete_snapshot(&id).await
            })
        })
        .await?;
        Response::ok(pb::DeleteSnapshotResponse::default())
    }
}

#[allow(refining_impl_trait)]
impl OperationService for HostApi {
    async fn get_operation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetOperationRequest>,
    ) -> ServiceResult<pb::GetOperationResponse> {
        let operation = self
            .host
            .lock()
            .await
            .operation(request.operation_id)
            .map_err(failure)?;
        Response::ok(pb::GetOperationResponse {
            operation: buffa::MessageField::some(operation),
            ..Default::default()
        })
    }
}

/// `GuestService` on the host: routed by the `bruh-sandbox-id` header to the
/// sandbox's guest, admitted against its host-side fence.
pub struct GuestProxy {
    gates: Arc<Gates>,
}

impl GuestProxy {
    pub fn new(gates: Arc<Gates>) -> Self {
        Self { gates }
    }

    fn admit(&self, ctx: &RequestContext) -> Result<Arc<Admission>, ConnectError> {
        let header = ctx
            .header(bruh_sandbox_api::SANDBOX_HEADER)
            .ok_or_else(|| {
                ConnectError::invalid_argument(format!(
                    "a host's GuestService needs the {} header (a sandbox ID or name)",
                    bruh_sandbox_api::SANDBOX_HEADER
                ))
            })?
            .to_str()
            .map_err(|_| ConnectError::invalid_argument("the sandbox header is not text"))?;
        self.gates.admit(header).map(Arc::new)
    }
}

/// Carry the caller's deadline to the guest.
fn options(ctx: &RequestContext) -> CallOptions {
    match ctx.time_remaining() {
        Some(remaining) => {
            CallOptions::default().with_timeout(remaining.max(Duration::from_millis(1)))
        }
        None => CallOptions::default(),
    }
}

trait ProxyKeep: Send + 'static {
    fn failed(&self, error: &ConnectError);
}
impl ProxyKeep for Arc<Admission> {
    fn failed(&self, error: &ConnectError) {
        Admission::failed(self, error);
    }
}
impl ProxyKeep for (Arc<Admission>, AbortOnDrop) {
    fn failed(&self, error: &ConnectError) {
        self.0.failed(error);
    }
}

/// Forward a guest's response stream, keeping the call admitted (and any
/// helper task alive) until the stream ends or the caller drops it. An error
/// ends the stream.
fn relay<M, S, K>(stream: S, keep: K) -> ServiceStream<M>
where
    M: Send + 'static,
    S: futures_util::Stream<Item = Result<M, ConnectError>> + Send + 'static,
    K: ProxyKeep,
{
    let stream = stream.scan(false, |failed, item| {
        let next = if *failed {
            None
        } else {
            *failed = item.is_err();
            Some(item)
        };
        std::future::ready(next)
    });
    Box::pin(futures_util::stream::unfold(
        (Box::pin(stream), keep),
        |(mut stream, keep)| async move {
            stream.next().await.map(|item| {
                if let Err(error) = &item {
                    keep.failed(error);
                }
                (item, (stream, keep))
            })
        },
    ))
}

/// Aborts a forwarding task when the call ends.
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The request stream of a client- or bidi-streaming call as owned messages,
/// and the caller stream's failure. A broken caller stream must never end the
/// forwarded call cleanly (a clean end commits a WriteFile, half-closes stdin):
/// after an error the stream stays pending, and the failure future resolves
/// with the error, so the caller can drop the forwarded call (cancelling it at
/// the guest) and return the error. Without an error the future never
/// resolves.
fn owned<M>(
    requests: InboundStream<M>,
) -> (
    impl futures_util::Stream<Item = M> + Send + 'static,
    impl std::future::Future<Output = ConnectError> + Send + 'static,
)
where
    M: connectrpc::HasMessageView + Send + 'static,
{
    let (failed, failure) = tokio::sync::oneshot::channel::<ConnectError>();
    let stream = futures_util::stream::unfold(
        (requests, Some(failed)),
        |(mut requests, mut failed)| async move {
            match requests.next().await {
                Some(Ok(message)) => Some((message.to_owned_message(), (requests, failed))),
                Some(Err(error)) => {
                    if let Some(failed) = failed.take() {
                        let _ = failed.send(error);
                    }
                    std::future::pending().await
                }
                None => None,
            }
        },
    );
    let failure = async move {
        match failure.await {
            Ok(error) => error,
            Err(_) => std::future::pending().await,
        }
    };
    (stream, failure)
}

/// A forwarded response stream that ends with `failure`'s error as soon as it
/// resolves (the caller's stream broke); `relay` then drops the stream, which
/// cancels the guest's call.
fn until_failed<T>(
    stream: impl futures_util::Stream<Item = Result<T, ConnectError>> + Send + 'static,
    failure: impl std::future::Future<Output = ConnectError> + Send + 'static,
) -> impl futures_util::Stream<Item = Result<T, ConnectError>> + Send + 'static
where
    T: Send + 'static,
{
    futures_util::stream::unfold(
        (Box::pin(stream), Box::pin(failure)),
        |(mut stream, mut failure)| async move {
            tokio::select! {
                item = stream.next() => item.map(|item| (item, (stream, failure))),
                error = &mut failure => Some((Err(error), (stream, failure))),
            }
        },
    )
}

#[allow(refining_impl_trait)]
impl GuestService for GuestProxy {
    async fn exec(
        &self,
        ctx: RequestContext,
        requests: InboundStream<pb::ExecRequest>,
    ) -> ServiceResult<ServiceStream<pb::ExecResponse>> {
        let admission = self.admit(&ctx)?;
        let call = admission
            .client
            .exec_with_options(options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        let (mut send, recv) = call.into_split();
        let (requests, failure) = owned(requests);
        let forward = tokio::spawn(async move {
            let mut requests = Box::pin(requests);
            while let Some(request) = requests.next().await {
                if send.send(request).await.is_err() {
                    // The guest ended the call; its outcome arrives on recv.
                    return;
                }
            }
            // Half-close: the guest closes the process's stdin.
            send.close_send();
            std::future::pending::<()>().await
        });
        // Dropping recv (the caller cancelled) cancels the guest's call, which
        // kills the process group.
        let responses = futures_util::stream::unfold(recv, |mut recv| async move {
            match recv.message::<pb::ExecResponse>().await {
                Ok(Some(message)) => Some((Ok(message.to_owned_message()), recv)),
                Ok(None) => None,
                Err(error) => Some((Err(error), recv)),
            }
        });
        Response::ok(relay(
            until_failed(responses, failure),
            (admission, AbortOnDrop(forward)),
        ))
    }

    /// Forwarded like Exec: half-close shuts the connection's write side,
    /// cancelling closes it.
    async fn connect(
        &self,
        ctx: RequestContext,
        requests: InboundStream<pb::ConnectRequest>,
    ) -> ServiceResult<ServiceStream<pb::ConnectResponse>> {
        let admission = self.admit(&ctx)?;
        let call = admission
            .client
            .connect_with_options(options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        let (mut send, recv) = call.into_split();
        let (requests, failure) = owned(requests);
        let forward = tokio::spawn(async move {
            let mut requests = Box::pin(requests);
            while let Some(request) = requests.next().await {
                if send.send(request).await.is_err() {
                    return;
                }
            }
            send.close_send();
            std::future::pending::<()>().await
        });
        let responses = futures_util::stream::unfold(recv, |mut recv| async move {
            match recv.message::<pb::ConnectResponse>().await {
                Ok(Some(message)) => Some((Ok(message.to_owned_message()), recv)),
                Ok(None) => None,
                Err(error) => Some((Err(error), recv)),
            }
        });
        Response::ok(relay(
            until_failed(responses, failure),
            (admission, AbortOnDrop(forward)),
        ))
    }

    async fn run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::RunRequest>,
    ) -> ServiceResult<ServiceStream<pb::RunResponse>> {
        let admission = self.admit(&ctx)?;
        let stream = admission
            .client
            .run_with_options(request.to_owned_message(), options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        let responses = futures_util::stream::unfold(stream, |mut stream| async move {
            match stream.message::<pb::RunResponse>().await {
                Ok(Some(message)) => Some((Ok(message.to_owned_message()), stream)),
                Ok(None) => None,
                Err(error) => Some((Err(error), stream)),
            }
        });
        Response::ok(relay(responses, admission))
    }

    async fn read_file(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ReadFileRequest>,
    ) -> ServiceResult<ServiceStream<pb::ReadFileResponse>> {
        let admission = self.admit(&ctx)?;
        let stream = admission
            .client
            .read_file_with_options(request.to_owned_message(), options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        let responses = futures_util::stream::unfold(stream, |mut stream| async move {
            match stream.message::<pb::ReadFileResponse>().await {
                Ok(Some(message)) => Some((Ok(message.to_owned_message()), stream)),
                Ok(None) => None,
                Err(error) => Some((Err(error), stream)),
            }
        });
        Response::ok(relay(responses, admission))
    }

    async fn write_file(
        &self,
        ctx: RequestContext,
        requests: InboundStream<pb::WriteFileRequest>,
    ) -> ServiceResult<pb::WriteFileResponse> {
        let admission = self.admit(&ctx)?;
        let (requests, failure) = owned(requests);
        // A broken caller stream drops the forwarded write (cancelled at the
        // guest, so nothing is committed) and reports the caller's error.
        let response = tokio::select! {
            response = admission
                .client
                .write_file_with_options(requests, options(&ctx)) => response.inspect_err(|error| admission.failed(error))?,
            error = failure => return Err(error),
        };
        drop(admission);
        Response::ok(response.into_owned())
    }

    async fn make_directory(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::MakeDirectoryRequest>,
    ) -> ServiceResult<pb::MakeDirectoryResponse> {
        let admission = self.admit(&ctx)?;
        let response = admission
            .client
            .make_directory_with_options(request.to_owned_message(), options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        drop(admission);
        Response::ok(response.into_owned())
    }

    async fn get_guest(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::GetGuestRequest>,
    ) -> ServiceResult<pb::GetGuestResponse> {
        let admission = self.admit(&ctx)?;
        let response = admission
            .client
            .get_guest_with_options(request.to_owned_message(), options(&ctx))
            .await
            .inspect_err(|error| admission.failed(error))?;
        drop(admission);
        Response::ok(response.into_owned())
    }

    async fn hold(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::HoldRequest>,
    ) -> ServiceResult<pb::HoldResponse> {
        Err(ConnectError::permission_denied(
            "the host owns its sandboxes' drain fence; use PauseSandbox or SuspendSandbox",
        ))
    }

    async fn release(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ReleaseRequest>,
    ) -> ServiceResult<pb::ReleaseResponse> {
        Err(ConnectError::permission_denied(
            "the host owns its sandboxes' drain fence; use StartSandbox",
        ))
    }
}

/// The router for a host: its services and the guest proxy.
pub fn router(host: Arc<Mutex<Host>>, gates: Arc<Gates>) -> Router {
    let controller = Controller::start(host.clone());
    router_with_controller(host, gates, controller, Arc::default())
}

fn router_with_controller(
    host: Arc<Mutex<Host>>,
    gates: Arc<Gates>,
    controller: Arc<Controller>,
    operations: Arc<RwLock<()>>,
) -> Router {
    let api = Arc::new(HostApi {
        host,
        controller,
        operations,
    });
    let router = HostServiceExt::register(api.clone(), Router::new());
    let router = SandboxServiceExt::register(api.clone(), router);
    let router = SnapshotServiceExt::register(api.clone(), router);
    let router = OperationServiceExt::register(api, router);
    GuestServiceExt::register(Arc::new(GuestProxy::new(gates)), router)
}

/// Serve one accepted byte stream: HTTP/1.1 and h2c.
pub async fn serve_io<I>(io: I, service: ConnectRpcService) -> Result<()>
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let service = hyper_util::service::TowerToHyperService::new(service);
    let mut builder =
        hyper_util::server::conn::auto::Builder::new(hyper_util::rt::TokioExecutor::new());
    // A client that stops answering (a laptop gone to sleep behind ssh://)
    // is detected and its connection closed, so its proxied calls stop being
    // admitted and no longer block pause and suspend.
    builder
        .http2()
        .timer(hyper_util::rt::TokioTimer::new())
        .keep_alive_interval(KEEPALIVE_INTERVAL)
        .keep_alive_timeout(KEEPALIVE_TIMEOUT);
    builder
        .serve_connection(hyper_util::rt::TokioIo::new(io), service)
        .await
        .map_err(|error| anyhow::anyhow!("serve connection: {error}"))
}

/// Listen only on a root-controlled local path; filesystem access and
/// SO_PEERCRED are both required.
pub async fn serve(config: HostConfig) -> Result<()> {
    prepare_socket_parent(&config.socket)?;
    crate::error::set_data_dir(&config.data_dir);
    let mut host = Host::open(config.clone()).await?;
    host.check().await?;
    if let Ok(metadata) = fs::symlink_metadata(&config.socket) {
        ensure!(
            metadata.file_type().is_socket(),
            "refusing to replace a non-socket at {}",
            config.socket.display()
        );
        ensure!(
            UnixStream::connect(&config.socket).await.is_err(),
            "another sandbox host is listening on {}",
            config.socket.display()
        );
        fs::remove_file(&config.socket)?;
    }
    let listener = UnixListener::bind(&config.socket)?;
    fs::set_permissions(&config.socket, fs::Permissions::from_mode(0o600))?;
    if let Some(uid) = config.allowed_uid {
        let path = std::ffi::CString::new(config.socket.as_os_str().as_encoded_bytes())?;
        ensure!(
            unsafe { libc::chown(path.as_ptr(), uid, !0) } == 0,
            "set socket owner: {}",
            std::io::Error::last_os_error()
        );
    }
    let gates = host.gates();
    let closing = host.closing();
    // Re-assert the FULL firewall between launches too: another tool may flush
    // it, Docker may rebuild FORWARD, and the uplinks move with the routes.
    if let Some(network) = host.network() {
        tokio::spawn(async move {
            let mut every = tokio::time::interval(FIREWALL_CHECK);
            every.tick().await;
            loop {
                every.tick().await;
                if let Err(error) = network.assert_firewall().await {
                    eprintln!("FULL networking firewall check failed: {error:#}");
                }
            }
        });
    }
    let host = Arc::new(Mutex::new(host));
    let controller = Controller::start(host.clone());
    let operations = Arc::new(RwLock::new(()));
    let service = ConnectRpcService::new(router_with_controller(
        host.clone(),
        gates,
        controller.clone(),
        operations.clone(),
    ));
    let capacity = Arc::new(Semaphore::new(CONNECTIONS));
    let mut tasks = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    eprintln!(
        "bruh-sandbox-hostd listening on {}",
        config.socket.display()
    );
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {},
            accepted = listener.accept() => {
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => { eprintln!("accept: {error}"); continue; }
                };
                let Ok(credentials) = stream.peer_cred() else { continue };
                let uid = credentials.uid();
                if uid != 0 && Some(uid) != config.allowed_uid {
                    continue;
                }
                let Ok(permit) = capacity.clone().try_acquire_owned() else { continue };
                let service = service.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    if let Err(error) = serve_io(stream, service).await {
                        eprintln!("{error:#}");
                    }
                });
            }
        }
    }
    // Refuse new mutations at once. Slow work owns independent connections
    // and lifetime leases, not a shared Host mutex held across awaits.
    closing.store(true, std::sync::atomic::Ordering::SeqCst);
    // Infrastructure shutdown is explicit service shutdown, never client exit.
    // Bounded inside the unit's TimeoutStopSec (60 s): an operation in flight
    // gets the first part, recovery (stopping every runtime) the rest.
    let shutdown = drain_and_recover(&host, &controller, &operations);
    match tokio::time::timeout(SHUTDOWN, shutdown).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => eprintln!("shutdown recovery failed: {error:#}"),
        Err(_) => eprintln!(
            "shutdown recovery did not finish within {}s; systemd stops what is left",
            SHUTDOWN.as_secs()
        ),
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    fs::remove_file(&config.socket)?;
    Ok(())
}

fn prepare_socket_parent(socket: &Path) -> Result<()> {
    ensure!(
        unsafe { libc::geteuid() } == 0 && socket.is_absolute(),
        "the host socket requires root and an absolute path"
    );
    let parent = socket.parent().context("socket has no parent")?;
    let mut path = PathBuf::new();
    for component in parent.components() {
        ensure!(
            !matches!(
                component,
                Component::ParentDir | Component::CurDir | Component::Prefix(_)
            ),
            "unsafe socket path"
        );
        path.push(component);
        if !path.exists() {
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o711))?;
        }
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.uid() == 0
                && metadata.mode() & 0o022 == 0,
            "socket parent is not root-controlled: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::engine_tests::{FakeBoundary, Harness};
    use bruh_sandbox_api::client::Channel;
    use bruh_sandbox_api::lifecycle::{outcome, readiness};
    use std::future::Future;
    use std::sync::atomic::Ordering;

    const A: &str = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";
    const B: &str = "702a0f9b-2b17-4fe7-a24c-960667d80385";
    const IMAGE: &str = "docker.io/library/ubuntu:24.04";
    const WAIT: Duration = Duration::from_secs(5);

    async fn bounded<T>(label: &str, future: impl Future<Output = T>) -> T {
        tokio::time::timeout(WAIT, future)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
    }

    fn create_intent(id: &str) -> Intent {
        Intent {
            sandbox_id: id.into(),
            name: format!("sandbox-{id}"),
            labels: Default::default(),
            spec: Spec {
                image: IMAGE.into(),
                ..Default::default()
            },
        }
    }

    /// Real HostApi handlers and ownership, over in-memory HTTP/2 only.
    fn channel(api: Arc<HostApi>) -> Channel {
        let router = HostServiceExt::register(api.clone(), Router::new());
        let router = SandboxServiceExt::register(api.clone(), router);
        let router = SnapshotServiceExt::register(api.clone(), router);
        let service = ConnectRpcService::new(OperationServiceExt::register(api, router));
        Channel::with_connector(tower::service_fn(move |_: http::Uri| {
            let service = service.clone();
            async move {
                let (client, server) = tokio::io::duplex(1 << 16);
                tokio::spawn(serve_io(server, service));
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
            }
        }))
    }

    async fn converged(channel: &Channel, id: &str, target: &str) -> pb::Operation {
        bounded("exact operation convergence", async {
            loop {
                let operation = channel
                    .operations()
                    .get_operation(pb::GetOperationRequest {
                        operation_id: id.into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap()
                    .into_owned()
                    .operation
                    .into_option()
                    .unwrap();
                assert_eq!(operation.id, id);
                assert_eq!(operation.target, target);
                match outcome(&operation) {
                    pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED => return operation,
                    pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED => {
                        // Paused-clock tests must advance toward the bound if
                        // enqueue is missing, rather than spin forever ready.
                        tokio::time::sleep(Duration::from_millis(1)).await
                    }
                    other => panic!("operation {id} unexpectedly became {other:?}: {operation:?}"),
                }
            }
        })
        .await
    }

    struct ReleaseOnDrop(Arc<FakeBoundary>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    async fn snapshot_cancellation_and_drain(through_rpc: bool) {
        let mut fixture = Harness::new();
        let mut host = fixture.host("{}");
        host.create(create_intent(A)).await.unwrap();
        host.reconcile(A).await.unwrap();
        let incarnation = host.get(A).unwrap().incarnation_id;
        let host = Arc::new(Mutex::new(host));
        let api = Arc::new(HostApi::new(host.clone()));
        // Isolate the service lease: no controller worker can independently
        // hold shutdown behind this snapshot's per-sandbox serialization lock.
        bounded("initial controller drain", api.controller.shutdown()).await;
        let channel = channel(api.clone());
        let boundary = fixture.pause_checkpoint();
        let _release = ReleaseOnDrop(boundary.clone());
        let request = if through_rpc {
            let snapshots = channel.snapshots();
            tokio::spawn(async move {
                snapshots
                    .create_snapshot(pb::CreateSnapshotRequest {
                        sandbox: A.into(),
                        name: "saved-after-cancel".into(),
                        ..Default::default()
                    })
                    .await
                    .map(drop)
            })
        } else {
            // Abort the actual HostApi::run waiter deterministically too:
            // HTTP/2 reset delivery must not mask an ownership regression.
            let api = api.clone();
            tokio::spawn(async move {
                api.run(|host| Box::pin(host.create_snapshot(A, "saved-after-cancel")))
                    .await
                    .map(drop)
            })
        };
        bounded("snapshot checkpoint boundary", boundary.entered()).await;
        assert!(
            api.operations.try_write().is_err(),
            "production work lost its read lease"
        );
        request.abort();
        assert!(
            bounded("cancelled caller", request)
                .await
                .unwrap_err()
                .is_cancelled()
        );

        host.lock().await.closing().store(true, Ordering::SeqCst);
        let shutdown = drain_and_recover(&host, &api.controller, &api.operations);
        tokio::pin!(shutdown);
        assert!(
            futures_util::poll!(shutdown.as_mut()).is_pending(),
            "shutdown skipped an in-flight service-owned snapshot"
        );
        assert!(
            !fixture
                .runtime_calls()
                .contains(&format!("delete {incarnation}")),
            "runtime teardown raced the detached snapshot"
        );

        boundary.release();
        bounded("production service drain and recovery", shutdown)
            .await
            .unwrap();
        let snapshot = host
            .lock()
            .await
            .get_snapshot("saved-after-cancel")
            .unwrap();
        assert_eq!(snapshot.source_sandbox_id, A);
        assert!(fixture.has_checkpoint(&snapshot.generation_id));
        assert!(
            fixture
                .runtime_calls()
                .contains(&format!("delete {incarnation}")),
            "shutdown did not recover runtime ownership after the lease drained"
        );
        assert!(api.operations.try_write().is_ok());
    }

    #[tokio::test]
    async fn a_dropped_snapshot_rpc_keeps_its_work_and_shutdown_lease_until_completion() {
        snapshot_cancellation_and_drain(true).await;
    }

    #[tokio::test]
    async fn a_dropped_hostapi_run_waiter_keeps_its_snapshot_and_shutdown_lease() {
        snapshot_cancellation_and_drain(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn create_rpc_returns_its_exact_accepted_operation_and_enqueues_work() {
        let mut fixture = Harness::new();
        let mut host = fixture.host("{}");
        host.create(create_intent(A)).await.unwrap();
        let host = Arc::new(Mutex::new(host));
        let api = Arc::new(HostApi::new(host.clone()));
        let channel = channel(api.clone());
        // Finish startup's initial scan before submitting B. The five-second
        // bound is shorter than periodic resync, so B must use RPC enqueue.
        converged(&channel, &crate::host::operation_id("create", A), A).await;
        let serial = api.controller.lock_sandbox(B).await;
        let started = tokio::time::Instant::now();
        let response = bounded(
            "accepted create RPC",
            channel
                .sandboxes()
                .create_sandbox(pb::CreateSandboxRequest {
                    sandbox_id: B.into(),
                    name: format!("sandbox-{B}"),
                    spec: buffa::MessageField::some(pb::SandboxSpec {
                        image: IMAGE.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
        )
        .await
        .unwrap()
        .into_owned();
        let sandbox = response.sandbox.into_option().unwrap();
        let operation = response.operation.into_option().unwrap();
        assert_eq!(sandbox.id, B);
        assert_eq!(operation.id, crate::host::operation_id("create", B));
        assert_eq!(operation.target, B);
        assert_eq!(operation.action, "create");
        assert_eq!(operation.generation, sandbox.generation);
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED
        );
        assert_ne!(
            readiness(&sandbox),
            pb::ConditionStatus::CONDITION_STATUS_TRUE
        );
        drop(serial);
        converged(&channel, &operation.id, B).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "periodic resync masked a missing enqueue"
        );
        let current = channel
            .sandboxes()
            .get_sandbox(pb::GetSandboxRequest {
                sandbox: B.into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned()
            .sandbox
            .into_option()
            .unwrap();
        assert_eq!(
            readiness(&current),
            pb::ConditionStatus::CONDITION_STATUS_TRUE
        );
        assert_eq!(current.operation_id, "");
        bounded("controller cleanup", api.controller.shutdown()).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn queued_snapshot_delete_keeps_its_resolved_id_when_another_source_reuses_the_name() {
        let mut fixture = Harness::new();
        let mut host = fixture.host("{}");
        for id in [A, B] {
            host.create(create_intent(id)).await.unwrap();
            host.reconcile(id).await.unwrap();
            host.lifecycle("suspend", id, &uuid::Uuid::new_v4().to_string(), None)
                .await
                .unwrap();
            host.reconcile(id).await.unwrap();
        }
        let original = host.create_snapshot(A, "reused-name").await.unwrap();
        let host = Arc::new(Mutex::new(host));
        let api = Arc::new(HostApi::new(host.clone()));
        bounded("initial controller drain", api.controller.shutdown()).await;
        let channel = channel(api.clone());
        let source_a = bounded("source A effect lock", api.controller.lock_sandbox(A)).await;
        let held_host = host.lock().await;
        let snapshots = channel.snapshots();
        let queued = tokio::spawn(async move {
            snapshots
                .delete_snapshot(pb::DeleteSnapshotRequest {
                    snapshot: "reused-name".into(),
                    ..Default::default()
                })
                .await
        });

        // No other operation is running. Once this read lease is held, the
        // production run task waits on held_host before it can resolve a name.
        bounded("queued deletion's service lease", async {
            loop {
                if api.operations.try_write().is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(held_host);
        // Tokio's Host mutex is FIFO. On this single-thread runtime the queued
        // worker forks, resolves the original UUID synchronously, then yields
        // at source_a before this later Host waiter can acquire the mutex.
        let mut previous_holder = bounded("Host handoff behind deletion worker", async {
            host.lock().await.fork()
        })
        .await
        .unwrap();
        assert!(!queued.is_finished(), "deletion did not wait for source A");

        // The work already holding A's effect lock retires the original. A
        // different source then legitimately publishes a new snapshot name.
        previous_holder.delete_snapshot(&original.id).await.unwrap();
        let source_b = bounded("source B effect lock", api.controller.lock_sandbox(B)).await;
        let replacement = previous_holder
            .create_snapshot(B, "reused-name")
            .await
            .unwrap();
        assert_ne!(replacement.id, original.id);
        assert_eq!(replacement.source_sandbox_id, B);
        drop(source_b);
        drop(source_a);
        bounded("queued frozen-ID deletion", queued)
            .await
            .unwrap()
            .unwrap();

        let current = bounded(
            "replacement snapshot lookup",
            channel.snapshots().get_snapshot(pb::GetSnapshotRequest {
                snapshot: "reused-name".into(),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_owned()
        .snapshot
        .into_option()
        .unwrap();
        assert_eq!(
            current.id, replacement.id,
            "queued deletion followed the reused name"
        );
        assert_eq!(current.source_sandbox_id, B);
        assert!(previous_holder.get_snapshot(&original.id).is_err());
        let old_delete = previous_holder
            .operation(&crate::host::operation_id("delete_snapshot", &original.id))
            .unwrap();
        assert_eq!(
            outcome(&old_delete),
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
        );
        assert!(
            previous_holder
                .operation(&crate::host::operation_id(
                    "delete_snapshot",
                    &replacement.id
                ))
                .is_err(),
            "queued deletion targeted the replacement under source A's lock"
        );
    }

    #[tokio::test]
    async fn snapshot_delete_rpc_retries_failed_cleanup_and_completed_tombstones() {
        let mut fixture = Harness::new();
        let mut host = fixture.host("{}");
        host.create(create_intent(A)).await.unwrap();
        host.reconcile(A).await.unwrap();
        host.lifecycle("suspend", A, &uuid::Uuid::new_v4().to_string(), None)
            .await
            .unwrap();
        host.reconcile(A).await.unwrap();
        let snapshot = host.create_snapshot(A, "retry-delete").await.unwrap();
        host.delete(A).await.unwrap();
        host.reconcile(A).await.unwrap();
        assert!(fixture.has_checkpoint(&snapshot.generation_id));
        let host = Arc::new(Mutex::new(host));
        let api = Arc::new(HostApi::new(host.clone()));
        let channel = channel(api.clone());
        fixture.fail_checkpoint_delete(true);
        let request = pb::DeleteSnapshotRequest {
            snapshot: snapshot.id.clone(),
            ..Default::default()
        };
        assert!(
            bounded(
                "failing snapshot cleanup",
                channel.snapshots().delete_snapshot(request.clone())
            )
            .await
            .is_err()
        );
        assert!(
            host.lock().await.get_snapshot(&snapshot.id).is_err(),
            "deletion did not publish its tombstone"
        );
        let operation_id = crate::host::operation_id("delete_snapshot", &snapshot.id);
        let operation = host.lock().await.operation(&operation_id).unwrap();
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED
        );
        assert!(fixture.has_checkpoint(&snapshot.generation_id));

        fixture.fail_checkpoint_delete(false);
        bounded(
            "tombstoned snapshot cleanup retry",
            channel.snapshots().delete_snapshot(request.clone()),
        )
        .await
        .unwrap();
        assert!(!fixture.has_checkpoint(&snapshot.generation_id));
        let operation = host.lock().await.operation(&operation_id).unwrap();
        assert_eq!(
            outcome(&operation),
            pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
        );
        let calls = fixture.storage_calls();
        bounded(
            "completed snapshot deletion replay",
            channel.snapshots().delete_snapshot(request),
        )
        .await
        .unwrap();
        assert_eq!(
            fixture.storage_calls(),
            calls,
            "completed replay repeated storage deletion"
        );
        bounded("controller cleanup", api.controller.shutdown()).await;
    }
}

#[cfg(test)]
mod keepalive_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A client that completes the HTTP/2 preface and then never answers
    /// again (a vanished SSH peer) has its connection closed by the pings:
    /// with an error, not a panic, and only once a ping went unanswered.
    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_disconnected() {
        let (mut client, server) = tokio::io::duplex(1 << 20);
        let service = ConnectRpcService::new(Router::new());
        let started = tokio::time::Instant::now();
        let served = tokio::spawn(serve_io(server, service));
        client
            .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
            .await
            .unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(120), served)
            .await
            .expect("the connection stayed open without pongs")
            .expect("the connection task panicked");
        let error = ended.expect_err("the connection ended cleanly, not by its keepalive");
        assert!(
            started.elapsed() >= KEEPALIVE_INTERVAL + KEEPALIVE_TIMEOUT,
            "closed after {:?}: {error:#}",
            started.elapsed()
        );
        drop(client);
    }

    /// A client that answers the pings keeps its connection however long it
    /// stays idle.
    #[tokio::test(start_paused = true)]
    async fn a_responsive_client_stays_connected() {
        let (client, server) = tokio::io::duplex(1 << 20);
        let service = ConnectRpcService::new(Router::new());
        let served = tokio::spawn(serve_io(server, service));
        let (sender, connection) =
            hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .timer(hyper_util::rt::TokioTimer::new())
                .handshake::<_, String>(hyper_util::rt::TokioIo::new(client))
                .await
                .unwrap();
        let connection = tokio::spawn(connection);
        // Paused time: this advances the clock through many ping rounds at
        // once, each answered before the clock moves on.
        tokio::time::sleep(5 * (KEEPALIVE_INTERVAL + KEEPALIVE_TIMEOUT)).await;
        assert!(
            !served.is_finished(),
            "a responsive client was disconnected"
        );
        assert!(!connection.is_finished());
        drop(sender);
        let ended = tokio::time::timeout(Duration::from_secs(120), served).await;
        assert!(matches!(ended, Ok(Ok(_))), "{ended:?}");
    }
}
