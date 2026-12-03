//! An in-memory sandbox host for offline tests: the real generated services,
//! served over HTTP/2 on a pipe. Enabled by the `testing` feature; used by this
//! crate's tests and by bruh's compute tool tests.
#![allow(refining_impl_trait, missing_docs)]

use crate::Config;

use bruh_sandbox_api::{
    client::Channel,
    pb,
    service::{
        GuestService, GuestServiceExt, HostService, HostServiceExt, OperationService,
        OperationServiceExt, SandboxService, SandboxServiceExt, SnapshotService,
        SnapshotServiceExt,
    },
};
use connectrpc::{
    ConnectError, InboundStream, RequestContext, Response, ServiceRequest, ServiceResult,
    ServiceStream,
};
use futures_util::StreamExt;
use pb::__buffa::oneof::{operation::Result as OpResult, process_event::Event};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub const HOST: &str = "00000000-0000-4000-8000-0000000000aa";
pub const ID: &str = "00000000-0000-4000-8000-000000000001";
pub const OP: &str = "00000000-0000-4000-8000-000000000002";
pub fn pinned() -> String {
    format!("example.invalid/bruh@sha256:{}", "a".repeat(64))
}

/// One deterministic response to an operation lookup. An exhausted script
/// returns the retained operation, allowing a permanently Accepted timeout.
#[derive(Clone)]
pub enum OperationReply {
    Outcome(pb::OperationOutcome),
    Record(pb::Operation),
    Missing,
    Error(connectrpc::ErrorCode),
}

#[derive(Default)]
pub struct State {
    pub host_id: String,
    pub sandboxes: HashMap<String, pb::Sandbox>,
    pub operations: HashMap<String, pb::Operation>,
    pub pause_outcome: Option<pb::OperationOutcome>,
    pub pause_operation_target: Option<String>,
    pub pause_contexts: HashMap<String, (String, Option<u64>)>,
    pub pause_lose_reply: bool,
    pub pause_lose_conflicting_reply: bool,
    pub create_outcome: Option<pb::OperationOutcome>,
    pub delete_outcome: Option<pb::OperationOutcome>,
    pub create_unready_after_convergence: bool,
    pub operation_replies: HashMap<String, VecDeque<OperationReply>>,
    pub operation_lookups: Vec<String>,
    /// Every attempted lifecycle RPC, even one that is refused.
    pub lifecycle_requests: Vec<(String, String)>,
    pub reserved_spec: Option<pb::SandboxSpec>,
    pub create_requests: Vec<pb::CreateSandboxRequest>,
    pub guest_headers: Vec<String>,
    pub files: HashMap<String, Vec<u8>>,
    pub directories: Vec<(String, bool)>,
    /// `Connect` targets, in call order.
    pub connects: Vec<(String, u32)>,
    pub snapshots: HashMap<String, pb::Snapshot>,
    /// Offer `NETWORK_MODE_FULL` and Docker inside sandboxes.
    pub full: bool,
    pub docker: bool,
    /// Explicit runtime offers, in host-default-first order.
    pub runtimes: Vec<pb::Runtime>,
    pub host_checks: Vec<bool>,
    pub resource_requests: bool,
    pub disk_size: bool,
}
#[derive(Default)]
pub struct Fake {
    pub state: Mutex<State>,
    pub cancelled: Arc<AtomicBool>,
    pub lost_reply: tokio::sync::Notify,
}
fn not_found() -> ConnectError {
    ConnectError::not_found("no such sandbox")
}
fn legacy_operation_state(outcome: pb::OperationOutcome) -> pb::OperationState {
    match outcome {
        pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED => {
            pb::OperationState::OPERATION_STATE_PENDING
        }
        pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED => {
            pb::OperationState::OPERATION_STATE_COMPLETED
        }
        _ => pb::OperationState::OPERATION_STATE_FAILED,
    }
}

/// Publish a deterministic complete observation for the offline fake host.
fn observe(sandbox: &mut pb::Sandbox, execution: pb::SandboxExecution) {
    let running = sandbox.state == pb::SandboxState::SANDBOX_STATE_RUNNING;
    if sandbox.spec.execution != execution {
        sandbox.generation += 1;
        sandbox.spec.get_or_insert_default().execution = execution.into();
    }
    if running && sandbox.incarnation_id.is_empty() {
        sandbox.incarnation_id = format!("fake-incarnation-{}", sandbox.id);
    }
    sandbox.status = pb::SandboxStatus {
        observed_generation: sandbox.generation,
        status_version: sandbox.status.status_version + 1,
        phase: sandbox.state,
        observed_at: "2026-01-01T00:00:00Z".into(),
        incarnation_id: sandbox.incarnation_id.clone(),
        conditions: vec![pb::SandboxCondition {
            r#type: "Ready".into(),
            status: if running {
                pb::ConditionStatus::CONDITION_STATUS_TRUE
            } else {
                pb::ConditionStatus::CONDITION_STATUS_FALSE
            }
            .into(),
            reason: if running { "GuestReady" } else { "NotRunning" }.into(),
            observed_generation: sandbox.generation,
            incarnation_id: sandbox.incarnation_id.clone(),
            last_transition_time: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
}

impl HostService for Fake {
    async fn get_host(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetHostRequest>,
    ) -> ServiceResult<pb::GetHostResponse> {
        let (id, full, docker, runtimes, resource_requests, disk_size) = {
            let mut state = self.state.lock().unwrap();
            state.host_checks.push(request.check);
            (
                state.host_id.clone(),
                state.full,
                state.docker,
                state.runtimes.clone(),
                state.resource_requests,
                state.disk_size,
            )
        };
        Response::ok(pb::GetHostResponse {
            host: buffa::MessageField::some(pb::Host {
                id,
                version: "test".into(),
                resource_pool: if resource_requests {
                    buffa::MessageField::some(pb::ResourcePoolStatus {
                        cpu_millis: 4000,
                        memory_bytes: 8 * 1024 * 1024 * 1024,
                        minimum_available_bytes: 512 * 1024 * 1024,
                        ..Default::default()
                    })
                } else {
                    buffa::MessageField::none()
                },
                capabilities: buffa::MessageField::some(pb::HostCapabilities {
                    network_modes: {
                        let mut modes = vec![pb::NetworkMode::NETWORK_MODE_NONE.into()];
                        if full {
                            modes.push(pb::NetworkMode::NETWORK_MODE_FULL.into());
                        }
                        modes
                    },
                    docker,
                    runtimes: runtimes.into_iter().map(Into::into).collect(),
                    live_snapshots: true,
                    resource_requests,
                    disk_size,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
    }

    async fn top(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::TopRequest>,
    ) -> ServiceResult<pb::TopResponse> {
        Response::ok(pb::TopResponse::default())
    }
}

impl SandboxService for Fake {
    async fn reserve_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ReserveSandboxRequest>,
    ) -> ServiceResult<pb::ReserveSandboxResponse> {
        let request = request.to_owned_message();
        let mut state = self.state.lock().unwrap();
        // Idempotent by sandbox_id: an existing reservation keeps its spec.
        if let Some(existing) = state.sandboxes.get(&request.sandbox_id) {
            if !request.name.is_empty() && existing.name != request.name {
                return Err(ConnectError::already_exists(
                    "sandbox was reserved with a different name",
                ));
            }
            return Response::ok(pb::ReserveSandboxResponse {
                sandbox: buffa::MessageField::some(existing.clone()),
                ..Default::default()
            });
        }
        if request.name.is_empty() {
            return Err(ConnectError::invalid_argument("sandbox name is required"));
        }
        if state
            .sandboxes
            .values()
            .any(|sandbox| sandbox.name == request.name)
        {
            return Err(ConnectError::already_exists(
                "sandbox name is already reserved",
            ));
        }
        state.reserved_spec = request.spec.clone().into_option();
        let mut resources = request
            .spec
            .resources
            .clone()
            .into_option()
            .unwrap_or_default();
        if resources.cpu_millis == 0 {
            resources.cpu_millis = 1000;
        }
        if resources.memory_bytes == 0 {
            resources.memory_bytes = 2 * 1024 * 1024 * 1024;
        }
        if resources.pids_limit == 0 {
            resources.pids_limit = 4096;
        }
        if resources.disk_bytes == 0
            && state.disk_size
            && request.spec.runtime == pb::Runtime::RUNTIME_FIRECRACKER
        {
            resources.disk_bytes = 64 * 1024 * 1024 * 1024;
        }
        if resources.cpu_request_millis == 0 {
            resources.cpu_request_millis = resources.cpu_millis;
        }
        if resources.memory_request_bytes == 0 {
            resources.memory_request_bytes = resources.memory_bytes;
        }
        let mut sandbox = pb::Sandbox {
            id: request.sandbox_id.clone(),
            name: request.name.clone(),
            labels: request.labels.clone(),
            spec: request.spec.clone(),
            runtime: request.spec.runtime,
            effective_resources: buffa::MessageField::some(resources),
            image: buffa::MessageField::some(pb::ResolvedImage {
                reference: pinned(),
                ..Default::default()
            }),
            state: pb::SandboxState::SANDBOX_STATE_RESERVED.into(),
            revision: 1,
            host_id: state.host_id.clone(),
            ..Default::default()
        };
        observe(
            &mut sandbox,
            pb::SandboxExecution::SANDBOX_EXECUTION_RESERVED,
        );
        state.sandboxes.insert(sandbox.id.clone(), sandbox.clone());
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
        let request = request.to_owned_message();
        let mut state = self.state.lock().unwrap();
        state.create_requests.push(request.clone());
        state
            .lifecycle_requests
            .push(("create".into(), request.sandbox_id.clone()));
        let outcome = state
            .create_outcome
            .unwrap_or(pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED);
        let sandbox = state
            .sandboxes
            .get_mut(&request.sandbox_id)
            .ok_or_else(not_found)?;
        sandbox.revision += 1;
        if outcome == pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED {
            sandbox.state = pb::SandboxState::SANDBOX_STATE_RUNNING.into();
            observe(sandbox, pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING);
        } else {
            sandbox.state = pb::SandboxState::SANDBOX_STATE_CREATING.into();
            if sandbox.spec.execution != pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING {
                sandbox.generation += 1;
                sandbox.spec.get_or_insert_default().execution =
                    pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING.into();
            }
        }
        let sandbox = sandbox.clone();
        let operation = pb::Operation {
            id: sandbox.id.clone(),
            action: "create".into(),
            target: sandbox.id.clone(),
            state: legacy_operation_state(outcome).into(),
            outcome: outcome.into(),
            generation: sandbox.generation,
            result: Some(OpResult::Sandbox(Box::new(sandbox.clone()))),
            ..Default::default()
        };
        state
            .operations
            .insert(operation.id.clone(), operation.clone());
        Response::ok(pb::CreateSandboxResponse {
            sandbox: buffa::MessageField::some(sandbox),
            operation: operation.into(),
            ..Default::default()
        })
    }
    async fn get_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetSandboxRequest>,
    ) -> ServiceResult<pb::GetSandboxResponse> {
        let state = self.state.lock().unwrap();
        let sandbox = state.sandboxes.get(request.sandbox).ok_or_else(not_found)?;
        Response::ok(pb::GetSandboxResponse {
            sandbox: buffa::MessageField::some(sandbox.clone()),
            ..Default::default()
        })
    }
    async fn list_sandboxes(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ListSandboxesRequest>,
    ) -> ServiceResult<pb::ListSandboxesResponse> {
        let request = request.to_owned_message();
        let state = self.state.lock().unwrap();
        let sandboxes = state
            .sandboxes
            .values()
            .filter(|s| {
                request
                    .labels
                    .iter()
                    .all(|(k, v)| s.labels.get(k) == Some(v))
            })
            .cloned()
            .collect();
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
        let mut state = self.state.lock().unwrap();
        state
            .lifecycle_requests
            .push(("delete".into(), request.sandbox.into()));
        let Some(outcome) = state.delete_outcome else {
            state
                .sandboxes
                .remove(request.sandbox)
                .ok_or_else(not_found)?;
            return Response::ok(pb::DeleteSandboxResponse::default());
        };
        let sandbox = state
            .sandboxes
            .get_mut(request.sandbox)
            .ok_or_else(not_found)?;
        sandbox.revision += 1;
        sandbox.state = pb::SandboxState::SANDBOX_STATE_DELETING.into();
        observe(sandbox, pb::SandboxExecution::SANDBOX_EXECUTION_DELETED);
        let sandbox = sandbox.clone();
        let operation = pb::Operation {
            id: OP.into(),
            action: "delete".into(),
            target: sandbox.id.clone(),
            state: legacy_operation_state(outcome).into(),
            outcome: outcome.into(),
            generation: sandbox.generation,
            result: Some(OpResult::Sandbox(Box::new(sandbox))),
            ..Default::default()
        };
        state
            .operations
            .insert(operation.id.clone(), operation.clone());
        Response::ok(pb::DeleteSandboxResponse {
            operation: operation.into(),
            ..Default::default()
        })
    }
    async fn pause_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::PauseSandboxRequest>,
    ) -> ServiceResult<pb::PauseSandboxResponse> {
        let request = request.to_owned_message();
        let (reply, lose_reply) = {
            let mut state = self.state.lock().unwrap();
            state
                .lifecycle_requests
                .push(("pause".into(), request.sandbox.clone()));
            let reply = (|| -> ServiceResult<pb::PauseSandboxResponse> {
                let sandbox = state
                    .sandboxes
                    .get(&request.sandbox)
                    .ok_or_else(not_found)?
                    .clone();
                let intent = (request.sandbox.clone(), request.expected_revision);
                if let Some(previous) = state.pause_contexts.get(&request.request_id) {
                    if *previous != intent {
                        return Err(ConnectError::aborted(
                            "request ID already belongs to a different frozen intent",
                        ));
                    }
                    let operation = state.operations[&request.request_id].clone();
                    if operation.state == pb::OperationState::OPERATION_STATE_FAILED {
                        return Err(ConnectError::aborted(operation.error_message));
                    }
                    return Response::ok(pb::PauseSandboxResponse {
                        sandbox: sandbox.into(),
                        operation: operation.into(),
                        ..Default::default()
                    });
                }
                state
                    .pause_contexts
                    .insert(request.request_id.clone(), intent);
                if request
                    .expected_revision
                    .is_some_and(|expected| expected != sandbox.revision)
                {
                    let message = format!("sandbox is at revision {}", sandbox.revision);
                    state.operations.insert(
                        request.request_id.clone(),
                        pb::Operation {
                            id: request.request_id.clone(),
                            action: "pause".into(),
                            target: request.sandbox.clone(),
                            state: pb::OperationState::OPERATION_STATE_FAILED.into(),
                            outcome: pb::OperationOutcome::OPERATION_OUTCOME_FAILED.into(),
                            error_code: "aborted".into(),
                            error_message: message.clone(),
                            ..Default::default()
                        },
                    );
                    return Err(ConnectError::new(connectrpc::ErrorCode::Aborted, message));
                }
                let outcome = state
                    .pause_outcome
                    .unwrap_or(pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED);
                let target = state
                    .pause_operation_target
                    .clone()
                    .unwrap_or_else(|| request.sandbox.clone());
                let sandbox = state.sandboxes.get_mut(&request.sandbox).unwrap();
                sandbox.revision += 1;
                if outcome == pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED {
                    sandbox.state = pb::SandboxState::SANDBOX_STATE_PAUSED.into();
                    observe(sandbox, pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED);
                } else {
                    if sandbox.spec.execution != pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED {
                        sandbox.generation += 1;
                        sandbox.spec.get_or_insert_default().execution =
                            pb::SandboxExecution::SANDBOX_EXECUTION_PAUSED.into();
                    }
                }
                let sandbox = sandbox.clone();
                state.operations.insert(
                    request.request_id.clone(),
                    pb::Operation {
                        id: request.request_id.clone(),
                        action: "pause".into(),
                        target,
                        state: if outcome == pb::OperationOutcome::OPERATION_OUTCOME_ACCEPTED {
                            pb::OperationState::OPERATION_STATE_PENDING
                        } else if outcome == pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED {
                            pb::OperationState::OPERATION_STATE_COMPLETED
                        } else {
                            pb::OperationState::OPERATION_STATE_FAILED
                        }
                        .into(),
                        outcome: outcome.into(),
                        generation: sandbox.generation,
                        result: Some(OpResult::Sandbox(Box::new(sandbox.clone()))),
                        ..Default::default()
                    },
                );
                let operation = state.operations[&request.request_id].clone();
                Response::ok(pb::PauseSandboxResponse {
                    sandbox: buffa::MessageField::some(sandbox),
                    operation: operation.into(),
                    ..Default::default()
                })
            })();
            let lose_reply = if reply.is_ok() {
                std::mem::take(&mut state.pause_lose_reply)
            } else if reply
                .as_ref()
                .is_err_and(|error| error.code == connectrpc::ErrorCode::Aborted)
            {
                std::mem::take(&mut state.pause_lose_conflicting_reply)
            } else {
                false
            };
            (reply, lose_reply)
        };
        if lose_reply {
            // Disconnect only after the fake has durably accepted OR refused
            // the complete intent, before either response reaches the client.
            self.lost_reply.notify_one();
            return std::future::pending().await;
        }
        reply
    }
    async fn start_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StartSandboxRequest>,
    ) -> ServiceResult<pb::StartSandboxResponse> {
        self.state
            .lock()
            .unwrap()
            .lifecycle_requests
            .push(("start".into(), request.sandbox.into()));
        // Unrecorded refusal: a transport-level error the caller must see.
        Err(ConnectError::new(
            connectrpc::ErrorCode::Unavailable,
            "guest has not drained",
        ))
    }
    async fn suspend_sandbox(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SuspendSandboxRequest>,
    ) -> ServiceResult<pb::SuspendSandboxResponse> {
        self.state
            .lock()
            .unwrap()
            .lifecycle_requests
            .push(("suspend".into(), request.sandbox.into()));
        Err(ConnectError::new(
            connectrpc::ErrorCode::Unimplemented,
            "no",
        ))
    }
}

impl SnapshotService for Fake {
    /// Live capture, as a host with `live_snapshots`: any existing sandbox.
    async fn create_snapshot(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateSnapshotRequest>,
    ) -> ServiceResult<pb::CreateSnapshotResponse> {
        let request = request.to_owned_message();
        let mut state = self.state.lock().unwrap();
        let source = state
            .sandboxes
            .get(&request.sandbox)
            .ok_or_else(not_found)?
            .clone();
        if let Some(existing) = state.snapshots.values().find(|s| s.name == request.name) {
            if existing.source_sandbox_id != source.id {
                return Err(ConnectError::new(
                    connectrpc::ErrorCode::AlreadyExists,
                    "snapshot name belongs to another source",
                ));
            }
            return Response::ok(pb::CreateSnapshotResponse {
                snapshot: buffa::MessageField::some(existing.clone()),
                ..Default::default()
            });
        }
        let snapshot = pb::Snapshot {
            id: uuid::Uuid::new_v4().to_string(),
            name: request.name.clone(),
            source_sandbox_id: source.id.clone(),
            generation_id: uuid::Uuid::new_v4().to_string(),
            residency: pb::Residency::RESIDENCY_LOCAL.into(),
            image: source.image.clone(),
            runtime: source.runtime,
            mode: if source.suspend_mode == pb::SuspendMode::SUSPEND_MODE_MEMORY {
                pb::SuspendMode::SUSPEND_MODE_MEMORY.into()
            } else {
                pb::SuspendMode::SUSPEND_MODE_FILESYSTEM.into()
            },
            create_time: "2026-11-03T00:00:00Z".into(),
            ..Default::default()
        };
        state
            .snapshots
            .insert(snapshot.id.clone(), snapshot.clone());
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
        let state = self.state.lock().unwrap();
        let snapshot = state
            .snapshots
            .get(request.snapshot)
            .ok_or_else(|| ConnectError::not_found("no such snapshot"))?;
        Response::ok(pb::GetSnapshotResponse {
            snapshot: buffa::MessageField::some(snapshot.clone()),
            ..Default::default()
        })
    }
    async fn list_snapshots(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListSnapshotsRequest>,
    ) -> ServiceResult<pb::ListSnapshotsResponse> {
        let mut snapshots: Vec<_> = self
            .state
            .lock()
            .unwrap()
            .snapshots
            .values()
            .cloned()
            .collect();
        snapshots.sort_by(|a, b| a.name.cmp(&b.name));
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
        let mut state = self.state.lock().unwrap();
        let referenced = state
            .snapshots
            .get(request.snapshot)
            .ok_or_else(|| ConnectError::not_found("no such snapshot"))?
            .referenced_by
            .clone();
        if !referenced.is_empty() {
            return Err(ConnectError::new(
                connectrpc::ErrorCode::FailedPrecondition,
                "snapshot is referenced",
            ));
        }
        state.snapshots.remove(request.snapshot);
        Response::ok(pb::DeleteSnapshotResponse::default())
    }
}

impl OperationService for Fake {
    async fn get_operation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetOperationRequest>,
    ) -> ServiceResult<pb::GetOperationResponse> {
        let mut state = self.state.lock().unwrap();
        state.operation_lookups.push(request.operation_id.into());
        let reply = state
            .operation_replies
            .get_mut(request.operation_id)
            .and_then(VecDeque::pop_front);
        let mut operation = state
            .operations
            .get(request.operation_id)
            .ok_or_else(|| ConnectError::not_found("no such operation"))?
            .clone();
        match reply {
            Some(OperationReply::Missing) => {
                return Err(ConnectError::not_found("scripted missing operation"));
            }
            Some(OperationReply::Error(code)) => {
                return Err(ConnectError::new(code, "scripted lookup error"));
            }
            Some(OperationReply::Record(recorded)) => operation = recorded,
            Some(OperationReply::Outcome(outcome)) => {
                operation.outcome = outcome.into();
                operation.state = legacy_operation_state(outcome).into();
                if outcome == pb::OperationOutcome::OPERATION_OUTCOME_FAILED {
                    operation.error_code = "failed_precondition".into();
                    operation.error_message = "scripted reconciliation failure".into();
                } else if outcome == pb::OperationOutcome::OPERATION_OUTCOME_SUPERSEDED {
                    operation.error_code = "aborted".into();
                    operation.error_message = "scripted supersession".into();
                } else if outcome == pb::OperationOutcome::OPERATION_OUTCOME_CONVERGED {
                    if operation.action == "create" {
                        let mut sandbox = state.sandboxes[&operation.target].clone();
                        sandbox.state = pb::SandboxState::SANDBOX_STATE_RUNNING.into();
                        observe(
                            &mut sandbox,
                            pb::SandboxExecution::SANDBOX_EXECUTION_RUNNING,
                        );
                        operation.result = Some(OpResult::Sandbox(Box::new(sandbox.clone())));
                        if !state.create_unready_after_convergence {
                            state.sandboxes.insert(sandbox.id.clone(), sandbox);
                        }
                    } else if operation.action == "delete" {
                        state.sandboxes.remove(&operation.target);
                    }
                }
                state
                    .operations
                    .insert(request.operation_id.into(), operation.clone());
            }
            None => {}
        }
        Response::ok(pb::GetOperationResponse {
            operation: buffa::MessageField::some(operation),
            ..Default::default()
        })
    }
}

/// Sets its flag when the server drops a call's response stream.
struct Cancelled(Arc<AtomicBool>);
impl Drop for Cancelled {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
fn event(event: Event) -> Result<pb::RunResponse, ConnectError> {
    Ok(pb::RunResponse {
        event: buffa::MessageField::some(pb::ProcessEvent {
            event: Some(event),
            ..Default::default()
        }),
        ..Default::default()
    })
}
fn exited(exit_code: i32, timed_out: bool, output_truncated: bool) -> Event {
    Event::Exited(Box::new(pb::ProcessExited {
        exit_code,
        timed_out,
        output_truncated,
        ..Default::default()
    }))
}
impl Fake {
    fn route(&self, ctx: &RequestContext) {
        let header = ctx
            .header(bruh_sandbox_api::SANDBOX_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.state.lock().unwrap().guest_headers.push(header);
    }
}
impl GuestService for Fake {
    /// An echo server at whatever address is asked for: every byte sent comes
    /// back; half-closing the request ends the response.
    async fn connect(
        &self,
        ctx: RequestContext,
        mut requests: InboundStream<pb::ConnectRequest>,
    ) -> ServiceResult<ServiceStream<pb::ConnectResponse>> {
        use pb::__buffa::oneof::{connect_request::Part as In, connect_response::Part as Out};
        self.route(&ctx);
        let first = requests
            .next()
            .await
            .ok_or_else(|| ConnectError::new(connectrpc::ErrorCode::InvalidArgument, "no start"))??
            .to_owned_message();
        let Some(In::Start(start)) = first.part else {
            return Err(ConnectError::new(
                connectrpc::ErrorCode::InvalidArgument,
                "start first",
            ));
        };
        self.state
            .lock()
            .unwrap()
            .connects
            .push((start.host.clone(), start.port));
        let connected = futures_util::stream::once(async {
            Ok(pb::ConnectResponse {
                part: Some(Out::Connected(Box::default())),
                ..Default::default()
            })
        });
        let echoed = requests.filter_map(|message| async move {
            match message.map(|m| m.to_owned_message().part) {
                Ok(Some(In::Data(data))) => Some(Ok(pb::ConnectResponse {
                    part: Some(Out::Data(data)),
                    ..Default::default()
                })),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            }
        });
        Response::ok(Box::pin(connected.chain(echoed)) as ServiceStream<_>)
    }
    async fn exec(
        &self,
        _: RequestContext,
        _: InboundStream<pb::ExecRequest>,
    ) -> ServiceResult<ServiceStream<pb::ExecResponse>> {
        Err(ConnectError::new(
            connectrpc::ErrorCode::Unimplemented,
            "exec",
        ))
    }
    async fn run(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::RunRequest>,
    ) -> ServiceResult<ServiceStream<pb::RunResponse>> {
        self.route(&ctx);
        let process = request
            .to_owned_message()
            .process
            .into_option()
            .unwrap_or_default();
        assert_eq!(process.output_limit_bytes, 60_000);
        assert_eq!(process.working_directory, "/workspace");
        let events: Vec<_> = match process.shell.as_str() {
            "mixed" => vec![
                event(Event::Started(Box::default())),
                event(Event::Stdout(b"one ".to_vec())),
                event(Event::Stderr(b"two ".to_vec())),
                event(Event::Stdout(b"three".to_vec())),
                event(exited(3, false, false)),
            ],
            "big" => vec![
                event(Event::Stdout(vec![b'x'; 70_000])),
                event(exited(0, false, false)),
            ],
            "slow" => vec![event(exited(137, true, false))],
            "hang" => {
                let guard = Cancelled(self.cancelled.clone());
                let stream =
                    futures_util::stream::once(async { event(Event::Started(Box::default())) })
                        .chain(futures_util::stream::pending())
                        .map(move |item| {
                            let _ = &guard;
                            item
                        });
                return Response::ok(Box::pin(stream) as ServiceStream<_>);
            }
            other => panic!("unexpected command {other}"),
        };
        Response::ok(Box::pin(futures_util::stream::iter(events)) as ServiceStream<_>)
    }
    async fn read_file(
        &self,
        ctx: RequestContext,
        request: ServiceRequest<'_, pb::ReadFileRequest>,
    ) -> ServiceResult<ServiceStream<pb::ReadFileResponse>> {
        self.route(&ctx);
        let bytes = self
            .state
            .lock()
            .unwrap()
            .files
            .get(request.path)
            .cloned()
            .ok_or_else(|| ConnectError::not_found("no such file"))?;
        let chunks: Vec<_> = bytes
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
        ctx: RequestContext,
        mut requests: InboundStream<pb::WriteFileRequest>,
    ) -> ServiceResult<pb::WriteFileResponse> {
        use pb::__buffa::oneof::write_file_request::Part;
        self.route(&ctx);
        let mut path = None;
        let mut data = Vec::new();
        while let Some(message) = requests.next().await {
            match message?.to_owned_message().part {
                Some(Part::Header(header)) => {
                    assert!(path.is_none() && data.is_empty(), "header must come first");
                    assert!(!header.append && !header.create_parents);
                    path = Some(header.path);
                }
                Some(Part::Data(bytes)) => data.extend(bytes),
                None => {}
            }
        }
        let written = data.len() as u64;
        self.state
            .lock()
            .unwrap()
            .files
            .insert(path.expect("header"), data);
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
        self.route(&ctx);
        self.state
            .lock()
            .unwrap()
            .directories
            .push((request.path.to_owned(), request.parents));
        Response::ok(pb::MakeDirectoryResponse::default())
    }
    async fn get_guest(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::GetGuestRequest>,
    ) -> ServiceResult<pb::GetGuestResponse> {
        Response::ok(pb::GetGuestResponse::default())
    }
    async fn hold(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::HoldRequest>,
    ) -> ServiceResult<pb::HoldResponse> {
        Err(ConnectError::new(
            connectrpc::ErrorCode::Unimplemented,
            "not proxied",
        ))
    }
    async fn release(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ReleaseRequest>,
    ) -> ServiceResult<pb::ReleaseResponse> {
        Err(ConnectError::new(
            connectrpc::ErrorCode::Unimplemented,
            "not proxied",
        ))
    }
}

/// A channel whose every connection is a fresh pipe to `fake`.
pub fn channel(fake: Arc<Fake>) -> Channel {
    let router = SandboxServiceExt::register(fake.clone(), connectrpc::Router::new());
    let router = HostServiceExt::register(fake.clone(), router);
    let router = OperationServiceExt::register(fake.clone(), router);
    let router = SnapshotServiceExt::register(fake.clone(), router);
    let router = GuestServiceExt::register(fake.clone(), router);
    let service = connectrpc::ConnectRpcService::new(router);
    Channel::with_connector(tower::service_fn(move |_: http::Uri| {
        let service = service.clone();
        let fake = fake.clone();
        async move {
            let (client, server) = tokio::io::duplex(1 << 20);
            tokio::spawn(async move {
                let builder =
                    hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new());
                let connection = builder.serve_connection(
                    hyper_util::rt::TokioIo::new(server),
                    hyper_util::service::TowerToHyperService::new(service),
                );
                tokio::select! {
                    _ = connection => {},
                    _ = fake.lost_reply.notified() => {},
                }
            });
            Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
        }
    }))
}
pub fn requested() -> Config {
    serde_json::from_value(json!({"endpoint":"unix:///tmp/offline-sandbox-host.sock","image":"example.invalid/bruh:dev"})).unwrap()
}
pub fn fake() -> Arc<Fake> {
    let fake = Arc::new(Fake::default());
    {
        let mut state = fake.state.lock().unwrap();
        state.host_id = HOST.into();
        state.runtimes = vec![pb::Runtime::RUNTIME_GVISOR];
    }
    fake
}

/// A provider for `config` whose sandbox [`ID`] is prepared and running on `fake`.
pub async fn running(fake: &Arc<Fake>, config: Config) -> crate::SandboxHost {
    use bruh_compute::Provider;
    let host = crate::SandboxHost::with_channel("test".into(), config, channel(fake.clone()))
        .expect("valid configuration");
    let frozen = host.prepare(ID, "dev").await.expect("prepare");
    let host = crate::SandboxHost::with_channel("test".into(), frozen, channel(fake.clone()))
        .expect("valid frozen configuration");
    host.create(ID).await.expect("create");
    host
}
