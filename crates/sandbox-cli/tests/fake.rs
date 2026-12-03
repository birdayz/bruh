//! The CLI against an in-process fake host (host services + the GuestService
//! proxy) on a temporary Unix socket. No root, no network.

use bruh_sandbox_api::client::Channel;
use bruh_sandbox_api::pb;
use bruh_sandbox_api::service::{
    GuestService, GuestServiceExt, HostService, HostServiceExt, OperationService,
    OperationServiceExt, SandboxService, SandboxServiceExt, SnapshotService, SnapshotServiceExt,
};
use bruh_sandbox_cli::{Io, Target, args::Cli};
use connectrpc::{
    ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use futures_util::StreamExt;
use pb::__buffa::oneof::exec_request::Input;
use pb::__buffa::oneof::process_event::Event;
use pb::__buffa::oneof::write_file_request::Part;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use tokio::io::AsyncWrite;

// ---------------------------------------------------------------- the fake

#[derive(Default)]
struct State {
    sandboxes: Vec<pb::Sandbox>,
    /// (sandbox header, path) → contents.
    files: BTreeMap<(String, String), Vec<u8>>,
    directories: Vec<(String, String, bool)>,
    /// The `bruh-sandbox-id` header of each guest call.
    routed: Vec<String>,
    resource_requests: bool,
    disk_size: bool,
    default_runtime: Option<pb::Runtime>,
    resource_pool: Option<pb::ResourcePoolStatus>,
    host_checks: Vec<bool>,
    last_reserve: Option<pb::ReserveSandboxRequest>,
    last_create: Option<pb::CreateSandboxRequest>,
    last_lifecycle: Option<(String, String, Option<u64>)>,
    lifecycle_operation: Option<pb::Operation>,
    create_operation: Option<pb::Operation>,
    delete_operation: Option<pb::Operation>,
    last_list: Option<pb::ListSandboxesRequest>,
    last_spec: Option<pb::ProcessSpec>,
    top_calls: u64,
}

#[derive(Default)]
struct Fake(Mutex<State>);

/// `hang` processes whose Exec was cancelled by the client.
static HANGS_CANCELLED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn sandbox(id: &str, name: &str, state: pb::SandboxState) -> pb::Sandbox {
    pb::Sandbox {
        id: id.into(),
        name: name.into(),
        state: state.into(),
        revision: 1,
        spec: pb::SandboxSpec {
            image: "debian:13".into(),
            ..Default::default()
        }
        .into(),
        create_time: "2026-01-01T00:00:00Z".into(),
        ..Default::default()
    }
}

const ID: &str = "0b5c3f3e-8f0e-4b1e-9a8e-6f0a7e1d2c3b";

fn ready_for_top(sandbox: &mut pb::Sandbox) {
    sandbox.generation = 1;
    sandbox.incarnation_id = "top-incarnation".into();
    sandbox.spec.get_or_insert_default().execution =
        pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING.into();
    sandbox.status = pb::SandboxStatus {
        observed_generation: 1,
        phase: pb::SandboxState::SANDBOX_STATE_RUNNING.into(),
        observed_at: "2026-01-01T00:00:00Z".into(),
        incarnation_id: "top-incarnation".into(),
        conditions: vec![pb::SandboxCondition {
            r#type: "Ready".into(),
            status: pb::ConditionStatus::CONDITION_STATUS_TRUE.into(),
            observed_generation: 1,
            incarnation_id: "top-incarnation".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
}

impl Fake {
    fn find(&self, key: &str) -> Result<pb::Sandbox, ConnectError> {
        self.0
            .lock()
            .unwrap()
            .sandboxes
            .iter()
            .find(|s| s.id == key || s.name == key)
            .cloned()
            .ok_or_else(|| ConnectError::not_found(format!("no sandbox {key:?}")))
    }

    /// The sandbox a proxied call is for; empty for a direct guest call.
    fn route(&self, ctx: &RequestContext) -> Result<String, ConnectError> {
        let header = ctx
            .header(bruh_sandbox_api::SANDBOX_HEADER)
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default();
        self.0.lock().unwrap().routed.push(header.clone());
        if !header.is_empty() {
            self.find(&header)?;
        }
        Ok(header)
    }

    fn transition(
        &self,
        key: &str,
        request_id: &str,
        expected: Option<u64>,
        action: &str,
        to: pb::SandboxState,
    ) -> Result<pb::Sandbox, ConnectError> {
        let mut state = self.0.lock().unwrap();
        state.last_lifecycle = Some((action.into(), request_id.into(), expected));
        let sandbox = state
            .sandboxes
            .iter_mut()
            .find(|s| s.id == key || s.name == key)
            .ok_or_else(|| ConnectError::not_found(format!("no sandbox {key:?}")))?;
        if let Some(expected) = expected
            && expected != sandbox.revision
        {
            return Err(ConnectError::aborted(format!(
                "revision is {}, not {expected}",
                sandbox.revision
            )));
        }
        sandbox.state = to.into();
        sandbox.revision += 1;
        sandbox.operation_id = request_id.into();
        Ok(sandbox.clone())
    }
}

fn event(event: Event) -> pb::ProcessEvent {
    pb::ProcessEvent {
        event: Some(event),
        ..Default::default()
    }
}

fn exited(code: i32, signal: i32, timed_out: bool) -> Event {
    Event::Exited(Box::new(pb::ProcessExited {
        exit_code: code,
        signal,
        timed_out,
        ..Default::default()
    }))
}

/// The scripted programs: what a process does given its spec and stdin.
fn program(spec: &pb::ProcessSpec, stdin: &[u8]) -> Vec<Event> {
    let started = Event::Started(Box::new(pb::ProcessStarted {
        pid: 7,
        ..Default::default()
    }));
    if !spec.shell.is_empty() {
        if spec.shell.contains("==LOADAVG==") {
            return vec![
                started,
                Event::Stdout(
                    b"==LOADAVG==\n1.50 0.80 0.40 2/120 99\n\
                      ==UPTIME==\n3600.00 7000.00\n\
                      ==STAT==\ncpu  200 0 100 700 50 0 0 20 0 0\n\
                      ==MEMINFO==\nMemTotal: 8388608 kB\nMemFree: 2097152 kB\nMemAvailable: 5242880 kB\nBuffers: 262144 kB\nCached: 3145728 kB\n\
                      ==VMSTAT==\npgmajfault 12\nworkingset_refault_file 340\n\
                      ==DF==\n/dev/vda 137438953472 34359738368 103079215104 26% /\n\
                      ==DISKSTAT==\nvda 10 0 2048 10 20 0 4096 20 0 100 30\n\
                      ==PS==\n 42 R 99.0 524288 00:12 bazel build //...\n"
                        .to_vec(),
                ),
                exited(0, 0, false),
            ];
        }
        return vec![
            started,
            Event::Stdout(format!("shell: {}\n", spec.shell).into_bytes()),
            exited(0, 0, false),
        ];
    }
    let args = spec.argv[1..].join(" ");
    match spec.argv[0].as_str() {
        "echo" => vec![
            started,
            Event::Stdout(format!("{args}\n").into_bytes()),
            exited(0, 0, false),
        ],
        "fail" => vec![
            started,
            Event::Stdout(b"partial\n".to_vec()),
            Event::Stderr(b"boom\n".to_vec()),
            exited(3, 0, false),
        ],
        "killed" => vec![started, exited(137, 9, false)],
        "sleep" => vec![started, exited(137, 9, true)],
        "cat" => vec![started, Event::Stdout(stdin.to_vec()), exited(0, 0, false)],
        "tty" => {
            let size = spec.terminal.as_option().map(|t| (t.rows, t.columns));
            vec![
                started,
                Event::Stdout(format!("{size:?}\n").into_bytes()),
                exited(0, 0, false),
            ]
        }
        "env" => {
            let mut pairs: Vec<_> = spec
                .environment
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            pairs.sort();
            vec![
                started,
                Event::Stdout(
                    format!(
                        "{} cwd={} timeout={}\n",
                        pairs.join(","),
                        spec.working_directory,
                        spec.timeout_ms
                    )
                    .into_bytes(),
                ),
                exited(0, 0, false),
            ]
        }
        // No exit status: the stream just ends.
        "vanish" => vec![started],
        // Started, then nothing until cancelled.
        "hang" => vec![started],
        _ => vec![started, exited(127, 0, false)],
    }
}

#[allow(refining_impl_trait)]
impl HostService for Fake {
    async fn get_host(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetHostRequest>,
    ) -> ServiceResult<pb::GetHostResponse> {
        let (resource_requests, disk_size, default_runtime, resource_pool) = {
            let mut state = self.0.lock().unwrap();
            state.host_checks.push(request.check);
            (
                state.resource_requests,
                state.disk_size,
                state.default_runtime,
                state.resource_pool.clone(),
            )
        };
        Response::ok(pb::GetHostResponse {
            host: pb::Host {
                id: "host-1".into(),
                version: "0.1.0".into(),
                runtime: "runsc release-20261026.0".into(),
                sandboxes: 1,
                max_sandboxes: 16,
                free_bytes: 4 << 30,
                resource_pool: resource_pool.into(),
                capabilities: pb::HostCapabilities {
                    pause: true,
                    snapshots: true,
                    resource_requests,
                    disk_size,
                    runtimes: default_runtime.into_iter().map(Into::into).collect(),
                    network_modes: vec![
                        pb::NetworkMode::NETWORK_MODE_NONE.into(),
                        pb::NetworkMode::NETWORK_MODE_FULL.into(),
                    ],
                    ..Default::default()
                }
                .into(),
                check_error: if request.check {
                    "runtime probe failed".into()
                } else {
                    String::new()
                },
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
    }

    async fn top(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::TopRequest>,
    ) -> ServiceResult<pb::TopResponse> {
        let wanted = request.to_owned_message().sandbox;
        let (call, sandboxes) = {
            let mut state = self.0.lock().unwrap();
            state.top_calls += 1;
            let call = state.top_calls;
            let sandboxes: Vec<pb::Sandbox> = if wanted.is_empty() {
                state.sandboxes.clone()
            } else {
                vec![
                    state
                        .sandboxes
                        .iter()
                        .find(|s| s.id == wanted || s.name == wanted)
                        .cloned()
                        .ok_or_else(|| ConnectError::not_found(format!("no sandbox {wanted:?}")))?,
                ]
            };
            (call, sandboxes)
        };
        let entries = sandboxes
            .into_iter()
            .map(|mut s| {
                if s.effective_resources.is_unset() {
                    s.effective_resources = pb::Resources {
                        cpu_millis: 8000,
                        memory_bytes: 16 << 30,
                        cpu_request_millis: 4000,
                        memory_request_bytes: 8 << 30,
                        pids_limit: 4096,
                        ..Default::default()
                    }
                    .into();
                }
                pb::SandboxTop {
                    sandbox: s.into(),
                    active_calls: 2,
                    cgroup: pb::CgroupSample {
                        cpu_usage_usec: call * 500_000,
                        cpu_nr_periods: call * 10,
                        cpu_nr_throttled: call,
                        memory_current_bytes: 6 << 30,
                        memory_peak_bytes: 8 << 30,
                        memory_high_events: 3,
                        io_read_bytes: call * (10 << 20),
                        io_write_bytes: call * (20 << 20),
                        pids_current: 45,
                        ..Default::default()
                    }
                    .into(),
                    firecracker: pb::FirecrackerTop {
                        vmm_state: "R".into(),
                        vmm_rss_bytes: 6 << 30,
                        balloon_managed: true,
                        balloon_actual_bytes: 512 << 20,
                        balloon_target_bytes: 512 << 20,
                        ..Default::default()
                    }
                    .into(),
                    ..Default::default()
                }
            })
            .collect();
        Response::ok(pb::TopResponse {
            monotonic_ns: call * 250_000_000,
            host_available_memory_bytes: 20 << 30,
            host_free_disk_bytes: 500 << 30,
            pool: pb::PoolTop {
                cpu_millis: 20_000,
                memory_bytes: 40 << 30,
                memory_high_bytes: 36 << 30,
                minimum_available_bytes: 4 << 30,
                cgroup: pb::CgroupSample {
                    cpu_usage_usec: call * 500_000,
                    cpu_nr_periods: call * 10,
                    memory_current_bytes: 24 << 30,
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }
            .into(),
            sandboxes: entries,
            ..Default::default()
        })
    }
}

#[allow(refining_impl_trait)]
impl SandboxService for Fake {
    async fn reserve_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReserveSandboxRequest>,
    ) -> ServiceResult<pb::ReserveSandboxResponse> {
        let request = request.to_owned_message();
        let mut state = self.0.lock().unwrap();
        if state.sandboxes.iter().any(|s| s.name == request.name) {
            return Err(ConnectError::already_exists(format!(
                "a sandbox is named {:?}",
                request.name
            )));
        }
        let mut reserved = sandbox(
            if request.sandbox_id.is_empty() {
                ID
            } else {
                &request.sandbox_id
            },
            &request.name,
            pb::SandboxState::SANDBOX_STATE_RESERVED,
        );
        reserved.spec = request.spec.clone();
        state.sandboxes.push(reserved.clone());
        state.last_reserve = Some(request);
        Response::ok(pb::ReserveSandboxResponse {
            sandbox: reserved.into(),
            ..Default::default()
        })
    }

    async fn create_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateSandboxRequest>,
    ) -> ServiceResult<pb::CreateSandboxResponse> {
        let request = request.to_owned_message();
        let mut state = self.0.lock().unwrap();
        if state.sandboxes.iter().any(|s| s.name == request.name) {
            return Err(ConnectError::already_exists(format!(
                "a sandbox is named {:?}",
                request.name
            )));
        }
        let mut created = sandbox(
            if request.sandbox_id.is_empty() {
                ID
            } else {
                &request.sandbox_id
            },
            &request.name,
            pb::SandboxState::SANDBOX_STATE_RUNNING,
        );
        created.labels = request.labels.clone();
        created.spec = request.spec.clone();
        state.sandboxes.push(created.clone());
        state.last_create = Some(request);
        Response::ok(pb::CreateSandboxResponse {
            operation: state.create_operation.clone().into(),
            sandbox: created.into(),
            ..Default::default()
        })
    }

    async fn get_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetSandboxRequest>,
    ) -> ServiceResult<pb::GetSandboxResponse> {
        Response::ok(pb::GetSandboxResponse {
            sandbox: self.find(request.sandbox)?.into(),
            ..Default::default()
        })
    }

    async fn list_sandboxes(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListSandboxesRequest>,
    ) -> ServiceResult<pb::ListSandboxesResponse> {
        let request = request.to_owned_message();
        let mut state = self.0.lock().unwrap();
        let sandboxes = state
            .sandboxes
            .iter()
            .filter(|s| {
                request
                    .labels
                    .iter()
                    .all(|(k, v)| s.labels.get(k) == Some(v))
            })
            .cloned()
            .collect();
        state.last_list = Some(request);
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
        let found = self.find(request.sandbox)?;
        let mut state = self.0.lock().unwrap();
        if state.delete_operation.as_ref().is_none_or(|operation| {
            bruh_sandbox_api::lifecycle::outcome(operation)
                == pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED
        }) {
            state.sandboxes.retain(|s| s.id != found.id);
        }
        Response::ok(pb::DeleteSandboxResponse {
            operation: state.delete_operation.clone().into(),
            ..Default::default()
        })
    }

    async fn pause_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::PauseSandboxRequest>,
    ) -> ServiceResult<pb::PauseSandboxResponse> {
        let sandbox = self.transition(
            request.sandbox,
            request.request_id,
            request.expected_revision,
            "pause",
            pb::SandboxState::SANDBOX_STATE_PAUSED,
        )?;
        Response::ok(pb::PauseSandboxResponse {
            sandbox: sandbox.into(),
            operation: self.0.lock().unwrap().lifecycle_operation.clone().into(),
            ..Default::default()
        })
    }

    async fn start_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StartSandboxRequest>,
    ) -> ServiceResult<pb::StartSandboxResponse> {
        let sandbox = self.transition(
            request.sandbox,
            request.request_id,
            request.expected_revision,
            "start",
            pb::SandboxState::SANDBOX_STATE_RUNNING,
        )?;
        Response::ok(pb::StartSandboxResponse {
            sandbox: sandbox.into(),
            operation: self.0.lock().unwrap().lifecycle_operation.clone().into(),
            ..Default::default()
        })
    }

    async fn suspend_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SuspendSandboxRequest>,
    ) -> ServiceResult<pb::SuspendSandboxResponse> {
        let sandbox = self.transition(
            request.sandbox,
            request.request_id,
            request.expected_revision,
            "suspend",
            pb::SandboxState::SANDBOX_STATE_SUSPENDED,
        )?;
        Response::ok(pb::SuspendSandboxResponse {
            sandbox: sandbox.into(),
            operation: self.0.lock().unwrap().lifecycle_operation.clone().into(),
            ..Default::default()
        })
    }
}

fn snapshot(name: &str) -> pb::Snapshot {
    pb::Snapshot {
        id: "5e1f0c55-0000-4000-8000-000000000001".into(),
        name: name.into(),
        source_sandbox_id: ID.into(),
        residency: pb::Residency::RESIDENCY_LOCAL.into(),
        create_time: "2026-01-02T00:00:00Z".into(),
        ..Default::default()
    }
}

#[allow(refining_impl_trait)]
impl SnapshotService for Fake {
    async fn create_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateSnapshotRequest>,
    ) -> ServiceResult<pb::CreateSnapshotResponse> {
        let source = self.find(request.sandbox)?;
        if source.state.as_known() != Some(pb::SandboxState::SANDBOX_STATE_SUSPENDED) {
            return Err(ConnectError::failed_precondition(
                "the sandbox is not suspended",
            ));
        }
        Response::ok(pb::CreateSnapshotResponse {
            snapshot: snapshot(request.name).into(),
            ..Default::default()
        })
    }

    async fn get_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetSnapshotRequest>,
    ) -> ServiceResult<pb::GetSnapshotResponse> {
        if request.snapshot != "base" {
            return Err(ConnectError::not_found("no such snapshot"));
        }
        Response::ok(pb::GetSnapshotResponse {
            snapshot: snapshot("base").into(),
            ..Default::default()
        })
    }

    async fn list_snapshots(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListSnapshotsRequest>,
    ) -> ServiceResult<pb::ListSnapshotsResponse> {
        Response::ok(pb::ListSnapshotsResponse {
            snapshots: vec![snapshot("base")],
            ..Default::default()
        })
    }

    async fn delete_snapshot(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::DeleteSnapshotRequest>,
    ) -> ServiceResult<pb::DeleteSnapshotResponse> {
        Err(ConnectError::failed_precondition("referenced by a sandbox"))
    }
}

#[allow(refining_impl_trait)]
impl OperationService for Fake {
    async fn get_operation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetOperationRequest>,
    ) -> ServiceResult<pb::GetOperationResponse> {
        Response::ok(pb::GetOperationResponse {
            operation: pb::Operation {
                id: request.operation_id.into(),
                action: "pause".into(),
                target: ID.into(),
                state: pb::OperationState::OPERATION_STATE_FAILED.into(),
                error_code: "unavailable".into(),
                error_message: "guest busy".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
    }
}

#[allow(refining_impl_trait)]
impl GuestService for Fake {
    async fn exec(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<pb::ExecRequest>,
    ) -> ServiceResult<ServiceStream<pb::ExecResponse>> {
        self.route(&ctx)?;
        let first = requests
            .next()
            .await
            .ok_or_else(|| ConnectError::invalid_argument("no start"))??
            .to_owned_message();
        let Some(Input::Start(spec)) = first.input else {
            return Err(ConnectError::invalid_argument(
                "first message must be start",
            ));
        };
        self.0.lock().unwrap().last_spec = Some((*spec).clone());
        // Collect stdin until half-close, then play the program.
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            let mut stdin = vec![];
            while let Some(Ok(message)) = requests.next().await {
                if let Some(Input::Stdin(data)) = message.to_owned_message().input {
                    stdin.extend(data);
                }
            }
            for e in program(&spec, &stdin) {
                let response = pb::ExecResponse {
                    event: event(e).into(),
                    ..Default::default()
                };
                if tx.send(Ok(response)).await.is_err() {
                    return;
                }
            }
            if spec.argv.first().map(String::as_str) == Some("hang") {
                // Runs until the call is cancelled, as guestd kills it then.
                tx.closed().await;
                HANGS_CANCELLED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        Response::stream_ok(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|m| (m, rx))
        }))
    }

    async fn run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::RunRequest>,
    ) -> ServiceResult<ServiceStream<pb::RunResponse>> {
        self.route(&ctx)?;
        let request = request.to_owned_message();
        let spec = request.process.clone().into_option().unwrap_or_default();
        self.0.lock().unwrap().last_spec = Some(spec.clone());
        let events: Vec<_> = program(&spec, &request.stdin)
            .into_iter()
            .map(|e| {
                Ok(pb::RunResponse {
                    event: event(e).into(),
                    ..Default::default()
                })
            })
            .collect();
        Response::stream_ok(futures_util::stream::iter(events))
    }

    async fn read_file(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ReadFileRequest>,
    ) -> ServiceResult<ServiceStream<pb::ReadFileResponse>> {
        let route = self.route(&ctx)?;
        let data = self
            .0
            .lock()
            .unwrap()
            .files
            .get(&(route, request.path.to_string()))
            .cloned()
            .ok_or_else(|| ConnectError::not_found(format!("no file {}", request.path)))?;
        // Small chunks, to exercise reassembly.
        let chunks: Vec<_> = data
            .chunks(1000)
            .map(|c| {
                Ok(pb::ReadFileResponse {
                    data: c.to_vec(),
                    ..Default::default()
                })
            })
            .collect();
        Response::stream_ok(futures_util::stream::iter(chunks))
    }

    async fn write_file(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<pb::WriteFileRequest>,
    ) -> ServiceResult<pb::WriteFileResponse> {
        let route = self.route(&ctx)?;
        let Some(Part::Header(header)) = requests
            .next()
            .await
            .ok_or_else(|| ConnectError::invalid_argument("no header"))??
            .to_owned_message()
            .part
        else {
            return Err(ConnectError::invalid_argument("header first"));
        };
        let mut data = vec![];
        let mut chunks = 0;
        while let Some(message) = requests.next().await {
            if let Some(Part::Data(chunk)) = message?.to_owned_message().part {
                assert!(chunk.len() <= 64 * 1024);
                chunks += 1;
                data.extend(chunk);
            }
        }
        let written = data.len() as u64;
        let key = format!(
            "{}|mode={:o}|parents={}|chunks={chunks}",
            header.path, header.mode, header.create_parents
        );
        let mut state = self.0.lock().unwrap();
        state
            .files
            .insert((route.clone(), header.path.clone()), data);
        state.directories.push((route, key, false));
        Response::ok(pb::WriteFileResponse {
            bytes_written: written,
            ..Default::default()
        })
    }

    async fn make_directory(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::MakeDirectoryRequest>,
    ) -> ServiceResult<pb::MakeDirectoryResponse> {
        let route = self.route(&ctx)?;
        if request.path == "/exists" && !request.parents {
            return Err(ConnectError::already_exists("/exists exists"));
        }
        self.0
            .lock()
            .unwrap()
            .directories
            .push((route, request.path.to_string(), request.parents));
        Response::ok(pb::MakeDirectoryResponse::default())
    }

    /// A real TCP connection from the test process, as guestd would make one
    /// inside the sandbox.
    async fn connect(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<pb::ConnectRequest>,
    ) -> ServiceResult<ServiceStream<pb::ConnectResponse>> {
        use pb::__buffa::oneof::connect_request::Part as Up;
        use pb::__buffa::oneof::connect_response::Part as Down;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        self.route(&ctx)?;
        let Some(Up::Start(start)) = requests
            .next()
            .await
            .ok_or_else(|| ConnectError::invalid_argument("no start"))??
            .to_owned_message()
            .part
        else {
            return Err(ConnectError::invalid_argument("start first"));
        };
        let host = if start.host.is_empty() {
            "127.0.0.1".to_string()
        } else {
            start.host.clone()
        };
        let stream = tokio::net::TcpStream::connect((host.as_str(), start.port as u16))
            .await
            .map_err(|e| {
                ConnectError::unavailable(format!("connect to {host}:{}: {e}", start.port))
            })?;
        let (mut reader, mut writer) = stream.into_split();
        tokio::spawn(async move {
            while let Some(Ok(message)) = requests.next().await {
                if let Some(Up::Data(data)) = message.to_owned_message().part
                    && writer.write_all(&data).await.is_err()
                {
                    return;
                }
            }
            let _ = writer.shutdown().await;
        });
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        tokio::spawn(async move {
            let connected = pb::ConnectResponse {
                part: Some(Down::Connected(Box::default())),
                ..Default::default()
            };
            if tx.send(Ok(connected)).await.is_err() {
                return;
            }
            let mut buffer = vec![0u8; 16 * 1024];
            while let Ok(n) = reader.read(&mut buffer).await {
                if n == 0 {
                    break;
                }
                let data = pb::ConnectResponse {
                    part: Some(Down::Data(buffer[..n].to_vec())),
                    ..Default::default()
                };
                if tx.send(Ok(data)).await.is_err() {
                    return;
                }
            }
        });
        Response::stream_ok(futures_util::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|m| (m, rx))
        }))
    }

    async fn get_guest(
        &self,
        ctx: RequestContext,
        _: ServiceRequest<'_, pb::GetGuestRequest>,
    ) -> ServiceResult<pb::GetGuestResponse> {
        self.route(&ctx)?;
        Response::ok(pb::GetGuestResponse {
            version: "0.1.0".into(),
            active_calls: 2,
            ..Default::default()
        })
    }

    async fn hold(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::HoldRequest>,
    ) -> ServiceResult<pb::HoldResponse> {
        Err(ConnectError::unimplemented("not proxied"))
    }

    async fn release(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ReleaseRequest>,
    ) -> ServiceResult<pb::ReleaseResponse> {
        Err(ConnectError::unimplemented("not proxied"))
    }
}

// ---------------------------------------------------------------- harness

struct Harness {
    _dir: tempfile::TempDir,
    socket: std::path::PathBuf,
    fake: Arc<Fake>,
}

async fn harness() -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("hostd.sock");
    let fake = Arc::new(Fake::default());
    fake.0.lock().unwrap().sandboxes.push({
        let mut s = sandbox(ID, "dev", pb::SandboxState::SANDBOX_STATE_RUNNING);
        s.labels.insert("team".into(), "a".into());
        s
    });
    let mut router = connectrpc::Router::new();
    router = HostServiceExt::register(fake.clone(), router);
    router = SandboxServiceExt::register(fake.clone(), router);
    router = SnapshotServiceExt::register(fake.clone(), router);
    router = OperationServiceExt::register(fake.clone(), router);
    router = GuestServiceExt::register(fake.clone(), router);
    let service = connectrpc::ConnectRpcService::new(router);
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let service = service.clone();
            tokio::spawn(async move {
                let _ = hyper_util::server::conn::auto::Builder::new(
                    hyper_util::rt::TokioExecutor::new(),
                )
                .serve_connection(
                    hyper_util::rt::TokioIo::new(stream),
                    hyper_util::service::TowerToHyperService::new(service),
                )
                .await;
            });
        }
    });
    Harness {
        _dir: dir,
        socket,
        fake,
    }
}

#[derive(Clone, Default)]
struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Buffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

impl AsyncWrite for Buffer {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct Outcome {
    code: i32,
    stdout: String,
    stdout_bytes: Vec<u8>,
    stderr: String,
}

impl Harness {
    /// Run the CLI through the "host" (the fake) or, with `--guest` in the
    /// arguments, against it as a guest.
    async fn cli(&self, args: &[&str], stdin: &[u8]) -> Outcome {
        let cli =
            Cli::parse_args(std::iter::once("bruh sandbox").chain(args.iter().copied())).unwrap();
        self.run(cli, stdin).await
    }

    async fn run(&self, cli: Cli, stdin: &[u8]) -> Outcome {
        // The fake runs as this user; Channel::host would rightly refuse it.
        let channel = Channel::guest(&self.socket);
        let target = if cli.guest.is_some() {
            Target::Guest(channel)
        } else {
            Target::Host(channel)
        };
        let (stdout, stderr) = (Buffer::default(), Buffer::default());
        let mut io = Io {
            stdin: Box::new(std::io::Cursor::new(stdin.to_vec())),
            stdout: Box::new(stdout.clone()),
            stderr: Box::new(stderr.clone()),
            terminal: false,
            signals: false,
        };
        let code = bruh_sandbox_cli::run(cli, target, &mut io).await;
        Outcome {
            code,
            stdout: stdout.text(),
            stdout_bytes: stdout.0.lock().unwrap().clone(),
            stderr: stderr.text(),
        }
    }
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

// ---------------------------------------------------------------- tests

#[tokio::test]
async fn host_text_json_and_failed_check() {
    let h = harness().await;
    let out = h.cli(&["host"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("id            host-1\n"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("sandboxes     1/16\n"));
    assert!(out.stdout.contains("free          4 GiB\n"));
    assert!(out.stdout.contains("capabilities  pause,snapshots\n"));
    assert!(out.stdout.contains("network       none,full\n"));
    assert!(!out.stdout.contains("check error"));

    let out = h.cli(&["--json", "host"], b"").await;
    let value = json(&out.stdout);
    assert_eq!(value["host"]["id"], "host-1");
    assert_eq!(value["host"]["maxSandboxes"], 16);
    assert!(value["host"].get("resourcePool").is_none(), "{value}");

    let out = h.cli(&["host", "--check"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stdout.contains("check error   runtime probe failed"));
}

#[tokio::test]
async fn create_and_reserve_reject_empty_names_before_contacting_the_host() {
    for reserve_only in [false, true] {
        for explicit_id in [false, true] {
            let h = harness().await;
            let mut args = vec![
                "bruh sandbox",
                "create",
                "--name",
                "valid",
                "--cpu-request",
                "500",
            ];
            if reserve_only {
                args.push("--reserve-only");
            }
            if explicit_id {
                args.extend(["--id", ID]);
            }
            let mut cli = Cli::parse_args(args).unwrap();
            let bruh_sandbox_cli::args::Command::Create(create) = &mut cli.command else {
                panic!()
            };
            // Callers of the public run API can bypass argument parsing.
            create.name.clear();
            let out = h.run(cli, b"").await;
            assert_eq!(out.code, 1);
            assert!(out.stdout.is_empty());
            assert_eq!(out.stderr, "bruh sandbox: --name must not be empty\n");
            let state = h.fake.0.lock().unwrap();
            assert!(state.host_checks.is_empty());
            assert!(state.last_create.is_none() && state.last_reserve.is_none());
            assert_eq!(state.sandboxes.len(), 1);
        }
    }
}

#[tokio::test]
async fn create_and_reserve_forward_names_and_leave_uuid_allocation_to_the_host_unless_explicit() {
    const CHOSEN_ID: &str = "7d9d6c1e-1111-4222-8333-444455556666";
    for reserve_only in [false, true] {
        for explicit_id in [false, true] {
            let h = harness().await;
            let mut args = vec!["--json", "create", "--name", "caller-name"];
            if reserve_only {
                args.push("--reserve-only");
            }
            if explicit_id {
                args.extend(["--id", CHOSEN_ID]);
            }
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, 0, "{}", out.stderr);
            {
                let state = h.fake.0.lock().unwrap();
                let (name, id) = if reserve_only {
                    let request = state.last_reserve.as_ref().unwrap();
                    (&request.name, &request.sandbox_id)
                } else {
                    let request = state.last_create.as_ref().unwrap();
                    (&request.name, &request.sandbox_id)
                };
                assert_eq!(name, "caller-name");
                assert_eq!(id, if explicit_id { CHOSEN_ID } else { "" });
            }
            let expected_id = if explicit_id { CHOSEN_ID } else { ID };
            let value = json(&out.stdout);
            assert_eq!(value["sandbox"]["id"], expected_id);
            assert_eq!(value["sandbox"]["name"], "caller-name");
            assert!(uuid::Uuid::parse_str(value["sandbox"]["id"].as_str().unwrap()).is_ok());

            let out = h.cli(&["--json", "list"], b"").await;
            assert_eq!(out.code, 0, "{}", out.stderr);
            let value = json(&out.stdout);
            let listed = value["sandboxes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|sandbox| sandbox["name"] == "caller-name")
                .unwrap();
            assert_eq!(listed["id"], expected_id);
            let out = h.cli(&["list"], b"").await;
            assert_eq!(out.code, 0, "{}", out.stderr);
            assert!(
                out.stdout
                    .lines()
                    .any(|line| line.contains(" caller-name ")),
                "{}",
                out.stdout
            );
        }
    }
}

#[tokio::test]
async fn duplicate_names_are_reported_for_create_and_reserve_including_existing_reservations() {
    for existing_reservation in [false, true] {
        for reserve_only in [false, true] {
            let h = harness().await;
            let mut args = vec!["create", "--name", "taken"];
            if existing_reservation {
                args.push("--reserve-only");
            }
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, 0, "{}", out.stderr);

            let mut args = vec!["create", "--name", "taken"];
            if reserve_only {
                args.push("--reserve-only");
            }
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, 1);
            assert!(out.stdout.is_empty());
            assert!(
                out.stderr
                    .starts_with("bruh sandbox: already_exists: a sandbox is named \"taken\""),
                "{}",
                out.stderr
            );
            assert_eq!(h.fake.0.lock().unwrap().sandboxes.len(), 2);
        }
    }
}

#[tokio::test]
async fn create_passes_the_spec_and_prints_the_sandbox() {
    let h = harness().await;
    let out = h
        .cli(
            &[
                "create",
                "--name",
                "web",
                "--image",
                "debian:13",
                "--cpu",
                "1500",
                "--memory",
                "512M",
                "--pids",
                "64",
                "--from-snapshot",
                "base",
                "--label",
                "team=b",
                "--label",
                "tier=dev",
                "--network",
                "full",
            ],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let request = h.fake.0.lock().unwrap().last_create.clone().unwrap();
    assert_eq!(request.name, "web");
    assert!(
        request.sandbox_id.is_empty(),
        "the host must choose the UUID"
    );
    assert_eq!(request.spec.image, "debian:13");
    assert_eq!(request.spec.snapshot, "base");
    assert_eq!(
        request.spec.network.as_known(),
        Some(pb::NetworkMode::NETWORK_MODE_FULL)
    );
    assert_eq!(request.spec.resources.cpu_millis, 1500);
    assert_eq!(request.spec.resources.memory_bytes, 512 << 20);
    assert_eq!(request.spec.resources.cpu_request_millis, 0);
    assert_eq!(request.spec.resources.memory_request_bytes, 0);
    assert_eq!(request.spec.resources.pids_limit, 64);
    assert!(h.fake.0.lock().unwrap().host_checks.is_empty());
    assert_eq!(request.labels.len(), 2);
    assert!(
        out.stdout.starts_with(&format!(
            "id         {ID}\nname       web\nstate      running\n"
        )),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout
            .contains("resources  cpu 1500m, memory 512 MiB, pids 64\n")
    );
    assert!(out.stdout.contains("labels     team=b,tier=dev\n"));
    assert!(out.stdout.contains("network    full\n"));
    let out = h.cli(&["list", "--label", "team=b"], b"").await;
    assert!(out.stdout.lines().next().unwrap().contains(" NETWORK "));
    assert!(
        out.stdout.lines().nth(1).unwrap().contains(" web "),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.lines().nth(1).unwrap().contains(" full "),
        "{}",
        out.stdout
    );

    // A taken name: the Connect code and message, exit 1.
    let out = h.cli(&["create", "--name", "web"], b"").await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .starts_with("bruh sandbox: already_exists: a sandbox is named \"web\""),
        "{}",
        out.stderr
    );

    let out = h
        .cli(
            &[
                "--json",
                "create",
                "--reserve-only",
                "--name",
                "later",
                "--memory",
                "4G",
            ],
            b"",
        )
        .await;
    let value = json(&out.stdout);
    assert_eq!(value["sandbox"]["state"], "SANDBOX_STATE_RESERVED");
    // Without --network the mode is left to the host's default.
    assert!(value["sandbox"]["spec"].get("network").is_none(), "{value}");
    assert_eq!(
        value["sandbox"]["spec"]["resources"]["memoryBytes"],
        (4u64 << 30).to_string()
    );
}

#[tokio::test]
async fn create_and_reserve_forward_optional_requests_without_changing_caps() {
    for reserve_only in [false, true] {
        for (extra, cpu_request, memory_request) in [
            (vec![], 0, 0),
            (vec!["--cpu-request", "500"], 500, 0),
            (vec!["--memory-request", "512M"], 0, 512 << 20),
            (
                vec!["--cpu-request", "500", "--memory-request", "512M"],
                500,
                512 << 20,
            ),
        ] {
            let h = harness().await;
            h.fake.0.lock().unwrap().resource_requests = !extra.is_empty();
            let mut args = vec![
                "--json",
                "create",
                "--name",
                "burst",
                "--runtime",
                "firecracker",
                "--cpu",
                "4000",
                "--memory",
                "4G",
                "--pids",
                "64",
            ];
            if reserve_only {
                args.push("--reserve-only");
            }
            args.extend(extra);
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, 0, "{}", out.stderr);
            let state = h.fake.0.lock().unwrap();
            let spec = if reserve_only {
                &state.last_reserve.as_ref().unwrap().spec
            } else {
                &state.last_create.as_ref().unwrap().spec
            };
            assert_eq!(spec.runtime, pb::Runtime::RUNTIME_FIRECRACKER);
            assert_eq!(spec.resources.cpu_millis, 4000);
            assert_eq!(spec.resources.memory_bytes, 4 << 30);
            assert_eq!(spec.resources.cpu_request_millis, cpu_request);
            assert_eq!(spec.resources.memory_request_bytes, memory_request);
            assert_eq!(spec.resources.pids_limit, 64);
            assert_eq!(
                state.host_checks,
                if cpu_request != 0 || memory_request != 0 {
                    vec![false]
                } else {
                    vec![]
                }
            );
            let value = json(&out.stdout);
            let resources: pb::Resources =
                serde_json::from_value(value["sandbox"]["spec"]["resources"].clone()).unwrap();
            assert_eq!(&resources, &*spec.resources);
        }
    }
}

#[tokio::test]
async fn disk_capacity_requires_support_and_uses_the_selected_runtime() {
    for reserve in [false, true] {
        for (supported, default_runtime, explicit_runtime, succeeds) in [
            (false, pb::Runtime::RUNTIME_FIRECRACKER, true, false),
            (true, pb::Runtime::RUNTIME_GVISOR, true, true),
            (true, pb::Runtime::RUNTIME_FIRECRACKER, false, true),
            (true, pb::Runtime::RUNTIME_GVISOR, false, false),
        ] {
            let h = harness().await;
            {
                let mut state = h.fake.0.lock().unwrap();
                state.disk_size = supported;
                state.default_runtime = Some(default_runtime);
            }
            let mut args = vec![
                "--json", "create", "--name", "large", "--disk", "128G", "--memory", "8G",
            ];
            if reserve {
                args.push("--reserve-only");
            }
            if explicit_runtime {
                args.extend(["--runtime", "firecracker"]);
            }
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, if succeeds { 0 } else { 1 }, "{}", out.stderr);
            let state = h.fake.0.lock().unwrap();
            assert_eq!(state.host_checks, [false]);
            if succeeds {
                let spec = if reserve {
                    &state.last_reserve.as_ref().unwrap().spec
                } else {
                    &state.last_create.as_ref().unwrap().spec
                };
                assert_eq!(spec.resources.disk_bytes, 128 << 30);
                assert_eq!(spec.resources.memory_bytes, 8 << 30);
                let resources: pb::Resources = serde_json::from_value(
                    json(&out.stdout)["sandbox"]["spec"]["resources"].clone(),
                )
                .unwrap();
                assert_eq!(resources.disk_bytes, 128 << 30);
            } else {
                assert!(state.last_reserve.is_none() && state.last_create.is_none());
                assert!(out.stderr.contains(if supported {
                    "firecracker"
                } else {
                    "disk_size"
                }));
            }
        }
    }
    let h = harness().await;
    let out = h
        .cli(
            &["create", "--name", "clone", "--from-snapshot", "warm"],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let state = h.fake.0.lock().unwrap();
    assert_eq!(
        state
            .last_create
            .as_ref()
            .unwrap()
            .spec
            .resources
            .disk_bytes,
        0
    );
    assert!(
        state.host_checks.is_empty(),
        "omission stays compatible with old hosts"
    );
}

#[tokio::test]
async fn omitted_caps_and_warm_clone_requests_are_left_for_host_resolution() {
    for explicit in [false, true] {
        let h = harness().await;
        h.fake.0.lock().unwrap().resource_requests = true;
        let mut args = vec!["create", "--name", "clone", "--from-snapshot", "warm"];
        if explicit {
            args.extend(["--cpu-request", "500", "--memory-request", "512M"]);
        }
        let out = h.cli(&args, b"").await;
        assert_eq!(out.code, 0, "{}", out.stderr);
        let state = h.fake.0.lock().unwrap();
        let request = state.last_create.as_ref().unwrap();
        assert_eq!(request.spec.snapshot, "warm");
        assert_eq!(request.spec.resources.cpu_millis, 0);
        assert_eq!(request.spec.resources.memory_bytes, 0);
        assert_eq!(
            request.spec.resources.cpu_request_millis,
            if explicit { 500 } else { 0 }
        );
        assert_eq!(
            request.spec.resources.memory_request_bytes,
            if explicit { 512 << 20 } else { 0 }
        );
    }
}

#[tokio::test]
async fn explicit_requests_require_the_advertised_pool_capability_without_fallback() {
    for reserve_only in [false, true] {
        for request in [
            vec!["--cpu-request", "500"],
            vec!["--memory-request", "512M"],
        ] {
            let h = harness().await;
            let mut args = vec!["create", "--name", "burst", "--runtime", "firecracker"];
            if reserve_only {
                args.push("--reserve-only");
            }
            args.extend(request);
            let out = h.cli(&args, b"").await;
            assert_eq!(out.code, 1);
            assert!(out.stdout.is_empty());
            assert!(out.stderr.contains("resource_requests"), "{}", out.stderr);
            assert!(
                out.stderr.contains("active resource pool"),
                "{}",
                out.stderr
            );
            let state = h.fake.0.lock().unwrap();
            assert_eq!(state.host_checks, [false]);
            assert!(state.last_create.is_none());
            assert!(state.last_reserve.is_none());
            assert_eq!(state.sandboxes.len(), 1);
        }
    }
}

#[tokio::test]
async fn resource_requests_round_trip_through_inventory_and_text() {
    let h = harness().await;
    h.fake.0.lock().unwrap().resource_requests = true;
    let out = h
        .cli(
            &[
                "create",
                "--name",
                "burst",
                "--cpu",
                "4000",
                "--memory",
                "4G",
                "--cpu-request",
                "500",
                "--memory-request",
                "512M",
            ],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let resources =
        "resources  cpu 4000m, memory 4 GiB, cpu request 500m, memory request 512 MiB\n";
    assert!(out.stdout.contains(resources), "{}", out.stdout);
    {
        let mut state = h.fake.0.lock().unwrap();
        let sandbox = state
            .sandboxes
            .iter_mut()
            .find(|s| s.name == "burst")
            .unwrap();
        sandbox.effective_resources = sandbox.spec.resources.clone();
    }
    let out = h.cli(&["get", "burst"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains(resources), "{}", out.stdout);

    for args in [vec!["--json", "get", "burst"], vec!["--json", "list"]] {
        let out = h.cli(&args, b"").await;
        assert_eq!(out.code, 0, "{}", out.stderr);
        let value = json(&out.stdout);
        let sandbox = if args[1] == "get" {
            &value["sandbox"]
        } else {
            value["sandboxes"]
                .as_array()
                .unwrap()
                .iter()
                .find(|sandbox| sandbox["name"] == "burst")
                .unwrap()
        };
        assert_eq!(sandbox["spec"]["resources"]["cpuMillis"], 4000);
        assert_eq!(
            sandbox["spec"]["resources"]["memoryBytes"],
            (4u64 << 30).to_string()
        );
        assert_eq!(sandbox["spec"]["resources"]["cpuRequestMillis"], 500);
        assert_eq!(
            sandbox["spec"]["resources"]["memoryRequestBytes"],
            (512u64 << 20).to_string()
        );
        assert_eq!(sandbox["effectiveResources"], sandbox["spec"]["resources"]);
    }
    let out = h.cli(&["host"], b"").await;
    assert!(
        out.stdout
            .contains("capabilities  pause,snapshots,resource_requests\n"),
        "{}",
        out.stdout
    );
    let out = h.cli(&["--json", "host"], b"").await;
    assert_eq!(
        json(&out.stdout)["host"]["capabilities"]["resourceRequests"],
        true
    );
}

#[tokio::test]
async fn host_displays_optional_pool_budgets_and_active_accounting() {
    let h = harness().await;
    {
        let mut state = h.fake.0.lock().unwrap();
        state.resource_requests = true;
        state.resource_pool = Some(pb::ResourcePoolStatus {
            cpu_millis: 8000,
            memory_bytes: 16 << 30,
            minimum_available_bytes: 1 << 30,
            cpu_request_millis: 1500,
            memory_request_bytes: 2 << 30,
            cpu_limit_millis: 12000,
            memory_limit_bytes: 24 << 30,
            ..Default::default()
        });
    }
    let out = h.cli(&["host"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    for row in [
        "pool          cpu 8000m, memory 16 GiB\n",
        "requests      cpu 1500m, memory 2 GiB\n",
        "limits        cpu 12000m, memory 24 GiB\n",
        "memory floor  1 GiB\n",
    ] {
        assert!(out.stdout.contains(row), "{}", out.stdout);
    }
    let out = h.cli(&["--json", "host"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let pool = &json(&out.stdout)["host"]["resourcePool"];
    assert_eq!(pool["cpuMillis"], 8000);
    assert_eq!(pool["memoryBytes"], (16u64 << 30).to_string());
    assert_eq!(pool["minimumAvailableBytes"], (1u64 << 30).to_string());
    assert_eq!(pool["cpuRequestMillis"], "1500");
    assert_eq!(pool["memoryRequestBytes"], (2u64 << 30).to_string());
    assert_eq!(pool["cpuLimitMillis"], "12000");
    assert_eq!(pool["memoryLimitBytes"], (24u64 << 30).to_string());
}

#[tokio::test]
async fn list_get_delete() {
    let h = harness().await;
    let out = h.cli(&["list", "--label", "team=a", "--all"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let lines: Vec<_> = out.stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", out.stdout);
    assert!(lines[0].starts_with("ID  "));
    assert!(
        lines[1].starts_with(ID) && lines[1].contains(" dev ") && lines[1].contains(" running ")
    );
    // An unspecified mode is shown as none.
    assert!(lines[1].contains(" none "), "{}", out.stdout);
    let request = h.fake.0.lock().unwrap().last_list.clone().unwrap();
    assert!(request.show_deleted);
    assert_eq!(request.labels.get("team").map(String::as_str), Some("a"));

    // An empty list prints nothing in text, an empty message in JSON.
    let out = h.cli(&["list", "--label", "team=z"], b"").await;
    assert_eq!(out.stdout, "");
    let out = h.cli(&["--json", "list", "--label", "team=z"], b"").await;
    assert_eq!(json(&out.stdout), serde_json::json!({}));

    let out = h.cli(&["--json", "get", "dev"], b"").await;
    assert_eq!(json(&out.stdout)["sandbox"]["id"], ID);

    let out = h.cli(&["delete", "dev"], b"").await;
    assert_eq!((out.code, out.stdout.as_str()), (0, ""));
    let out = h.cli(&["get", "dev"], b"").await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("not_found: no sandbox \"dev\""),
        "{}",
        out.stderr
    );
}

#[tokio::test]
async fn lifecycle_sends_request_ids_and_revisions() {
    let h = harness().await;
    let request_id = "7d9d6c1e-1111-4222-8333-444455556666";
    let out = h
        .cli(
            &[
                "pause",
                "dev",
                "--request-id",
                request_id,
                "--expected-revision",
                "1",
            ],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("state      paused\n"), "{}", out.stdout);
    assert!(out.stdout.contains("revision   2\n"));
    let last = h.fake.0.lock().unwrap().last_lifecycle.clone().unwrap();
    assert_eq!(last, ("pause".into(), request_id.into(), Some(1)));

    // A generated request ID is a UUID, and is named on failure.
    let out = h
        .cli(&["start", "dev", "--expected-revision", "1"], b"")
        .await;
    assert_eq!(out.code, 1);
    let (_, generated, _) = h.fake.0.lock().unwrap().last_lifecycle.clone().unwrap();
    assert!(uuid_like(&generated), "{generated}");
    assert!(
        out.stderr.contains("aborted: revision is 2, not 1"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr
            .contains(&format!("bruh sandbox operation get {generated}"))
    );

    let out = h.cli(&["--json", "suspend", "dev"], b"").await;
    assert_eq!(
        json(&out.stdout)["sandbox"]["state"],
        "SANDBOX_STATE_SUSPENDED"
    );
}

fn uuid_like(s: &str) -> bool {
    s.len() == 36 && s.chars().filter(|&c| c == '-').count() == 4
}

#[tokio::test]
async fn snapshots_and_operations() {
    let h = harness().await;
    let out = h.cli(&["snapshot", "create", "dev", "base"], b"").await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("failed_precondition: the sandbox is not suspended")
    );
    h.cli(&["suspend", "dev"], b"").await;
    let out = h.cli(&["snapshot", "create", "dev", "base"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("name       base\n"), "{}", out.stdout);
    assert!(out.stdout.contains("residency  local\n"));

    let out = h.cli(&["snapshot", "list"], b"").await;
    assert_eq!(out.stdout.lines().count(), 2);
    assert!(out.stdout.lines().nth(1).unwrap().contains(" base "));
    let out = h.cli(&["--json", "snapshot", "get", "base"], b"").await;
    assert_eq!(
        json(&out.stdout)["snapshot"]["residency"],
        "RESIDENCY_LOCAL"
    );
    let out = h.cli(&["snapshot", "delete", "base"], b"").await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr
            .contains("failed_precondition: referenced by a sandbox")
    );

    let out = h.cli(&["operation", "get", "op-1"], b"").await;
    assert_eq!(out.code, 0);
    assert!(out.stdout.contains("state   failed\n"), "{}", out.stdout);
    assert!(out.stdout.contains("error   unavailable: guest busy\n"));
    let out = h.cli(&["--json", "operation", "get", "op-1"], b"").await;
    assert_eq!(json(&out.stdout)["operation"]["errorCode"], "unavailable");
}

#[tokio::test]
async fn create_and_delete_dispatch_preserve_every_operation_outcome_in_text_and_json() {
    for action in ["create", "delete"] {
        for (outcome, expected, exit) in [
            (
                pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED,
                "OPERATION_OUTCOME_ACCEPTED",
                2,
            ),
            (
                pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED,
                "OPERATION_OUTCOME_CONVERGED",
                0,
            ),
            (
                pb::OperationOutcome::OPERATION_OUTCOME_FAILED,
                "OPERATION_OUTCOME_FAILED",
                1,
            ),
            (
                pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED,
                "OPERATION_OUTCOME_SUPERSEDED",
                1,
            ),
        ] {
            for json in [false, true] {
                let h = harness().await;
                let operation_id = "00000000-0000-4000-8000-000000000098";
                let operation = pb::Operation {
                    id: operation_id.into(),
                    action: action.into(),
                    target: ID.into(),
                    state: match outcome {
                        pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED => {
                            pb::OperationState::OPERATION_STATE_PENDING
                        }
                        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED => {
                            pb::OperationState::OPERATION_STATE_COMPLETED
                        }
                        _ => pb::OperationState::OPERATION_STATE_FAILED,
                    }
                    .into(),
                    outcome: outcome.into(),
                    generation: 2,
                    ..Default::default()
                };
                {
                    let mut state = h.fake.0.lock().unwrap();
                    if action == "create" {
                        state.create_operation = Some(operation);
                    } else {
                        state.delete_operation = Some(operation);
                    }
                }
                let mut args = if json { vec!["--json"] } else { vec![] };
                if action == "create" {
                    args.extend(["create", "--name", "pending"]);
                } else {
                    args.extend(["delete", "dev"]);
                }
                let out = h.cli(&args, b"").await;
                assert_eq!(out.code, exit, "{action} {expected}: {}", out.stderr);
                if json {
                    let value: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
                    assert_eq!(value["operation"]["outcome"], expected);
                    assert_eq!(value["operation"]["id"], operation_id);
                } else {
                    let label = expected
                        .strip_prefix("OPERATION_OUTCOME_")
                        .unwrap()
                        .to_ascii_lowercase();
                    assert!(
                        out.stdout
                            .lines()
                            .any(|line| line.starts_with("outcome ") && line.ends_with(&label)),
                        "{}",
                        out.stdout
                    );
                    assert!(out.stdout.contains(operation_id), "{}", out.stdout);
                }
            }
        }
    }
}

#[tokio::test]
async fn lifecycle_transport_acceptance_is_not_a_successful_convergence() {
    let h = harness().await;
    let request_id = "00000000-0000-4000-8000-000000000099";
    h.fake.0.lock().unwrap().lifecycle_operation = Some(pb::Operation {
        id: request_id.into(),
        action: "pause".into(),
        target: ID.into(),
        state: pb::OperationState::OPERATION_STATE_PENDING.into(),
        outcome: pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED.into(),
        generation: 2,
        ..Default::default()
    });
    let out = h
        .cli(&["--json", "pause", "dev", "--request-id", request_id], b"")
        .await;
    assert_eq!(out.code, 2, "{}", out.stderr);
    let value: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(value["operation"]["outcome"], "OPERATION_OUTCOME_ACCEPTED");
    assert_eq!(value["operation"]["id"], request_id);
    assert_eq!(value["operation"]["generation"], "2");
}

#[tokio::test]
async fn exec_streams_output_and_exits_with_the_remote_code() {
    let h = harness().await;
    let out = h
        .cli(&["exec", "dev", "--", "echo", "hello", "-n"], b"")
        .await;
    assert_eq!((out.code, out.stdout.as_str()), (0, "hello -n\n"));
    // Run, through the proxy, routed by the header.
    assert_eq!(h.fake.0.lock().unwrap().routed.last().unwrap(), "dev");

    // Without `--` too; options before the command.
    let out = h
        .cli(
            &[
                "exec",
                "--env",
                "A=1",
                "--cwd",
                "/tmp",
                "--timeout",
                "2m",
                "dev",
                "env",
            ],
            b"",
        )
        .await;
    assert_eq!(out.stdout, "A=1 cwd=/tmp timeout=120000\n");

    let out = h.cli(&["exec", "dev", "fail"], b"").await;
    assert_eq!(out.code, 3);
    assert_eq!(out.stdout, "partial\n");
    assert_eq!(out.stderr, "boom\n");

    let out = h.cli(&["exec", "dev", "killed"], b"").await;
    assert_eq!(out.code, 137);
    let out = h.cli(&["exec", "dev", "sleep"], b"").await;
    assert_eq!(out.code, 137);
    assert!(out.stderr.contains("timed out"));

    let out = h.cli(&["exec", "dev", "--shell", "ls | wc -l"], b"").await;
    assert_eq!(out.stdout, "shell: ls | wc -l\n");

    let out = h.cli(&["exec", "dev", "vanish"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("without an exit status"));

    let out = h.cli(&["exec", "dev"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("no command"));

    let out = h.cli(&["exec", "nope", "echo"], b"").await;
    assert_eq!(out.code, 1);
}

#[tokio::test]
async fn exec_interactive_streams_stdin_and_tty_asks_for_a_terminal() {
    let h = harness().await;
    let input: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let out = h.cli(&["exec", "-i", "dev", "--", "cat"], &input).await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.stdout_bytes, input);

    // Run does not forward stdin.
    let out = h.cli(&["exec", "dev", "cat"], b"ignored").await;
    assert_eq!(out.stdout, "");

    let out = h.cli(&["exec", "-it", "dev", "tty"], b"").await;
    assert_eq!(out.stdout, "Some((24, 80))\n");
    let out = h.cli(&["exec", "-i", "dev", "tty"], b"").await;
    assert_eq!(out.stdout, "None\n");

    // shell = exec -it bash -l
    h.cli(&["shell", "dev"], b"").await;
    let spec = h.fake.0.lock().unwrap().last_spec.clone().unwrap();
    assert_eq!(spec.argv, ["bash", "-l"]);
    assert!(spec.terminal.is_set());
}

#[tokio::test]
async fn guest_mode_takes_no_sandbox() {
    let h = harness().await;
    let socket = h.socket.to_str().unwrap().to_string();
    let out = h
        .cli(&["--guest", &socket, "exec", "--", "echo", "hi"], b"")
        .await;
    assert_eq!(
        (out.code, out.stdout.as_str()),
        (0, "hi\n"),
        "{}",
        out.stderr
    );
    assert_eq!(h.fake.0.lock().unwrap().routed.last().unwrap(), "");

    let out = h.cli(&["--guest", &socket, "guest"], b"").await;
    assert!(out.stdout.contains("active calls  2\n"), "{}", out.stdout);
    assert!(out.stdout.contains("fence         open\n"));

    let out = h.cli(&["--guest", &socket, "list"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("needs a host"));

    let out = h
        .cli(&["--guest", &socket, "mkdir", "-p", "/a/b"], b"")
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = h
        .cli(&["--guest", &socket, "mkdir", "dev", "/a/b"], b"")
        .await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("do not name a sandbox"));

    let out = h
        .cli(&["--guest", &socket, "cp", "-", ":/workspace/x"], b"data")
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let out = h
        .cli(&["--guest", &socket, "cp", ":/workspace/x", "-"], b"")
        .await;
    assert_eq!(out.stdout, "data");
}

#[tokio::test]
async fn mkdir_through_the_host() {
    let h = harness().await;
    let out = h.cli(&["mkdir", "dev", "/workspace/a/b", "-p"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(h.fake.0.lock().unwrap().directories.contains(&(
        "dev".into(),
        "/workspace/a/b".into(),
        true
    )));
    let out = h.cli(&["mkdir", "dev", "/exists"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("already_exists"));
    let out = h.cli(&["mkdir", "/x"], b"").await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("name a sandbox"));
}

#[tokio::test]
async fn cp_both_directions_files_and_stdio() {
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("data.bin");
    let contents: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 256) as u8).collect();
    std::fs::write(&local, &contents).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o750)).unwrap();

    // Up, into a directory path: the local name is appended; 64 KiB chunks.
    let out = h
        .cli(
            &["cp", local.to_str().unwrap(), "dev:/workspace/", "-p"],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    {
        let state = h.fake.0.lock().unwrap();
        assert_eq!(
            state.files[&("dev".into(), "/workspace/data.bin".into())],
            contents
        );
        let record = &state.directories.last().unwrap().1;
        assert_eq!(record, "/workspace/data.bin|mode=750|parents=true|chunks=5");
    }

    // Down, into a local directory, replacing nothing but the target.
    let back = tempfile::tempdir().unwrap();
    let out = h
        .cli(
            &[
                "cp",
                "dev:/workspace/data.bin",
                back.path().to_str().unwrap(),
            ],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read(back.path().join("data.bin")).unwrap(),
        contents
    );
    assert_eq!(std::fs::read_dir(back.path()).unwrap().count(), 1);

    // Stdio both ways, with --json for the upload.
    let out = h
        .cli(
            &["--json", "cp", "-", "dev:/workspace/in.txt"],
            b"from stdin",
        )
        .await;
    assert_eq!(json(&out.stdout)["bytesWritten"], "10");
    let out = h.cli(&["cp", "dev:/workspace/in.txt", "-"], b"").await;
    assert_eq!(out.stdout, "from stdin");

    // A missing remote file leaves the local destination alone and no
    // temporary behind.
    let target = back.path().join("keep.txt");
    std::fs::write(&target, "old").unwrap();
    let out = h
        .cli(&["cp", "dev:/missing", target.to_str().unwrap()], b"")
        .await;
    assert_eq!(out.code, 1);
    assert!(
        out.stderr.contains("not_found: no file /missing"),
        "{}",
        out.stderr
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    assert_eq!(std::fs::read_dir(back.path()).unwrap().count(), 2);

    for (from, to, message) in [
        ("dev:/a", "dev:/b", "not supported"),
        ("a", "b", "must be a sandbox path"),
        ("-", "dev:/dir/", "name the file"),
        (dir.path().to_str().unwrap(), "dev:/x", "not a regular file"),
    ] {
        let out = h.cli(&["cp", from, to], b"").await;
        assert_eq!(out.code, 1, "{from} {to}");
        assert!(out.stderr.contains(message), "{from} {to}: {}", out.stderr);
    }
}

/// An echo server that answers its client's end of file with "bye" and
/// closes.
async fn echo_server() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 4096];
                loop {
                    let n = stream.read(&mut buffer).await.unwrap();
                    if n == 0 {
                        stream.write_all(b"bye").await.unwrap();
                        return;
                    }
                    stream.write_all(&buffer[..n]).await.unwrap();
                }
            });
        }
    });
    port
}

#[tokio::test]
async fn port_forward_carries_connections_both_ways_with_half_close() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = harness().await;
    let echo = echo_server().await;
    // A port nothing listens on.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let cli = Cli::parse_args([
        "bruh sandbox".to_string(),
        "port-forward".into(),
        "dev".into(),
        format!("0:{echo}"),
        format!("127.0.0.1:0:{closed}"),
    ])
    .unwrap();
    let (stdout, stderr) = (Buffer::default(), Buffer::default());
    let mut io = Io {
        stdin: Box::new(std::io::Cursor::new(vec![])),
        stdout: Box::new(stdout.clone()),
        stderr: Box::new(stderr.clone()),
        terminal: false,
        signals: false,
    };
    let target = Target::Host(Channel::guest(&h.socket));
    let task = tokio::spawn(async move { bruh_sandbox_cli::run(cli, target, &mut io).await });
    let mut lines = vec![];
    for _ in 0..200 {
        lines = stdout
            .text()
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        if lines.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(lines.len(), 2, "{}", stderr.text());
    let local = |line: &str| -> std::net::SocketAddr {
        line.strip_prefix("forwarding ")
            .unwrap()
            .split(" -> ")
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    assert!(lines[0].ends_with(&format!(" -> {echo}")));
    let (to_echo, to_closed) = (local(&lines[0]), local(&lines[1]));
    assert_ne!(to_echo.port(), 0);

    // Two connections at once, each with its own Connect.
    let mut a = tokio::net::TcpStream::connect(to_echo).await.unwrap();
    let mut b = tokio::net::TcpStream::connect(to_echo).await.unwrap();
    a.write_all(b"ping a ").await.unwrap();
    b.write_all(b"ping b ").await.unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    a.write_all(&big).await.unwrap();
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
    let (mut got_a, mut got_b) = (vec![], vec![]);
    a.read_to_end(&mut got_a).await.unwrap();
    b.read_to_end(&mut got_b).await.unwrap();
    let mut want_a = b"ping a ".to_vec();
    want_a.extend(&big);
    want_a.extend(b"bye");
    assert!(got_a == want_a, "{} bytes", got_a.len());
    assert_eq!(got_b, b"ping b bye");

    // A refused address closes the local connection and says why.
    let mut c = tokio::net::TcpStream::connect(to_closed).await.unwrap();
    let mut nothing = vec![];
    let _ = c.read_to_end(&mut nothing).await;
    assert!(nothing.is_empty());
    for _ in 0..200 {
        if stderr.text().contains("unavailable") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(stderr.text().contains("port-forward"), "{}", stderr.text());
    assert!(
        stderr.text().contains("unavailable: connect to 127.0.0.1"),
        "{}",
        stderr.text()
    );
    assert!(!task.is_finished());
    task.abort();
}

#[tokio::test]
async fn create_with_docker() {
    let h = harness().await;
    let out = h
        .cli(
            &[
                "create",
                "--name",
                "dind",
                "--network",
                "full",
                "--docker",
                "--docker-storage",
                "8G",
            ],
            b"",
        )
        .await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let request = h.fake.0.lock().unwrap().last_create.clone().unwrap();
    assert!(request.spec.docker.enabled);
    assert_eq!(request.spec.docker.storage_bytes, 8 << 30);
    assert!(
        out.stdout.contains("docker    enabled, store 8 GiB\n"),
        "{}",
        out.stdout
    );
    let out = h.cli(&["--json", "create", "--name", "plain"], b"").await;
    assert!(json(&out.stdout)["sandbox"]["spec"].get("docker").is_none());
}

#[tokio::test]
async fn create_forwards_explicit_runtime_and_leaves_an_omitted_runtime_unspecified() {
    for (extra, expected) in [
        (vec![], pb::Runtime::RUNTIME_UNSPECIFIED),
        (vec!["--runtime", "gvisor"], pb::Runtime::RUNTIME_GVISOR),
        (
            vec!["--runtime", "firecracker"],
            pb::Runtime::RUNTIME_FIRECRACKER,
        ),
    ] {
        let h = harness().await;
        let mut args = vec!["create", "--name", "runtime"];
        args.extend(extra);
        let out = h.cli(&args, b"").await;
        assert_eq!(out.code, 0, "{}", out.stderr);
        let request = h.fake.0.lock().unwrap().last_create.clone().unwrap();
        assert_eq!(request.spec.runtime, expected);
    }
}

#[tokio::test]
async fn dial_stdio_refuses_a_socket_not_served_by_root() {
    let h = harness().await;
    let socket = h.socket.to_str().unwrap().to_string();
    // Run as root, the fake would be served by root and be accepted.
    if unsafe { libc::geteuid() } != 0 {
        let out = h.cli(&["--host", &socket, "dial-stdio"], b"").await;
        assert_eq!(out.code, 1);
        assert!(out.stderr.contains("not root"), "{}", out.stderr);
    }
    let out = h
        .cli(&["--host", "ssh://elsewhere", "dial-stdio"], b"")
        .await;
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("must be a path"), "{}", out.stderr);
}

/// The mount bridge with a stand-in for sshfs: what it writes reaches the
/// "SFTP server" (the fake's scripted shell), whose output comes back on its
/// stdin; both ends finish.
#[tokio::test]
async fn mount_bridge_plumbs_both_ways() {
    let h = harness().await;
    let channel = Channel::guest(&h.socket);
    let child = tokio::process::Command::new("sh")
        .args(["-c", "printf request; exec 1>&-; cat >&2; echo done >&2"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let diagnostics = Buffer::default();
    let mut writer: Box<dyn AsyncWrite + Send + Unpin> = Box::new(diagnostics.clone());
    bruh_sandbox_api::mount::run(
        &channel.sandbox_guest("dev"),
        child,
        "/workspace",
        true,
        &mut *writer,
    )
    .await
    .unwrap();
    let text = diagnostics.text();
    // The fake echoes the server's shell command line on stdout, which the
    // stand-in copied to its stderr.
    assert!(text.contains("shell: if [ -x /usr/lib/openssh/sftp-server ]; then exec /usr/lib/openssh/sftp-server -d '/workspace' -R;"), "{text}");
    assert!(text.ends_with("done\n"), "{text}");
    let spec = h.fake.0.lock().unwrap().last_spec.clone().unwrap();
    assert_eq!(spec.working_directory, "/workspace");
}

/// The remote end of a forwarded connection ends the forward even while the
/// local client keeps its write side open (an idle pooled connection).
#[tokio::test]
async fn forward_ends_when_the_remote_closes_first() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = harness().await;
    // Says hello and closes without reading.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        stream.write_all(b"hello").await.unwrap();
    });
    let (local, mut client) = tokio::io::duplex(4096);
    let guest = Channel::guest(&h.socket).sandbox_guest("dev");
    let forward =
        tokio::spawn(
            async move { bruh_sandbox_api::forward::forward(&guest, local, "", port).await },
        );
    let mut got = vec![];
    client.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"hello");
    // `client` still open for writing.
    tokio::time::timeout(std::time::Duration::from_secs(5), forward)
        .await
        .expect("forward waited for the local client after the remote closed")
        .unwrap()
        .unwrap();
    drop(client);
}

/// A source that fails partway through.
struct Failing(usize);

impl tokio::io::AsyncRead for Failing {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.0 == 0 {
            return Poll::Ready(Err(std::io::Error::other("disk on fire")));
        }
        let n = self.0.min(buf.remaining()).min(10_000);
        buf.put_slice(&vec![b'x'; n]);
        self.0 -= n;
        Poll::Ready(Ok(()))
    }
}

/// A local read error cancels the upload: the guest never sees a complete
/// stream, so the old file stays.
#[tokio::test]
async fn a_failed_local_read_never_commits_the_upload() {
    let h = harness().await;
    for round in 0..20 {
        h.fake
            .0
            .lock()
            .unwrap()
            .files
            .insert(("dev".into(), "/workspace/keep".into()), b"old".to_vec());
        let cli = Cli::parse_args(["bruh sandbox", "cp", "-", "dev:/workspace/keep"]).unwrap();
        let stderr = Buffer::default();
        let mut io = Io {
            stdin: Box::new(Failing(150_000 + round * 7_000)),
            stdout: Box::new(Buffer::default()),
            stderr: Box::new(stderr.clone()),
            terminal: false,
            signals: false,
        };
        let code =
            bruh_sandbox_cli::run(cli, Target::Host(Channel::guest(&h.socket)), &mut io).await;
        assert_eq!(code, 1);
        assert!(stderr.text().contains("disk on fire"), "{}", stderr.text());
        // Give a wrongly completed stream time to land.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let state = h.fake.0.lock().unwrap();
        assert_eq!(
            state.files[&("dev".to_string(), "/workspace/keep".to_string())],
            b"old",
            "round {round}"
        );
    }
}

/// After stdin has ended nothing more can be sent, so a signal abandons the
/// call (the guest kills the process) and exits with 128 + signal.
#[tokio::test]
async fn exec_i_reacts_to_a_signal_after_stdin_ended() {
    let h = harness().await;
    let cli = Cli::parse_args(["bruh sandbox", "exec", "-i", "dev", "hang"]).unwrap();
    let mut io = Io {
        stdin: Box::new(std::io::Cursor::new(vec![])),
        stdout: Box::new(Buffer::default()),
        stderr: Box::new(Buffer::default()),
        terminal: false,
        signals: true,
    };
    let before = HANGS_CANCELLED.load(std::sync::atomic::Ordering::SeqCst);
    let target = Target::Host(Channel::guest(&h.socket));
    let task = tokio::spawn(async move { bruh_sandbox_cli::run(cli, target, &mut io).await });
    // The process started (signal handlers are installed before the call).
    for _ in 0..500 {
        let started = h
            .fake
            .0
            .lock()
            .unwrap()
            .last_spec
            .as_ref()
            .is_some_and(|spec| spec.argv == ["hang"]);
        if started {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    unsafe {
        libc::kill(libc::getpid(), libc::SIGHUP);
    }
    let code = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("SIGHUP was swallowed after stdin ended")
        .unwrap();
    assert_eq!(code, 129);
    for _ in 0..500 {
        if HANGS_CANCELLED.load(std::sync::atomic::Ordering::SeqCst) > before {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the remote process was not cancelled");
}

#[tokio::test]
async fn top_never_probes_running_guests_without_current_ready_evidence() {
    for condition in [
        "false",
        "missing",
        "stale-generation",
        "stale-incarnation",
        "stale-condition-incarnation",
    ] {
        let h = harness().await;
        {
            let mut state = h.fake.0.lock().unwrap();
            let sandbox = &mut state.sandboxes[0];
            ready_for_top(sandbox);
            match condition {
                "false" => {
                    sandbox.status.get_or_insert_default().conditions[0].status =
                        pb::ConditionStatus::CONDITION_STATUS_FALSE.into()
                }
                "missing" => sandbox.status = Default::default(),
                "stale-generation" => {
                    sandbox.status.get_or_insert_default().observed_generation = 0
                }
                "stale-incarnation" => {
                    sandbox.status.get_or_insert_default().incarnation_id = "old-incarnation".into()
                }
                _ => {
                    sandbox.status.get_or_insert_default().conditions[0].incarnation_id =
                        "old-incarnation".into()
                }
            }
            assert_eq!(sandbox.state, pb::SandboxState::SANDBOX_STATE_RUNNING);
        }
        let out = h.cli(&["--json", "top", "dev", "--once"], b"").await;
        assert_eq!(out.code, 0, "{condition}: {}", out.stderr);
        let value: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
        assert!(value["guest"].is_null(), "{condition}: {}", out.stdout);
        let state = h.fake.0.lock().unwrap();
        assert!(state.top_calls > 0, "the host report must still run");
        assert!(
            state.routed.is_empty(),
            "{condition}: unexpected guest RPCs {:?}",
            state.routed
        );
    }
}

#[tokio::test]
async fn top_across_sandboxes_and_inside_one_sandbox() {
    let h = harness().await;
    {
        let mut state = h.fake.0.lock().unwrap();
        let sandbox = &mut state.sandboxes[0];
        sandbox.runtime = pb::Runtime::RUNTIME_FIRECRACKER.into();
        ready_for_top(sandbox);
    }
    let out = h.cli(&["top", "--once"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("pool"), "{}", out.stdout);
    assert!(out.stdout.contains("dev (0b5c3f3e)"), "{}", out.stdout);
    assert!(out.stdout.contains("firecracker"), "{}", out.stdout);
    assert!(
        out.stdout.contains("R bal 512 MiB/512 MiB"),
        "{}",
        out.stdout
    );

    let out = h.cli(&["top", "dev", "--once"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert!(out.stdout.contains("sandbox  dev"), "{}", out.stdout);
    assert!(out.stdout.contains("vmm      state=R"), "{}", out.stdout);
    assert!(
        out.stdout.contains("guest    load 1.50 0.80 0.40"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("bazel build //..."), "{}", out.stdout);

    let out = h.cli(&["--json", "top", "dev", "--once"], b"").await;
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v: serde_json::Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(v["guest"]["responsive"], true);
    assert_eq!(v["guest"]["processes"][0]["pid"], 42);
}
