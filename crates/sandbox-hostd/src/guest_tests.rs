//! The GuestService proxy and admission against an in-memory fake guest:
//! no runsc, no root, no sockets.
use super::*;
use crate::images::{ImageConfig, Platform, ResolvedImage};
use crate::records::{DesiredExecution, Resources, SandboxRecord, Spec};
use crate::runtime::RuntimeHandle;
use crate::service::{GuestProxy, serve_io};
use bruh_sandbox_api::pb;
use bruh_sandbox_api::pb::__buffa::oneof::{
    exec_request::Input, process_event::Event, write_file_request::Part,
};
use bruh_sandbox_api::service::{GuestService, GuestServiceExt};
use connectrpc::{ConnectRpcService, ErrorCode, InboundStream, RequestContext, Response, Router};
use connectrpc::{ServiceRequest, ServiceResult, ServiceStream};
use futures_util::StreamExt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Semaphore, mpsc};

const ID: &str = "2ad32506-a0d0-48e2-8dd5-e49405cb2c9a";

/// The guest, in memory; host.rs's tests use it too.
#[derive(Default)]
pub(crate) struct Fake {
    /// An Exec call was dropped before it ended.
    cancelled: Arc<AtomicBool>,
    files: Mutex<HashMap<String, Vec<u8>>>,
    pub(crate) holds: AtomicUsize,
    /// GetGuest attempts, including transport-style refusal.
    pub(crate) probes: AtomicUsize,
    pub(crate) busy: AtomicBool,
    pub(crate) unresponsive: AtomicBool,
    pub(crate) hold_unavailable: AtomicBool,
    pub(crate) fail_release: AtomicBool,
    probe_boundary: Mutex<Option<Arc<ProbeBoundary>>>,
    hold_boundary: Mutex<Option<Arc<ProbeBoundary>>>,
    release_boundary: Mutex<Option<Arc<ProbeBoundary>>>,
    release_before: Mutex<Option<Arc<ProbeBoundary>>>,
    /// Opt-in for single-sandbox controller tests: this Fake otherwise serves
    /// several independent incarnations, which must not share Hold state.
    track_holds: AtomicBool,
    held_token: Mutex<Option<String>>,
    /// Every `Run`'s argv, joined.
    runs: Mutex<Vec<String>>,
    /// Every `Release`'s token.
    releases: Mutex<Vec<String>>,
}

/// A deterministic response boundary for GetGuest, successful Hold or Release.
/// Holding a response never changes host readiness or admission by itself.
pub(crate) struct ProbeBoundary {
    entered: Semaphore,
    release: Semaphore,
}

impl ProbeBoundary {
    pub(crate) async fn entered(&self) {
        crate::host::engine_tests::bounded("guest boundary entry", self.entered.acquire())
            .await
            .unwrap()
            .forget();
    }

    pub(crate) fn release(&self) {
        self.release.add_permits(1);
    }
}

impl Fake {
    pub(crate) fn pause_next_probe(&self) -> Arc<ProbeBoundary> {
        let boundary = Arc::new(ProbeBoundary {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let previous = self
            .probe_boundary
            .lock()
            .unwrap()
            .replace(boundary.clone());
        assert!(previous.is_none(), "a GetGuest boundary is already pending");
        boundary
    }

    pub(crate) fn pause_next_hold(&self) -> Arc<ProbeBoundary> {
        let boundary = Arc::new(ProbeBoundary {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let previous = self.hold_boundary.lock().unwrap().replace(boundary.clone());
        assert!(previous.is_none(), "a Hold boundary is already pending");
        boundary
    }

    pub(crate) fn pause_next_release(&self) -> Arc<ProbeBoundary> {
        let boundary = Arc::new(ProbeBoundary {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let previous = self
            .release_boundary
            .lock()
            .unwrap()
            .replace(boundary.clone());
        assert!(previous.is_none(), "a Release boundary is already pending");
        boundary
    }

    pub(crate) fn pause_next_release_before(&self) -> Arc<ProbeBoundary> {
        let boundary = Arc::new(ProbeBoundary {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let previous = self
            .release_before
            .lock()
            .unwrap()
            .replace(boundary.clone());
        assert!(
            previous.is_none(),
            "a Release entry boundary is already pending"
        );
        boundary
    }

    pub(crate) fn track_holds(&self) {
        self.track_holds.store(true, Ordering::SeqCst);
    }

    pub(crate) fn set_held_token(&self, token: &str) {
        assert!(self.track_holds.load(Ordering::SeqCst));
        *self.held_token.lock().unwrap() = Some(token.into());
    }

    pub(crate) fn held_token(&self) -> Option<String> {
        self.held_token.lock().unwrap().clone()
    }

    pub(crate) fn runs(&self) -> Vec<String> {
        self.runs.lock().unwrap().clone()
    }
    pub(crate) fn releases(&self) -> Vec<String> {
        self.releases.lock().unwrap().clone()
    }
}

struct Unfinished(Arc<AtomicBool>, bool);
impl Drop for Unfinished {
    fn drop(&mut self) {
        if !self.1 {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

fn event(event: Event) -> pb::ProcessEvent {
    pb::ProcessEvent {
        event: Some(event),
        ..Default::default()
    }
}

fn exited(code: i32) -> pb::ProcessEvent {
    event(Event::Exited(Box::new(pb::ProcessExited {
        exit_code: code,
        ..Default::default()
    })))
}

#[allow(refining_impl_trait)]
impl GuestService for Fake {
    /// Echoes stdin to stdout; exits 0 when stdin closes.
    async fn exec(
        &self,
        _: RequestContext,
        mut requests: InboundStream<pb::ExecRequest>,
    ) -> ServiceResult<ServiceStream<pb::ExecResponse>> {
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let respond = |e: pb::ProcessEvent| pb::ExecResponse {
                event: buffa::MessageField::some(e),
                ..Default::default()
            };
            while let Some(Ok(request)) = requests.next().await {
                let reply = match request.to_owned_message().input {
                    Some(Input::Start(_)) => event(Event::Started(Box::new(pb::ProcessStarted {
                        pid: 7,
                        ..Default::default()
                    }))),
                    Some(Input::Stdin(bytes)) => event(Event::Stdout(bytes)),
                    _ => continue,
                };
                if tx.send(respond(reply)).await.is_err() {
                    return;
                }
            }
            let _ = tx.send(respond(exited(0))).await;
        });
        let guard = Unfinished(self.cancelled.clone(), false);
        let stream = futures_util::stream::unfold((rx, guard), |(mut rx, mut guard)| async move {
            let message: pb::ExecResponse = rx.recv().await?;
            if matches!(
                message.event.as_option().and_then(|e| e.event.as_ref()),
                Some(Event::Exited(_))
            ) {
                guard.1 = true;
            }
            Some((Ok(message), (rx, guard)))
        });
        Response::ok(Box::pin(stream) as ServiceStream<pb::ExecResponse>)
    }

    /// An echo server: `connected`, then every byte back; ends on half-close.
    async fn connect(
        &self,
        _: RequestContext,
        mut requests: InboundStream<pb::ConnectRequest>,
    ) -> ServiceResult<ServiceStream<pb::ConnectResponse>> {
        use pb::__buffa::oneof::connect_request::Part as In;
        use pb::__buffa::oneof::connect_response::Part as Out;
        let first = requests
            .next()
            .await
            .ok_or_else(|| ConnectError::invalid_argument("empty"))??;
        let Some(In::Start(start)) = first.to_owned_message().part else {
            return Err(ConnectError::invalid_argument("start first"));
        };
        if start.port == 0 {
            return Err(ConnectError::new(
                ErrorCode::Unavailable,
                "connection refused",
            ));
        }
        let connected = futures_util::stream::once(async {
            Ok(pb::ConnectResponse {
                part: Some(Out::Connected(Box::default())),
                ..Default::default()
            })
        });
        let echo = requests.filter_map(|request| async move {
            match request.ok()?.to_owned_message().part {
                Some(In::Data(bytes)) => Some(Ok(pb::ConnectResponse {
                    part: Some(Out::Data(bytes)),
                    ..Default::default()
                })),
                _ => None,
            }
        });
        Response::ok(Box::pin(connected.chain(echo)) as ServiceStream<_>)
    }

    async fn run(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunRequest>,
    ) -> ServiceResult<ServiceStream<pb::RunResponse>> {
        if self.unresponsive.load(Ordering::SeqCst) {
            return Err(ConnectError::unavailable("fake guest is unreachable"));
        }
        let request = request.to_owned_message();
        let process = request.process.as_option().cloned().unwrap_or_default();
        self.runs.lock().unwrap().push(process.argv.join(" "));
        let output = format!(
            "{}:{}",
            process.argv.join(" "),
            String::from_utf8_lossy(&request.stdin)
        );
        // `sync` (a live snapshot's flush) succeeds; anything else exits 3.
        let code = if process.argv == ["sync"] { 0 } else { 3 };
        let events = [event(Event::Stdout(output.into_bytes())), exited(code)].map(|e| {
            Ok(pb::RunResponse {
                event: buffa::MessageField::some(e),
                ..Default::default()
            })
        });
        Response::ok(Box::pin(futures_util::stream::iter(events)) as ServiceStream<_>)
    }

    async fn read_file(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReadFileRequest>,
    ) -> ServiceResult<ServiceStream<pb::ReadFileResponse>> {
        let data = self.files.lock().unwrap().get(request.path).cloned();
        let Some(data) = data else {
            return Err(ConnectError::not_found("no such file"));
        };
        let chunks: Vec<_> = data
            .chunks(3)
            .map(|chunk| {
                Ok(pb::ReadFileResponse {
                    data: chunk.to_vec(),
                    ..Default::default()
                })
            })
            .collect();
        Response::ok(Box::pin(futures_util::stream::iter(chunks)) as ServiceStream<_>)
    }

    async fn write_file(
        &self,
        _: RequestContext,
        mut requests: InboundStream<pb::WriteFileRequest>,
    ) -> ServiceResult<pb::WriteFileResponse> {
        let mut path = None;
        let mut data = Vec::new();
        while let Some(request) = requests.next().await {
            match request?.to_owned_message().part {
                Some(Part::Header(header)) => path = Some(header.path),
                Some(Part::Data(bytes)) => data.extend(bytes),
                None => {}
            }
        }
        let path = path.ok_or_else(|| ConnectError::invalid_argument("no header"))?;
        let written = data.len() as u64;
        self.files.lock().unwrap().insert(path, data);
        Response::ok(pb::WriteFileResponse {
            bytes_written: written,
            ..Default::default()
        })
    }

    async fn make_directory(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::MakeDirectoryRequest>,
    ) -> ServiceResult<pb::MakeDirectoryResponse> {
        Response::ok(pb::MakeDirectoryResponse::default())
    }

    async fn get_guest(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::GetGuestRequest>,
    ) -> ServiceResult<pb::GetGuestResponse> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let boundary = self.probe_boundary.lock().unwrap().take();
        if let Some(boundary) = boundary {
            boundary.entered.add_permits(1);
            crate::host::engine_tests::bounded(
                "guest boundary release",
                boundary.release.acquire(),
            )
            .await
            .unwrap()
            .forget();
        }
        if self.unresponsive.load(Ordering::SeqCst) {
            return Err(ConnectError::unavailable("fake guest is unreachable"));
        }
        Response::ok(pb::GetGuestResponse {
            version: "fake".into(),
            active_calls: u32::from(self.busy.load(Ordering::SeqCst)),
            hold_token: self.held_token().unwrap_or_default(),
            ..Default::default()
        })
    }

    async fn hold(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::HoldRequest>,
    ) -> ServiceResult<pb::HoldResponse> {
        self.holds.fetch_add(1, Ordering::SeqCst);
        if self.unresponsive.load(Ordering::SeqCst) {
            return Err(ConnectError::unavailable("fake guest is unreachable"));
        }
        if self.hold_unavailable.load(Ordering::SeqCst) {
            return Err(ConnectError::unavailable("fake Hold transport failed"));
        }
        if self.busy.load(Ordering::SeqCst) {
            return Err(ConnectError::failed_precondition("fake guest is busy"));
        }
        if self.track_holds.load(Ordering::SeqCst) {
            let token = request.to_owned_message().token;
            let mut held = self.held_token.lock().unwrap();
            if held.as_ref().is_some_and(|held| held != &token) {
                return Err(ConnectError::failed_precondition(
                    "guest is held by another token",
                ));
            }
            *held = Some(token);
        }
        // Hold is already applied when the caller observes this boundary.
        let boundary = self.hold_boundary.lock().unwrap().take();
        if let Some(boundary) = boundary {
            boundary.entered.add_permits(1);
            crate::host::engine_tests::bounded(
                "guest boundary release",
                boundary.release.acquire(),
            )
            .await
            .unwrap()
            .forget();
        }
        Response::ok(pb::HoldResponse::default())
    }

    async fn release(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReleaseRequest>,
    ) -> ServiceResult<pb::ReleaseResponse> {
        let boundary = self.release_before.lock().unwrap().take();
        if let Some(boundary) = boundary {
            boundary.entered.add_permits(1);
            crate::host::engine_tests::bounded("guest Release entry", boundary.release.acquire())
                .await
                .unwrap()
                .forget();
        }
        let token = request.to_owned_message().token;
        self.releases.lock().unwrap().push(token.clone());
        if self.fail_release.load(Ordering::SeqCst) {
            return Err(ConnectError::unavailable("fake Release transport failed"));
        }
        if self.track_holds.load(Ordering::SeqCst) {
            let mut held = self.held_token.lock().unwrap();
            if held.as_ref().is_some_and(|held| held != &token) {
                return Err(ConnectError::failed_precondition(
                    "guest is held by another token",
                ));
            }
            *held = None;
        }
        let boundary = self.release_boundary.lock().unwrap().take();
        if let Some(boundary) = boundary {
            boundary.entered.add_permits(1);
            crate::host::engine_tests::bounded(
                "guest Release response",
                boundary.release.acquire(),
            )
            .await
            .unwrap()
            .forget();
        }
        Response::ok(pb::ReleaseResponse::default())
    }
}

/// A channel to any router over an in-memory pipe, one pipe per connection.
fn pipe_channel(service: ConnectRpcService, connections: Arc<AtomicUsize>) -> Channel {
    Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let service = service.clone();
        connections.fetch_add(1, Ordering::SeqCst);
        async move {
            let (client, server) = tokio::io::duplex(1 << 16);
            tokio::spawn(serve_io(server, service));
            Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(client))
        }
    }))
}

struct FakeConnector {
    guest: ConnectRpcService,
    connections: Arc<AtomicUsize>,
}

impl Connector for FakeConnector {
    fn channel(
        &self,
        gates: Weak<Gates>,
        sandbox: &str,
        incarnation: &str,
        fence: Arc<ConnectionFence>,
    ) -> Channel {
        let sandbox = sandbox.to_owned();
        let incarnation = incarnation.to_owned();
        // Same refusal as the runtime connector.
        let service = self.guest.clone();
        let connections = self.connections.clone();
        Channel::with_connector(tower::service_fn(move |_: http::Uri| {
            let allowed = !fence.closed()
                && gates
                    .upgrade()
                    .is_some_and(|gates| gates.connectable(&sandbox, &incarnation));
            let service = service.clone();
            let connections = connections.clone();
            let fence = fence.clone();
            let gates = gates.clone();
            let owner = GuestFailure {
                sandbox: sandbox.clone(),
                incarnation: incarnation.clone(),
            };
            async move {
                if !allowed {
                    return Err(io::Error::other("not connectable"));
                }
                connections.fetch_add(1, Ordering::SeqCst);
                let (client, server) = tokio::io::duplex(1 << 16);
                tokio::spawn(serve_io(server, service));
                Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(GuestStream::new(
                    client, gates, owner, fence,
                )))
            }
        }))
    }
}

struct Fixture {
    fake: Arc<Fake>,
    gates: Arc<Gates>,
    connections: Arc<AtomicUsize>,
    proxy: Channel,
}

/// Gates whose connections reach a fake guest.
pub(crate) fn fake_gates() -> (Arc<Fake>, Arc<Gates>) {
    let fake = Arc::new(Fake::default());
    let guest = ConnectRpcService::new(GuestServiceExt::register(fake.clone(), Router::new()));
    let gates = Gates::new(FakeConnector {
        guest,
        connections: Arc::default(),
    });
    (fake, gates)
}

fn fixture() -> Fixture {
    let fake = Arc::new(Fake::default());
    let guest = ConnectRpcService::new(GuestServiceExt::register(fake.clone(), Router::new()));
    let connections = Arc::new(AtomicUsize::new(0));
    let gates = Gates::new(FakeConnector {
        guest,
        connections: connections.clone(),
    });
    let proxy = ConnectRpcService::new(GuestServiceExt::register(
        Arc::new(GuestProxy::new(gates.clone())),
        Router::new(),
    ));
    Fixture {
        fake,
        gates,
        connections,
        proxy: pipe_channel(proxy, Arc::default()),
    }
}

pub(crate) fn image() -> ResolvedImage {
    ResolvedImage {
        source_reference: "ubuntu:24.04".into(),
        pinned_reference: format!("docker.io/library/ubuntu@sha256:{}", "a".repeat(64)),
        digest: format!("sha256:{}", "a".repeat(64)),
        platform: Platform::from_str("linux/amd64").unwrap(),
        config_digest: format!("sha256:{}", "b".repeat(64)),
        layers: vec![],
        diff_ids: vec![],
        config: ImageConfig {
            entrypoint: vec![],
            cmd: vec![],
            env: vec![],
            working_dir: String::new(),
            user: String::new(),
            stop_signal: None,
        },
        manifest_json: String::new(),
        config_json: String::new(),
    }
}

fn record(state: &str, incarnation: Option<&str>, fence: Option<&str>) -> SandboxRecord {
    SandboxRecord {
        id: ID.into(),
        name: Some("dev".into()),
        labels: Default::default(),
        spec: Spec::default(),
        resources: Resources {
            cpu_millis: 1000,
            memory_bytes: 1 << 30,
            disk_bytes: 0,
            pids_limit: 64,
            cpu_request_millis: 0,
            memory_request_bytes: 0,
        },
        runtime_kind: Default::default(),
        image: image(),
        state: state.into(),
        revision: 2,
        desired_execution: match state {
            "running" => DesiredExecution::Running,
            "paused" => DesiredExecution::Paused,
            "suspended" => DesiredExecution::Suspended,
            "deleted" => DesiredExecution::Deleted,
            _ => DesiredExecution::Reserved,
        },
        generation: 2,
        observed_generation: 2,
        status_version: 1,
        suspend_memory: false,
        controller_error: None,
        ready: state == "running" && fence.is_none(),
        ready_reason: String::new(),
        ready_transition_time: String::new(),
        guest_hold_token: None,
        execution_started: true,
        launch_source: crate::records::LaunchSource::Current,
        write_epoch: 1,
        planned_checkpoint_revision: None,
        planned_checkpoint_epoch: None,
        planned_checkpoint_working: None,
        observed_at: String::new(),
        origin: None,
        working: None,
        prepared_generation: None,
        planned_working: None,
        runtime: incarnation.map(|id| RuntimeHandle {
            id: id.into(),
            bundle: "/b".into(),
            cgroup: "/c".into(),
            asset_id: "0".repeat(64),
            bundle_inode: 1,
            cgroup_inode: 1,
            profile: crate::runtime::SECURITY_PROFILE.into(),
        }),
        planned_runtime: incarnation.map(str::to_owned),
        checkpoint: None,
        planned_checkpoint: None,
        fence: fence.map(str::to_owned),
        pending_operation: None,
        error: None,
        create_time: String::new(),
        update_time: String::new(),
    }
}

fn start(argv: &[&str]) -> pb::ExecRequest {
    pb::ExecRequest {
        input: Some(Input::Start(Box::new(pb::ProcessSpec {
            argv: argv.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

fn stdin(bytes: &[u8]) -> pb::ExecRequest {
    pb::ExecRequest {
        input: Some(Input::Stdin(bytes.to_vec())),
        ..Default::default()
    }
}

async fn get_guest_code(f: &Fixture, sandbox: &str) -> Option<ErrorCode> {
    f.proxy
        .sandbox_guest(sandbox)
        .get_guest(pb::GetGuestRequest::default())
        .await
        .err()
        .map(|e| e.code)
}

#[tokio::test]
async fn admission_follows_records_and_maps_refusals_to_codes() {
    let f = fixture();
    assert_eq!(get_guest_code(&f, "dev").await, Some(ErrorCode::NotFound));
    assert_eq!(get_guest_code(&f, ID).await, Some(ErrorCode::NotFound));
    assert_eq!(
        get_guest_code(&f, "Not A Name").await,
        Some(ErrorCode::InvalidArgument)
    );
    let missing = f
        .proxy
        .guest_service()
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidArgument);

    f.gates.sync(&record("reserved", None, None));
    assert_eq!(
        get_guest_code(&f, "dev").await,
        Some(ErrorCode::FailedPrecondition)
    );
    f.gates.sync(&record("running", Some("inc-1"), Some("op")));
    assert_eq!(
        get_guest_code(&f, "dev").await,
        Some(ErrorCode::FailedPrecondition)
    );
    f.gates.sync(&record("paused", Some("inc-1"), Some("op")));
    assert_eq!(
        get_guest_code(&f, ID).await,
        Some(ErrorCode::FailedPrecondition)
    );
    f.gates.sync(&record("running", Some("inc-1"), None));
    assert_eq!(get_guest_code(&f, "dev").await, None);
    assert_eq!(get_guest_code(&f, ID).await, None);

    let hold = f
        .proxy
        .sandbox_guest("dev")
        .hold(pb::HoldRequest {
            token: ID.into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(hold.code, ErrorCode::PermissionDenied);
    assert_eq!(f.fake.holds.load(Ordering::SeqCst), 0);

    let mut deleted = record("deleted", None, None);
    deleted.revision = 9;
    f.gates.sync(&deleted);
    assert_eq!(get_guest_code(&f, "dev").await, Some(ErrorCode::NotFound));
    assert_eq!(
        get_guest_code(&f, ID).await,
        Some(ErrorCode::FailedPrecondition)
    );
    assert_eq!(f.gates.id_of("dev"), None);
}

#[tokio::test]
async fn interactive_exec_is_forwarded_both_ways_including_half_close() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest("dev");
    let mut call = client.exec().await.unwrap();
    call.send(start(&["cat"])).await.unwrap();
    let first = call
        .message::<pb::ExecResponse>()
        .await
        .unwrap()
        .unwrap()
        .to_owned_message();
    assert!(matches!(
        first.event.as_option().unwrap().event,
        Some(Event::Started(_))
    ));
    assert_eq!(f.gates.active(ID), 1);
    call.send(stdin(b"hello")).await.unwrap();
    let echo = call
        .message::<pb::ExecResponse>()
        .await
        .unwrap()
        .unwrap()
        .to_owned_message();
    assert_eq!(
        echo.event.as_option().unwrap().event,
        Some(Event::Stdout(b"hello".to_vec()))
    );
    call.close_send();
    let last = call
        .message::<pb::ExecResponse>()
        .await
        .unwrap()
        .unwrap()
        .to_owned_message();
    assert_eq!(last.event.as_option().unwrap().clone(), exited(0));
    assert!(call.message::<pb::ExecResponse>().await.unwrap().is_none());
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
    assert!(!f.fake.cancelled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn cancelling_a_proxied_exec_cancels_the_guest_call_and_ends_admission() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest(ID);
    let mut call = client.exec().await.unwrap();
    call.send(start(&["sleep", "inf"])).await.unwrap();
    call.message::<pb::ExecResponse>().await.unwrap().unwrap();
    assert_eq!(f.gates.active(ID), 1);
    // Admission is closed by a fence; the open call keeps draining false.
    f.gates.sync(&record("running", Some("inc-1"), Some("op")));
    assert!(!f.gates.drain(ID, Duration::from_millis(50)).await);
    drop(call);
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
    for _ in 0..200 {
        if f.fake.cancelled.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(f.fake.cancelled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn run_files_and_directories_are_forwarded_on_one_connection() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest("dev");
    let mut run = client
        .run(pb::RunRequest {
            process: buffa::MessageField::some(pb::ProcessSpec {
                argv: vec!["tr".into()],
                ..Default::default()
            }),
            stdin: b"in".to_vec(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Some(message) = run.message::<pb::RunResponse>().await.unwrap() {
        events.push(
            message
                .to_owned_message()
                .event
                .as_option()
                .unwrap()
                .clone(),
        );
    }
    assert_eq!(
        events,
        vec![event(Event::Stdout(b"tr:in".to_vec())), exited(3)]
    );

    let parts = [
        Part::Header(Box::new(pb::WriteFileHeader {
            path: "/workspace/a".into(),
            ..Default::default()
        })),
        Part::Data(b"0123".to_vec()),
        Part::Data(b"456".to_vec()),
    ]
    .map(|part| pb::WriteFileRequest {
        part: Some(part),
        ..Default::default()
    });
    let written = client
        .write_file(futures_util::stream::iter(parts))
        .await
        .unwrap()
        .into_owned();
    assert_eq!(written.bytes_written, 7);
    let mut read = client
        .read_file(pb::ReadFileRequest {
            path: "/workspace/a".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut data = Vec::new();
    while let Some(chunk) = read.message::<pb::ReadFileResponse>().await.unwrap() {
        data.extend(chunk.to_owned_message().data);
    }
    assert_eq!(data, b"0123456");
    let missing = client
        .read_file(pb::ReadFileRequest {
            path: "/nope".into(),
            ..Default::default()
        })
        .await;
    let code = match missing {
        Err(error) => error.code,
        Ok(mut stream) => {
            stream
                .message::<pb::ReadFileResponse>()
                .await
                .unwrap_err()
                .code
        }
    };
    assert_eq!(code, ErrorCode::NotFound);
    client
        .make_directory(pb::MakeDirectoryRequest {
            path: "/workspace/d".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.connections.load(Ordering::SeqCst), 1);
    assert_eq!(f.gates.active(ID), 0);
}

#[tokio::test]
async fn connections_belong_to_one_incarnation() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    assert_eq!(get_guest_code(&f, "dev").await, None);
    assert_eq!(get_guest_code(&f, "dev").await, None);
    assert_eq!(f.connections.load(Ordering::SeqCst), 1);
    // Host-internal calls bypass admission but not connectability.
    f.gates.sync(&record("running", Some("inc-1"), Some("op")));
    f.gates
        .client(ID)
        .unwrap()
        .hold(pb::HoldRequest::default())
        .await
        .unwrap();
    f.gates.disconnect(ID);
    assert!(f.gates.client(ID).is_err());
    f.gates.sync(&record("paused", Some("inc-1"), Some("op")));
    assert!(f.gates.client(ID).is_err());
    f.gates.reconnectable(ID);
    f.gates
        .client(ID)
        .unwrap()
        .release(pb::ReleaseRequest::default())
        .await
        .unwrap();
    assert_eq!(f.connections.load(Ordering::SeqCst), 2);
    // A new incarnation never reuses the old connection.
    f.gates.sync(&record("running", Some("inc-2"), None));
    assert_eq!(get_guest_code(&f, "dev").await, None);
    assert_eq!(f.connections.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn internal_readiness_probes_do_not_require_public_readiness() {
    let f = fixture();
    let mut starting = record("running", Some("inc-1"), None);
    starting.ready = false;
    f.gates.sync(&starting);
    assert_eq!(
        get_guest_code(&f, ID).await,
        Some(ErrorCode::FailedPrecondition)
    );
    f.gates
        .client_for(ID, "inc-1")
        .unwrap()
        .get_guest(pb::GetGuestRequest::default())
        .await
        .unwrap();
    assert!(f.gates.client_for(ID, "inc-2").is_err());
    assert_eq!(f.fake.probes.load(Ordering::SeqCst), 1);
    assert_eq!(f.gates.active(ID), 0);

    starting.ready = true;
    starting.observed_generation = starting.generation - 1;
    starting.status_version += 1;
    f.gates.sync(&starting);
    assert_eq!(
        get_guest_code(&f, ID).await,
        Some(ErrorCode::FailedPrecondition)
    );
    starting.observed_generation = starting.generation;
    starting.status_version += 1;
    f.gates.sync(&starting);
    assert_eq!(get_guest_code(&f, ID).await, None);
}

#[tokio::test]
async fn old_clients_and_active_streams_are_fenced_before_replacement() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let old = f.gates.client_for(ID, "inc-1").unwrap();
    let mut call = old.exec().await.unwrap();
    call.send(start(&["cat"])).await.unwrap();
    call.message::<pb::ExecResponse>().await.unwrap().unwrap();
    assert_eq!(f.connections.load(Ordering::SeqCst), 1);

    let mut replacement = record("running", Some("inc-2"), None);
    replacement.generation += 1;
    replacement.observed_generation = replacement.generation;
    f.gates.sync(&replacement);
    let ended = tokio::time::timeout(Duration::from_secs(2), call.message::<pb::ExecResponse>())
        .await
        .expect("an obsolete stream remained connected");
    assert!(ended.is_err());
    assert!(
        tokio::time::timeout(
            Duration::from_secs(2),
            old.get_guest(pb::GetGuestRequest::default())
        )
        .await
        .expect("an obsolete client hung")
        .is_err()
    );
    assert!(f.gates.client_for(ID, "inc-1").is_err());
    assert_eq!(get_guest_code(&f, ID).await, None);
    assert_eq!(f.connections.load(Ordering::SeqCst), 2);
    assert!(
        eventually(Duration::from_secs(2), || f
            .fake
            .cancelled
            .load(Ordering::SeqCst))
        .await
    );
}

#[tokio::test]
async fn stale_gate_updates_and_incarnation_actions_cannot_touch_replacement() {
    let f = fixture();
    let old = record("running", Some("inc-1"), None);
    f.gates.sync(&old);
    let mut current = record("running", Some("inc-2"), Some("new-op"));
    current.generation += 1;
    current.observed_generation = current.generation;
    current.status_version += 1;
    f.gates.sync(&current);
    f.gates.sync(&old);
    f.gates.disconnect_for(ID, "inc-1");
    assert!(f.gates.client_for(ID, "inc-2").is_ok());
    assert!(f.gates.admit(ID).is_err());

    f.gates.disconnect_for(ID, "inc-2");
    f.gates.reconnectable_for(ID, "inc-1");
    assert!(f.gates.client_for(ID, "inc-2").is_err());
    f.gates.reconnectable_for(ID, "inc-2");
    assert!(f.gates.client_for(ID, "inc-2").is_ok());
    assert!(f.gates.admit(ID).is_err());

    let mut stale_status = current.clone();
    current.status_version += 1;
    f.gates.sync(&current);
    stale_status.fence = None;
    stale_status.ready = true;
    f.gates.sync(&stale_status);
    assert!(f.gates.admit(ID).is_err());
}

#[tokio::test]
async fn admission_drops_and_drains_are_owned_by_the_captured_incarnation() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let old = f.gates.admit(ID).unwrap();
    let drain = f.gates.drain(ID, Duration::from_secs(2));
    tokio::pin!(drain);
    assert!(futures_util::poll!(drain.as_mut()).is_pending());

    f.gates.sync(&record("running", Some("inc-2"), None));
    assert_eq!(f.gates.active(ID), 0);
    let current = f.gates.admit(ID).unwrap();
    assert_eq!(f.gates.active(ID), 1);
    drop(old);
    assert_eq!(
        f.gates.active(ID),
        1,
        "old admission decremented the replacement"
    );
    assert!(
        drain.await,
        "a replacement's admission delayed the old drain"
    );
    assert!(!f.gates.drain(ID, Duration::from_millis(5)).await);
    drop(current);
    assert!(f.gates.drain(ID, Duration::from_millis(5)).await);
}

#[tokio::test]
async fn runtime_open_failure_is_only_an_exact_incarnation_hint() {
    let gates = Gates::new(Arc::new(RuntimeConnector {
        runsc: None,
        firecracker: None,
    }));
    let desired = record("running", Some("inc-1"), None);
    let before = serde_json::to_value(&desired).unwrap();
    gates.sync(&desired);
    let mut failures = gates.subscribe_failures();
    assert!(
        gates
            .client_for(ID, "inc-1")
            .unwrap()
            .get_guest(pb::GetGuestRequest::default())
            .await
            .is_err()
    );
    let failure = tokio::time::timeout(Duration::from_secs(2), failures.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        failure,
        GuestFailure {
            sandbox: ID.into(),
            incarnation: "inc-1".into()
        }
    );
    assert_eq!(serde_json::to_value(&desired).unwrap(), before);
    assert!(
        gates.admit(ID).is_ok(),
        "a connection hint changed admission"
    );
    assert!(gates.client_for(ID, "inc-1").is_ok());
}

#[tokio::test]
async fn failure_hints_are_bounded_and_stale_or_application_failures_are_ignored() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let old = f.gates.admit(ID).unwrap();
    f.gates.sync(&record("running", Some("inc-2"), None));
    let mut failures = f.gates.subscribe_failures();
    old.failed(&ConnectError::unavailable("old channel failed"));
    f.gates.guest_failed(ID, "inc-1");
    let current = f.gates.admit(ID).unwrap();
    current.failed(&ConnectError::failed_precondition("guest is busy"));
    current.failed(&ConnectError::new(
        ErrorCode::DeadlineExceeded,
        "caller deadline",
    ));
    assert!(matches!(
        failures.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    for _ in 0..FAILURE_HINTS + 32 {
        current.failed(&ConnectError::unavailable("channel failed"));
    }
    assert!(matches!(
        failures.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    assert_eq!(
        failures.recv().await.unwrap(),
        GuestFailure {
            sandbox: ID.into(),
            incarnation: "inc-2".into()
        }
    );
    assert!(
        f.gates.admit(ID).is_ok(),
        "failure hints mutated admission or desired state"
    );
}

#[tokio::test]
async fn transport_eof_emits_one_hint_but_intentional_fencing_emits_none() {
    use tokio::io::AsyncReadExt;
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let mut failures = f.gates.subscribe_failures();
    let (client, server) = tokio::io::duplex(16);
    let owner = GuestFailure {
        sandbox: ID.into(),
        incarnation: "inc-1".into(),
    };
    let fence = Arc::new(ConnectionFence::default());
    let mut stream = GuestStream::new(client, Arc::downgrade(&f.gates), owner.clone(), fence);
    drop(server);
    let mut bytes = [0; 1];
    assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
    assert_eq!(failures.recv().await.unwrap(), owner);
    assert_eq!(stream.read(&mut bytes).await.unwrap(), 0);
    assert!(matches!(
        failures.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));

    let (client, _server) = tokio::io::duplex(16);
    let fence = Arc::new(ConnectionFence::default());
    let mut stream = GuestStream::new(client, Arc::downgrade(&f.gates), owner, fence.clone());
    let read = stream.read(&mut bytes);
    tokio::pin!(read);
    assert!(futures_util::poll!(read.as_mut()).is_pending());
    fence.close();
    assert!(read.await.is_err());
    assert!(matches!(
        failures.try_recv(),
        Err(broadcast::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn a_cancelled_proxied_write_is_never_committed() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest("dev");
    let (tx, rx) = mpsc::channel::<pb::WriteFileRequest>(4);
    let requests = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let call = tokio::spawn(async move { client.write_file(requests).await.map(drop) });
    for part in [
        Part::Header(Box::new(pb::WriteFileHeader {
            path: "/workspace/partial".into(),
            ..Default::default()
        })),
        Part::Data(b"half".to_vec()),
    ] {
        tx.send(pb::WriteFileRequest {
            part: Some(part),
            ..Default::default()
        })
        .await
        .unwrap();
    }
    for _ in 0..200 {
        if f.gates.active(ID) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(f.gates.active(ID), 1);
    call.abort();
    let _ = call.await;
    drop(tx);
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(f.fake.files.lock().unwrap().is_empty());
}

#[tokio::test]
async fn connect_is_forwarded_both_ways_and_refusals_keep_their_code() {
    use pb::__buffa::oneof::connect_request::Part as In;
    use pb::__buffa::oneof::connect_response::Part as Out;
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest("dev");
    let request = |part| pb::ConnectRequest {
        part: Some(part),
        ..Default::default()
    };
    let start = |port| {
        In::Start(Box::new(pb::ConnectStart {
            port,
            ..Default::default()
        }))
    };
    let mut call = client.connect().await.unwrap();
    call.send(request(start(8080))).await.unwrap();
    let first = call
        .message::<pb::ConnectResponse>()
        .await
        .unwrap()
        .unwrap()
        .to_owned_message();
    assert!(matches!(first.part, Some(Out::Connected(_))));
    call.send(request(In::Data(b"ping".to_vec())))
        .await
        .unwrap();
    let echo = call
        .message::<pb::ConnectResponse>()
        .await
        .unwrap()
        .unwrap()
        .to_owned_message();
    assert_eq!(echo.part, Some(Out::Data(b"ping".to_vec())));
    call.close_send();
    assert!(
        call.message::<pb::ConnectResponse>()
            .await
            .unwrap()
            .is_none()
    );
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);

    let mut refused = client.connect().await.unwrap();
    refused.send(request(start(0))).await.unwrap();
    let error = refused.message::<pb::ConnectResponse>().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::Unavailable);
}

#[tokio::test]
async fn a_broken_caller_stream_fails_the_proxied_write_instead_of_hanging() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest("dev");
    // Larger than the proxy's inbound message limit: its request stream
    // yields an error after the header.
    let parts = [
        Part::Header(Box::new(pb::WriteFileHeader {
            path: "/workspace/huge".into(),
            ..Default::default()
        })),
        Part::Data(vec![0; 5 << 20]),
    ]
    .map(|part| pb::WriteFileRequest {
        part: Some(part),
        ..Default::default()
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        client.write_file(futures_util::stream::iter(parts)),
    )
    .await
    .expect("the proxied write hung on its caller's stream error");
    let error = outcome.unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted, "{error}");
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
    assert!(f.fake.files.lock().unwrap().is_empty());
}

/// Polls `condition` until it holds or `limit` passes.
async fn eventually(limit: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    while !condition() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}

/// A broken caller stream (an oversized stdin message) ends a proxied Exec
/// with the caller's error and cancels the guest's process, instead of
/// keeping the call and its admission open until the process exits (F60).
#[tokio::test]
async fn a_broken_caller_stream_fails_the_proxied_exec_and_cancels_it() {
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest(ID);
    let mut call = client.exec().await.unwrap();
    call.send(start(&["cat"])).await.unwrap();
    call.message::<pb::ExecResponse>().await.unwrap().unwrap();
    assert_eq!(f.gates.active(ID), 1);
    // Larger than the proxy's inbound message limit.
    let _ = call.send(stdin(&vec![0; 5 << 20])).await;
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match call.message::<pb::ExecResponse>().await {
                Ok(Some(_)) => continue,
                other => return other.map(|m| m.is_some()),
            }
        }
    })
    .await
    .expect("the proxied exec hung on its caller's stream error");
    let error = ended.unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted, "{error}");
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
    assert!(
        eventually(Duration::from_secs(2), || f
            .fake
            .cancelled
            .load(Ordering::SeqCst))
        .await,
        "the guest's exec was not cancelled"
    );
}

/// The same for a proxied Connect (F60).
#[tokio::test]
async fn a_broken_caller_stream_fails_the_proxied_connect() {
    use pb::__buffa::oneof::connect_request::Part as In;
    let f = fixture();
    f.gates.sync(&record("running", Some("inc-1"), None));
    let client = f.proxy.sandbox_guest(ID);
    let request = |part| pb::ConnectRequest {
        part: Some(part),
        ..Default::default()
    };
    let mut call = client.connect().await.unwrap();
    call.send(request(In::Start(Box::new(pb::ConnectStart {
        port: 8080,
        ..Default::default()
    }))))
    .await
    .unwrap();
    call.message::<pb::ConnectResponse>()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(f.gates.active(ID), 1);
    let _ = call.send(request(In::Data(vec![0; 5 << 20]))).await;
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match call.message::<pb::ConnectResponse>().await {
                Ok(Some(_)) => continue,
                other => return other.map(|m| m.is_some()),
            }
        }
    })
    .await
    .expect("the proxied connect hung on its caller's stream error");
    let error = ended.unwrap_err();
    assert_eq!(error.code, ErrorCode::ResourceExhausted, "{error}");
    assert!(f.gates.drain(ID, Duration::from_secs(2)).await);
}

/// A catalog record whose runtime handle predates `profile` still loads (F58).
#[test]
fn records_with_handles_from_before_profiles_still_decode() {
    let mut value = serde_json::to_value(record("running", Some("inc-1"), None)).unwrap();
    value["runtime"]
        .as_object_mut()
        .unwrap()
        .remove("profile")
        .unwrap();
    let decoded: SandboxRecord = serde_json::from_value(value).unwrap();
    assert_eq!(
        decoded.runtime.unwrap().profile,
        crate::runtime::SECURITY_PROFILE
    );
}

/// GetSandbox and ListSandboxes report a recorded error without host paths.
#[test]
fn a_sandbox_error_never_names_the_data_directory() {
    let dir = crate::error::test_data_dir();
    let mut failed = record("recovery_required", None, Some("op"));
    failed.error = Some(format!(
        "create working set: {dir}/working/x: No space left on device"
    ));
    let error = failed.to_pb("host").error;
    assert_eq!(
        error,
        "create working set: <data_dir>/working/x: No space left on device"
    );
}

#[test]
fn the_checkpoint_is_reported_only_while_it_is_selected() {
    let mut running = record("running", Some("inc-1"), None);
    running.checkpoint = Some("gen-1".into());
    let pb = running.to_pb("host");
    assert_eq!(pb.checkpoint_id, "");
    assert_eq!(
        pb.checkpoint_residency.as_known(),
        Some(pb::Residency::RESIDENCY_UNSPECIFIED)
    );
    let mut suspended = running.clone();
    suspended.state = "suspended".into();
    suspended.runtime = None;
    let pb = suspended.to_pb("host");
    assert_eq!(pb.checkpoint_id, "gen-1");
    assert_eq!(
        pb.checkpoint_residency.as_known(),
        Some(pb::Residency::RESIDENCY_LOCAL)
    );
}
