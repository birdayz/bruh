//! Script-mediated MCP `elicitation/create` routing with secret-handle substitution.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bruh_agents::{AgentTools, Caller};
use bruh_core::tool::{
    Async, Concurrency, Done, Rejected, Tool, ToolCtx, ToolDef, ToolOut, ToolSet,
};
use bruh_core::{Exposure, Registry};
use bruh_secrets::{HANDLE_PREFIX, ResolvedField, SecretBroker, SecretTarget};
use rmcp::Peer;
use rmcp::RoleClient;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ElicitRequestParams, ElicitResult, ElicitationAction,
};
use rmcp::service::ServiceError;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

const CALL_TIMEOUT: Duration = Duration::from_secs(120);

tokio::task_local! {
    static CURRENT_ROUTER: Arc<ElicitationRouter>;
}

pub(crate) async fn scope<F: Future>(router: Arc<ElicitationRouter>, fut: F) -> F::Output {
    CURRENT_ROUTER.scope(router, fut).await
}

pub(crate) fn current() -> Option<Arc<ElicitationRouter>> {
    CURRENT_ROUTER.try_with(Arc::clone).ok()
}

/// Shared coordinator for script-mediated MCP `elicitation/create` requests.
#[derive(Clone)]
pub struct ElicitationRouter {
    inner: Arc<RouterInner>,
}

struct RouterInner {
    secrets: Option<Arc<SecretBroker>>,
    state: Mutex<RouterState>,
    next_conn_id: AtomicU64,
    park_timeout: Duration,
}

#[derive(Default)]
struct RouterState {
    peers: HashMap<String, RegisteredPeer>,
    active_slots: HashMap<String, ActiveSlot>,
    parked: HashMap<String, ParkedCall>,
}

#[derive(Clone)]
struct RegisteredPeer {
    conn_id: u64,
    peer: Peer<RoleClient>,
    revoked: Arc<AtomicBool>,
    ordinary_in_flight: usize,
}

pub(crate) struct OrdinaryCallGuard {
    inner: Arc<RouterInner>,
    server: String,
    conn_id: u64,
}

impl Drop for OrdinaryCallGuard {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap();
        if let Some(peer) = state.peers.get_mut(&self.server)
            && peer.conn_id == self.conn_id
            && peer.ordinary_in_flight > 0
        {
            peer.ordinary_in_flight -= 1;
        }
    }
}

struct ActiveSlot {
    conn_id: u64,
    conversation: Arc<str>,
    elicit_tx: mpsc::UnboundedSender<IncomingElicitation>,
    abort: tokio::task::AbortHandle,
}

struct IncomingElicitation {
    request: ElicitRequestParams,
    reply_tx: oneshot::Sender<Result<ElicitResult, rmcp::ErrorData>>,
}

/// Who calls through a router: one agent of one conversation, with that
/// conversation's secrets. A router a host's conversations share keeps each
/// conversation's parked elicitations its own.
#[derive(Clone)]
struct Owner {
    /// Empty for a router's own callers ([`ElicitationTools::new`]).
    conversation: Arc<str>,
    agent: String,
    secrets: Option<Arc<SecretBroker>>,
}

struct ActiveCall {
    conn_id: u64,
    server: String,
    full_tool_name: String,
    agent: String,
    conversation: Arc<str>,
    secrets: Option<Arc<SecretBroker>>,
    all_resolved: Vec<ResolvedField>,
    elicit_rx: mpsc::UnboundedReceiver<IncomingElicitation>,
    call_rx: oneshot::Receiver<
        Result<Result<CallToolResult, ServiceError>, tokio::time::error::Elapsed>,
    >,
    call_finished: Arc<AtomicBool>,
    call_task: tokio::task::JoinHandle<()>,
}

struct ParkedCall {
    conn_id: u64,
    server: String,
    agent: String,
    conversation: Arc<str>,
    message: String,
    reply_tx: oneshot::Sender<Result<ElicitResult, rmcp::ErrorData>>,
    reaper: tokio::task::AbortHandle,
    call: ActiveCall,
}

fn cancel_parked(parked: ParkedCall) {
    parked.reaper.abort();
    parked.call.call_task.abort();
    let _ = parked
        .reply_tx
        .send(Ok(ElicitResult::new(ElicitationAction::Cancel)));
}

/// RAII registration for an active MCP server peer.
pub(crate) struct PeerGuard {
    inner: Arc<RouterInner>,
    server: String,
    conn_id: u64,
    revoked: Arc<AtomicBool>,
}

impl PeerGuard {
    pub(crate) fn begin_ordinary_call(&self) -> Result<OrdinaryCallGuard, String> {
        if self.revoked.load(Ordering::Acquire) {
            return Err("MCP server was removed or reconfigured".into());
        }
        let mut state = self.inner.state.lock().unwrap();
        if state.active_slots.contains_key(&self.server) {
            return Err(format!(
                "an elicitation-capable call is already active for MCP server `{}`",
                self.server
            ));
        }
        let Some(peer) = state
            .peers
            .get_mut(&self.server)
            .filter(|p| p.conn_id == self.conn_id && !p.revoked.load(Ordering::Acquire))
        else {
            return Err("MCP server was removed or reconfigured".into());
        };
        peer.ordinary_in_flight += 1;
        Ok(OrdinaryCallGuard {
            inner: Arc::clone(&self.inner),
            server: self.server.clone(),
            conn_id: self.conn_id,
        })
    }

    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
        let removed_parked = {
            let mut state = self.inner.state.lock().unwrap();
            if state
                .peers
                .get(&self.server)
                .is_some_and(|p| p.conn_id == self.conn_id)
            {
                state.peers.remove(&self.server);
            }
            if state
                .active_slots
                .get(&self.server)
                .is_some_and(|s| s.conn_id == self.conn_id)
                && let Some(slot) = state.active_slots.remove(&self.server)
            {
                slot.abort.abort();
            }
            let doomed: Vec<String> = state
                .parked
                .iter()
                .filter(|(_, p)| p.conn_id == self.conn_id)
                .map(|(id, _)| id.clone())
                .collect();
            doomed
                .into_iter()
                .filter_map(|id| state.parked.remove(&id))
                .collect::<Vec<_>>()
        };
        for parked in removed_parked {
            cancel_parked(parked);
        }
    }
}

impl Drop for PeerGuard {
    fn drop(&mut self) {
        self.revoke();
    }
}

/// RAII guard for an in-flight `elicitation.call` or `elicitation.respond` step.
/// Dropping the awaiting future immediately cancels the MCP `tools/call` and
/// releases the server's elicitation slot.
struct CallSlotGuard {
    inner: Arc<RouterInner>,
    server: String,
    conn_id: u64,
    abort: tokio::task::AbortHandle,
    active: bool,
}

impl CallSlotGuard {
    fn disarm(&mut self) {
        self.active = false;
    }

    fn finish_slot(&mut self) {
        self.active = false;
        let mut state = self.inner.state.lock().unwrap();
        if state
            .active_slots
            .get(&self.server)
            .is_some_and(|s| s.conn_id == self.conn_id)
        {
            state.active_slots.remove(&self.server);
        }
    }
}

impl Drop for CallSlotGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.abort.abort();
        let removed_parked = {
            let mut state = self.inner.state.lock().unwrap();
            if state
                .active_slots
                .get(&self.server)
                .is_some_and(|s| s.conn_id == self.conn_id)
            {
                state.active_slots.remove(&self.server);
            }
            let doomed: Vec<String> = state
                .parked
                .iter()
                .filter(|(_, p)| p.conn_id == self.conn_id && p.server == self.server)
                .map(|(id, _)| id.clone())
                .collect();
            doomed
                .into_iter()
                .filter_map(|id| state.parked.remove(&id))
                .collect::<Vec<_>>()
        };
        for parked in removed_parked {
            cancel_parked(parked);
        }
    }
}

impl Default for ElicitationRouter {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ElicitationRouter {
    pub fn new(secrets: Option<Arc<SecretBroker>>) -> Self {
        Self::with_timeout(secrets, CALL_TIMEOUT)
    }

    #[cfg(test)]
    fn parked_call_finished(&self, elicit_id: &str) -> Option<bool> {
        let state = self.inner.state.lock().unwrap();
        state
            .parked
            .get(elicit_id)
            .map(|p| p.call.call_finished.load(Ordering::Acquire))
    }

    fn with_timeout(secrets: Option<Arc<SecretBroker>>, park_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(RouterInner {
                secrets,
                state: Mutex::new(RouterState::default()),
                next_conn_id: AtomicU64::new(1),
                park_timeout,
            }),
        }
    }

    fn revoke_conversation(&self, conversation: &str) {
        let removed_parked = {
            let mut state = self.inner.state.lock().unwrap();
            let doomed_slots: Vec<String> = state
                .active_slots
                .iter()
                .filter(|(_, slot)| slot.conversation.as_ref() == conversation)
                .map(|(server, _)| server.clone())
                .collect();
            for server in doomed_slots {
                if let Some(slot) = state.active_slots.remove(&server) {
                    slot.abort.abort();
                }
            }
            let doomed_parked: Vec<String> = state
                .parked
                .iter()
                .filter(|(_, p)| p.conversation.as_ref() == conversation)
                .map(|(id, _)| id.clone())
                .collect();
            doomed_parked
                .into_iter()
                .filter_map(|id| state.parked.remove(&id))
                .collect::<Vec<_>>()
        };
        for parked in removed_parked {
            cancel_parked(parked);
        }
    }

    pub fn tools_for_agent(&self, agent: impl Into<String>) -> ToolSet {
        build_tool_set(self.clone(), self.owner(agent.into()))
    }

    /// A caller using this router's own secrets.
    fn owner(&self, agent: String) -> Owner {
        Owner {
            conversation: Arc::from(""),
            agent,
            secrets: self.inner.secrets.clone(),
        }
    }

    pub fn register_nested(
        &self,
        registry: &Registry,
        agent: impl Into<String>,
    ) -> std::result::Result<(), Rejected> {
        let defs = registry.register_set(self.tools_for_agent(agent))?;
        defs.set_exposure(Exposure::Nested)?;
        Ok(())
    }

    pub(crate) fn register_peer(&self, server: &str, peer: Peer<RoleClient>) -> PeerGuard {
        let conn_id = self.inner.next_conn_id.fetch_add(1, Ordering::Relaxed);
        let revoked = Arc::new(AtomicBool::new(false));
        let removed_parked = {
            let mut state = self.inner.state.lock().unwrap();
            if let Some(prev_slot) = state.active_slots.remove(server) {
                prev_slot.abort.abort();
            }
            let doomed: Vec<String> = state
                .parked
                .iter()
                .filter(|(_, p)| p.server == server)
                .map(|(id, _)| id.clone())
                .collect();
            let removed = doomed
                .into_iter()
                .filter_map(|id| state.parked.remove(&id))
                .collect::<Vec<_>>();
            state.peers.insert(
                server.to_string(),
                RegisteredPeer {
                    conn_id,
                    peer,
                    revoked: Arc::clone(&revoked),
                    ordinary_in_flight: 0,
                },
            );
            removed
        };
        for parked in removed_parked {
            cancel_parked(parked);
        }
        PeerGuard {
            inner: Arc::clone(&self.inner),
            server: server.to_string(),
            conn_id,
            revoked,
        }
    }

    pub(crate) async fn handle_elicitation(
        &self,
        server: &str,
        request: ElicitRequestParams,
    ) -> Result<ElicitResult, rmcp::ErrorData> {
        let elicit_tx = {
            let state = self.inner.state.lock().unwrap();
            if state
                .peers
                .get(server)
                .is_some_and(|p| p.ordinary_in_flight > 0)
            {
                None
            } else {
                state
                    .active_slots
                    .get(server)
                    .map(|slot| slot.elicit_tx.clone())
            }
        };
        let Some(elicit_tx) = elicit_tx else {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        if elicit_tx
            .send(IncomingElicitation { request, reply_tx })
            .is_err()
        {
            return Ok(ElicitResult::new(ElicitationAction::Decline));
        }
        match tokio::time::timeout(self.inner.park_timeout, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) | Err(_) => Ok(ElicitResult::new(ElicitationAction::Cancel)),
        }
    }

    async fn call_tool(&self, owner: &Owner, args: Value) -> Result<Value, String> {
        let agent = owner.agent.as_str();
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct CallArgs {
            tool: String,
            arguments: Option<Value>,
        }

        let args: CallArgs =
            serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
        let mut raw_arguments = args.arguments.unwrap_or_else(|| json!({}));
        if !raw_arguments.is_object() {
            return Err("arguments must be an object".into());
        }

        let (server, remote_tool, registered) = self.resolve_target(&args.tool)?;
        if registered.revoked.load(Ordering::Acquire) {
            return Err("MCP server was removed or reconfigured".into());
        }

        let mut all_resolved = Vec::new();
        if let Some(broker) = &owner.secrets {
            let handles = broker.extract_handles(&raw_arguments);
            if !handles.is_empty() {
                let summary = summarize_args(&raw_arguments);
                let resolved = broker
                    .authorize_and_resolve(
                        agent,
                        SecretTarget::Tool {
                            name: args.tool.clone(),
                            summary,
                        },
                        &handles,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                substitute_json(&mut raw_arguments, &resolved);
                all_resolved.extend(resolved);
            }
        }

        let arg_map = raw_arguments
            .as_object()
            .cloned()
            .ok_or_else(|| "arguments must be an object".to_string())?;
        drop(raw_arguments);

        let (elicit_tx, elicit_rx) = mpsc::unbounded_channel();
        let (call_tx, call_rx) = oneshot::channel();
        let call_finished = Arc::new(AtomicBool::new(false));
        let call_finished_flag = Arc::clone(&call_finished);

        let peer = registered.peer.clone();
        let remote_name = remote_tool.clone();

        let call_task =
            {
                let mut state = self.inner.state.lock().unwrap();
                let Some(current) = state.peers.get(&server).filter(|p| {
                    p.conn_id == registered.conn_id && !p.revoked.load(Ordering::Acquire)
                }) else {
                    return Err("MCP server was removed or reconfigured".into());
                };
                if current.ordinary_in_flight > 0 {
                    return Err(format!(
                        "an ordinary MCP tool call is already in flight for MCP server `{server}`"
                    ));
                }
                if state.active_slots.contains_key(&server) {
                    return Err(format!(
                        "an elicitation-capable call is already active for MCP server `{server}`"
                    ));
                }
                let handle = tokio::spawn(async move {
                    let request = CallToolRequestParams::new(remote_name).with_arguments(arg_map);
                    let result = tokio::time::timeout(CALL_TIMEOUT, peer.call_tool(request)).await;
                    let _ = call_tx.send(result);
                    call_finished_flag.store(true, Ordering::Release);
                });
                state.active_slots.insert(
                    server.clone(),
                    ActiveSlot {
                        conn_id: registered.conn_id,
                        conversation: Arc::clone(&owner.conversation),
                        elicit_tx,
                        abort: handle.abort_handle(),
                    },
                );
                handle
            };

        let guard = CallSlotGuard {
            inner: Arc::clone(&self.inner),
            server: server.clone(),
            conn_id: registered.conn_id,
            abort: call_task.abort_handle(),
            active: true,
        };

        let call = ActiveCall {
            conn_id: registered.conn_id,
            server,
            full_tool_name: args.tool,
            agent: agent.to_string(),
            conversation: Arc::clone(&owner.conversation),
            secrets: owner.secrets.clone(),
            all_resolved,
            elicit_rx,
            call_rx,
            call_finished,
            call_task,
        };

        self.drive_step(call, guard).await
    }

    async fn respond(&self, owner: &Owner, args: Value) -> Result<Value, String> {
        let agent = owner.agent.as_str();
        #[derive(Deserialize)]
        #[serde(rename_all = "lowercase")]
        enum RespondAction {
            Accept,
            Decline,
            Cancel,
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RespondArgs {
            id: String,
            action: RespondAction,
            content: Option<Value>,
        }

        let args: RespondArgs =
            serde_json::from_value(args).map_err(|e| format!("bad arguments: {e}"))?;
        if let Some(content) = &args.content
            && !content.is_object()
        {
            return Err("content must be an object".into());
        }

        let mut parked = {
            let mut state = self.inner.state.lock().unwrap();
            let Some(existing) = state
                .parked
                .get(&args.id)
                .filter(|parked| parked.conversation == owner.conversation)
            else {
                return Err(format!("unknown or expired elicitation id `{}`", args.id));
            };
            if existing.agent != agent {
                return Err(format!(
                    "elicitation id `{}` belongs to agent `{}`",
                    args.id, existing.agent
                ));
            }
            state.parked.remove(&args.id).expect("checked above")
        };
        parked.reaper.abort();

        let guard = CallSlotGuard {
            inner: Arc::clone(&self.inner),
            server: parked.server.clone(),
            conn_id: parked.conn_id,
            abort: parked.call.call_task.abort_handle(),
            active: true,
        };

        if parked.call.call_finished.load(Ordering::Acquire) {
            let _ = parked
                .reply_tx
                .send(Ok(ElicitResult::new(ElicitationAction::Cancel)));
            return self.drive_step(parked.call, guard).await;
        }

        let elicit_result = match args.action {
            RespondAction::Accept => {
                let mut result = ElicitResult::new(ElicitationAction::Accept);
                if let Some(mut content) = args.content {
                    if let Some(broker) = &parked.call.secrets {
                        let handles = broker.extract_handles(&content);
                        if !handles.is_empty() {
                            let resolved = broker
                                .authorize_and_resolve(
                                    agent,
                                    SecretTarget::Elicitation {
                                        server: parked.server.clone(),
                                        message: parked.message.clone(),
                                    },
                                    &handles,
                                )
                                .await
                                .map_err(|e| e.to_string())?;
                            substitute_json(&mut content, &resolved);
                            parked.call.all_resolved.extend(resolved);
                        }
                    }
                    result = result.with_content(content);
                }
                result
            }
            RespondAction::Decline => ElicitResult::new(ElicitationAction::Decline),
            RespondAction::Cancel => ElicitResult::new(ElicitationAction::Cancel),
        };

        let _ = parked.reply_tx.send(Ok(elicit_result));
        self.drive_step(parked.call, guard).await
    }

    async fn drive_step(
        &self,
        mut call: ActiveCall,
        mut guard: CallSlotGuard,
    ) -> Result<Value, String> {
        enum StepResult {
            Elicit(IncomingElicitation),
            Complete(Result<Result<CallToolResult, ServiceError>, tokio::time::error::Elapsed>),
            Closed,
        }

        let step = tokio::select! {
            biased;
            res = &mut call.call_rx => match res {
                Ok(res) => StepResult::Complete(res),
                Err(_) => StepResult::Closed,
            },
            incoming = call.elicit_rx.recv() => match incoming {
                Some(incoming) => StepResult::Elicit(incoming),
                None => match (&mut call.call_rx).await {
                    Ok(res) => StepResult::Complete(res),
                    Err(_) => StepResult::Closed,
                },
            },
        };

        match step {
            StepResult::Elicit(incoming) => {
                let elicit_id = Uuid::new_v4().to_string();
                let (mode, message, schema, url, server_elicitation_id) = match &incoming.request {
                    ElicitRequestParams::FormElicitationParams {
                        message,
                        requested_schema,
                        ..
                    } => {
                        let schema = serde_json::to_value(requested_schema)
                            .map_err(|e| format!("failed to serialize elicitation schema: {e}"))?;
                        ("form", message.clone(), schema, Value::Null, Value::Null)
                    }
                    ElicitRequestParams::UrlElicitationParams {
                        message,
                        url,
                        elicitation_id,
                        ..
                    } => (
                        "url",
                        message.clone(),
                        Value::Null,
                        Value::String(url.clone()),
                        Value::String(elicitation_id.clone()),
                    ),
                    _ => {
                        return Err("unsupported MCP elicitation mode".into());
                    }
                };

                // The server has seen the secrets: what it asks is checked like
                // what it returns.
                if let Some(broker) = &call.secrets
                    && !call.all_resolved.is_empty()
                {
                    let asked = Done::json(json!({
                        "message": message,
                        "schema": schema,
                        "url": url,
                        "elicitation_id": server_elicitation_id,
                    }));
                    let inspected = broker
                        .inspect_output(
                            &call.agent,
                            &call.full_tool_name,
                            &call.all_resolved,
                            asked,
                        )
                        .await;
                    if inspected.is_error {
                        let _ = incoming
                            .reply_tx
                            .send(Ok(ElicitResult::new(ElicitationAction::Cancel)));
                        call.call_task.abort();
                        guard.finish_slot();
                        return Err(inspected.text);
                    }
                }

                {
                    let mut state = self.inner.state.lock().unwrap();
                    if !state
                        .active_slots
                        .get(&call.server)
                        .is_some_and(|s| s.conn_id == call.conn_id)
                    {
                        return Err("MCP server was removed or reconfigured".into());
                    }
                    guard.disarm();
                    let park_timeout = self.inner.park_timeout;
                    let inner = Arc::clone(&self.inner);
                    let elicit_id_bg = elicit_id.clone();
                    let reaper = tokio::spawn(async move {
                        tokio::time::sleep(park_timeout).await;
                        let removed = {
                            let mut state = inner.state.lock().unwrap();
                            let Some(parked) = state.parked.remove(&elicit_id_bg) else {
                                return;
                            };
                            if state
                                .active_slots
                                .get(&parked.server)
                                .is_some_and(|s| s.conn_id == parked.conn_id)
                            {
                                state.active_slots.remove(&parked.server);
                            }
                            parked
                        };
                        let _ = removed
                            .reply_tx
                            .send(Ok(ElicitResult::new(ElicitationAction::Cancel)));
                        removed.call.call_task.abort();
                    })
                    .abort_handle();
                    state.parked.insert(
                        elicit_id.clone(),
                        ParkedCall {
                            conn_id: call.conn_id,
                            server: call.server.clone(),
                            agent: call.agent.clone(),
                            conversation: Arc::clone(&call.conversation),
                            message: message.clone(),
                            reply_tx: incoming.reply_tx,
                            reaper,
                            call,
                        },
                    );
                }

                Ok(json!({
                    "status": "elicit",
                    "elicit": {
                        "id": elicit_id,
                        "server": guard.server,
                        "mode": mode,
                        "message": message,
                        "schema": schema,
                        "url": url,
                        "elicitation_id": server_elicitation_id,
                    }
                }))
            }
            StepResult::Complete(call_res) => {
                guard.finish_slot();
                let done = match call_res {
                    Ok(Ok(result)) => {
                        let value = serde_json::to_value(result)
                            .map_err(|_| "MCP result conversion failed".to_string())?;
                        tokio::task::spawn_blocking(move || crate::stdio::translate_result(value))
                            .await
                            .map_err(|e| format!("MCP result translator stopped: {e}"))?
                    }
                    Ok(Err(ServiceError::McpError(error))) => Done::err(error.message.to_string()),
                    Ok(Err(_)) => return Err("MCP tool call failed".into()),
                    Err(_) => return Err("MCP tool call timed out".into()),
                };

                let done = if let Some(broker) = &call.secrets
                    && !call.all_resolved.is_empty()
                {
                    let prefix =
                        format!("tool output from `{}` was blocked (", call.full_tool_name);
                    let already_had_prefix = done.is_error && done.text.starts_with(&prefix);
                    let inspected = broker
                        .inspect_output(&call.agent, &call.full_tool_name, &call.all_resolved, done)
                        .await;
                    if !already_had_prefix
                        && inspected.is_error
                        && inspected.text.starts_with(&prefix)
                    {
                        return Err(inspected.text);
                    }
                    inspected
                } else {
                    done
                };

                let result = done_result_value(&done);
                Ok(json!({
                    "status": "complete",
                    "result": result,
                    "is_error": done.is_error,
                }))
            }
            StepResult::Closed => {
                guard.finish_slot();
                Err("MCP server was removed or reconfigured".into())
            }
        }
    }

    fn resolve_target(&self, tool: &str) -> Result<(String, String, RegisteredPeer), String> {
        if !tool.contains('.') {
            return Err("tool must be in \"<server>.<tool>\" format".into());
        }
        let state = self.inner.state.lock().unwrap();
        let best = state
            .peers
            .iter()
            .filter_map(|(server, peer)| {
                let rest = tool.strip_prefix(server.as_str())?.strip_prefix('.')?;
                (!rest.is_empty()).then_some((server.clone(), rest.to_string(), peer.clone()))
            })
            .max_by_key(|(server, _, _)| server.len());

        best.ok_or_else(|| format!("unknown or disconnected MCP server for tool `{tool}`"))
    }
}

/// Nested `elicitation.call` and `elicitation.respond` script tools,
/// registered per agent via [`bruh_agents::Agents::add_agent_tools`].
pub struct ElicitationTools {
    router: Arc<ElicitationRouter>,
    /// `None`: the router's own callers, with its secrets.
    conversation: Option<(Arc<str>, Option<Arc<SecretBroker>>)>,
}

impl Drop for ElicitationTools {
    fn drop(&mut self) {
        if let Some((conversation, _)) = &self.conversation {
            self.router.revoke_conversation(conversation);
        }
    }
}

impl ElicitationTools {
    pub fn new(router: Arc<ElicitationRouter>) -> Self {
        Self {
            router,
            conversation: None,
        }
    }

    #[cfg(test)]
    fn tools_for_test_agent(&self, agent: &str) -> ToolSet {
        let owner = match &self.conversation {
            Some((conversation, secrets)) => Owner {
                conversation: Arc::clone(conversation),
                agent: agent.to_string(),
                secrets: secrets.clone(),
            },
            None => self.router.owner(agent.to_string()),
        };
        build_tool_set((*self.router).clone(), owner)
    }

    /// One conversation's tools on a router its host shares: calls resolve
    /// `secrets`, and only this conversation can answer its elicitations.
    pub fn for_conversation(
        router: Arc<ElicitationRouter>,
        secrets: Option<Arc<SecretBroker>>,
    ) -> Self {
        Self {
            router,
            conversation: Some((Arc::from(Uuid::new_v4().to_string()), secrets)),
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Call,
    Respond,
}

const KINDS: [Kind; 2] = [Kind::Call, Kind::Respond];

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Call => "elicitation.call",
            Kind::Respond => "elicitation.respond",
        }
    }
}

impl AgentTools for ElicitationTools {
    fn names(&self) -> Vec<String> {
        KINDS.iter().map(|k| k.name().to_string()).collect()
    }

    fn tools(&self, caller: Caller) -> ToolSet {
        let agent = caller.name().to_string();
        let owner = match &self.conversation {
            Some((conversation, secrets)) => Owner {
                conversation: Arc::clone(conversation),
                agent,
                secrets: secrets.clone(),
            },
            None => self.router.owner(agent),
        };
        build_tool_set((*self.router).clone(), owner)
    }
}

fn build_tool_set(router: ElicitationRouter, owner: Owner) -> ToolSet {
    let mut set = ToolSet::new();
    for kind in KINDS {
        let tool = ElicitationTool {
            router: router.clone(),
            owner: owner.clone(),
            kind,
        };
        let def = tool.definition();
        set.push(Arc::new(tool), def);
    }
    set
}

struct ElicitationTool {
    router: ElicitationRouter,
    owner: Owner,
    kind: Kind,
}

impl ElicitationTool {
    fn definition(&self) -> ToolDef {
        let (description, parameters) = match self.kind {
            Kind::Call => (
                "Call an MCP tool (`<server>.<tool>`) with script-mediated elicitation support. \
                 Returns `{ status: 'complete', result, is_error }` or `{ status: 'elicit', elicit }`. \
                 Opaque `bruh_secret_*` handles in `arguments` are authorized and resolved at the tool boundary."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "tool": { "type": "string", "description": "Fully qualified MCP tool name (`<server>.<tool>`)." },
                        "arguments": { "type": "object", "description": "Optional arguments object for the MCP tool." }
                    },
                    "required": ["tool"],
                    "additionalProperties": false
                }),
            ),
            Kind::Respond => (
                "Respond to a pending MCP `elicitation/create` request (`id`) and await the next step. \
                 Opaque `bruh_secret_*` handles in `content` are authorized and injected without entering script memory."
                    .to_string(),
                json!({
                    "type": "object",
                    "properties": {
                        "id": { "type": "string", "description": "Elicitation ID from the previous step." },
                        "action": { "type": "string", "enum": ["accept", "decline", "cancel"] },
                        "content": { "type": "object", "description": "Form response object when action is `accept`." }
                    },
                    "required": ["id", "action"],
                    "additionalProperties": false
                }),
            ),
        };
        ToolDef {
            name: self.kind.name().into(),
            description,
            parameters,
            asyncness: Async::Never,
            concurrency: Concurrency::Exclusive,
        }
    }
}

#[async_trait]
impl Tool for ElicitationTool {
    fn fork_for_agent(&self, agent: &str) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self {
            router: self.router.clone(),
            owner: Owner {
                agent: agent.to_string(),
                ..self.owner.clone()
            },
            kind: self.kind,
        }))
    }

    fn output_schema(&self) -> Option<Value> {
        Some(json!({ "type": "object" }))
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOut {
        let result = match self.kind {
            Kind::Call => self.router.call_tool(&self.owner, args).await,
            Kind::Respond => self.router.respond(&self.owner, args).await,
        };
        match result {
            Ok(value) => ToolOut::Done(Done::json(value)),
            Err(error) => ToolOut::err(error),
        }
    }
}

fn done_result_value(done: &Done) -> Value {
    match done.code_value(false) {
        Ok(val) => val,
        Err(err) => Value::String(err),
    }
}

fn summarize_args(args: &Value) -> String {
    let raw = args.to_string();
    const MAX: usize = 200;
    if raw.len() <= MAX {
        return raw;
    }
    let mut end = MAX;
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &raw[..end])
}

fn substitute_str(s: &str, resolved: &[ResolvedField]) -> Option<String> {
    if let Some(exact) = resolved.iter().find(|r| r.handle == s) {
        return Some(exact.value.as_str().to_string());
    }
    if s.contains(HANDLE_PREFIX) {
        let mut next = s.to_string();
        let mut changed = false;
        for field in resolved {
            if next.contains(&field.handle) {
                next = next.replace(&field.handle, field.value.as_str());
                changed = true;
            }
        }
        if changed {
            return Some(next);
        }
    }
    None
}

fn substitute_json(value: &mut Value, resolved: &[ResolvedField]) {
    match value {
        Value::String(s) => {
            if let Some(next) = substitute_str(s, resolved) {
                *s = next;
            }
        }
        Value::Array(items) => {
            for item in items {
                substitute_json(item, resolved);
            }
        }
        Value::Object(map) => {
            if map.keys().any(|k| k.contains(HANDLE_PREFIX)) {
                let mut new_map = serde_json::Map::with_capacity(map.len());
                for (k, mut v) in std::mem::take(map) {
                    let next_k = substitute_str(&k, resolved).unwrap_or(k);
                    substitute_json(&mut v, resolved);
                    new_map.insert(next_k, v);
                }
                *map = new_map;
            } else {
                for (_, v) in map.iter_mut() {
                    substitute_json(v, resolved);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApplyState, Reconciler, StdioConnector, exposure};
    use bruh_config::{Config, ConfigHub, McpServer, MemoryLoader, StdioMcpServer};
    use bruh_secrets::{
        ApprovalDecision, ListFilter, MemoryVault, SecretBroker, SecretRequestKind, SecretTarget,
        VaultHub,
    };
    use std::collections::BTreeMap;

    async fn setup_reconciler_with_stdio(
        server_id: &str,
        script: &str,
        env: BTreeMap<String, String>,
        secrets: Option<Arc<SecretBroker>>,
    ) -> (
        ConfigHub<Config>,
        bruh_config::runtime::Runtime<Config>,
        Reconciler,
    ) {
        let router = Arc::new(ElicitationRouter::new(secrets));
        setup_reconciler_with_router(server_id, script, env, router).await
    }

    async fn setup_reconciler_with_router(
        server_id: &str,
        script: &str,
        env: BTreeMap<String, String>,
        router: Arc<ElicitationRouter>,
    ) -> (
        ConfigHub<Config>,
        bruh_config::runtime::Runtime<Config>,
        Reconciler,
    ) {
        let mut cfg = Config {
            version: 1,
            ..Config::default()
        };
        cfg.mcp.servers.insert(
            server_id.into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env,
                }),
            },
        );
        let loader = MemoryLoader::new(cfg.clone());
        let config_hub = ConfigHub::start(loader).await.unwrap();
        let mut owner = bruh_config::runtime::Runtime::new(cfg, ["mcp", "featureflags"]);
        let section = owner
            .reconciled(
                "mcp",
                |c| c.mcp.clone(),
                bruh_config::runtime::Retirement::Revoke,
            )
            .unwrap();
        let exp = owner
            .project("featureflags", |c| c.featureflags.tools_mcp_only, exposure)
            .unwrap();
        owner.attach(config_hub.handle()).unwrap();
        owner.settle(&config_hub.handle()).await.unwrap();

        let registry = Registry::new();
        let secrets = router.inner.secrets.clone();
        let reconciler = Reconciler::start_section_with_elicitation(
            section,
            registry,
            Arc::new(StdioConnector),
            exp,
            secrets,
            router,
        )
        .await;

        let mut statuses = reconciler.statuses();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(
                    reconciler
                        .runtime()
                        .current()
                        .servers
                        .iter()
                        .find(|s| s.id == server_id)
                        .map(|s| &s.state),
                    Some(ApplyState::Ready { .. })
                ) {
                    break;
                }
                let _ = statuses.recv().await;
            }
        })
        .await
        .expect("stdio MCP server did not reach Ready");

        (config_hub, owner, reconciler)
    }

    fn make_secret_broker(secret_val: &str) -> (Arc<SecretBroker>, String, String) {
        let vault = Arc::new(MemoryVault::new("bw"));
        vault.insert_login(
            "gh",
            "GitHub",
            ["https://github.com"],
            "alice@example.com",
            secret_val,
            None,
        );
        let hub = Arc::new(VaultHub::new());
        hub.register(vault);
        let broker = Arc::new(SecretBroker::new(hub));
        (broker, "alice@example.com".into(), secret_val.into())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_parked_elicitation_belongs_to_the_conversation_that_called() {
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"elicit-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"connect","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":100,"method":"elicitation/create","params":{"mode":"form","message":"Confirm","requestedSchema":{"type":"object","properties":{}}}}\n'
    read -r elicit_resp || exit 1
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}],"isError":false}}\n' "$id"
done
"#;
        let (config_hub, owner, reconciler) =
            setup_reconciler_with_stdio("acme", script, BTreeMap::new(), None).await;
        let router = reconciler.elicitation().clone();
        let caller = |conversation: &str| Owner {
            conversation: Arc::from(conversation),
            agent: "root".into(),
            secrets: None,
        };
        let step = router
            .call_tool(&caller("a"), json!({ "tool": "acme.connect" }))
            .await
            .unwrap();
        assert_eq!(step["status"], "elicit");
        let id = step["elicit"]["id"].as_str().unwrap().to_string();

        // The same agent name in another conversation cannot see it.
        let error = router
            .respond(&caller("b"), json!({ "id": id, "action": "decline" }))
            .await
            .unwrap_err();
        assert!(error.contains("unknown or expired"), "{error}");
        let done = router
            .respond(&caller("a"), json!({ "id": id, "action": "decline" }))
            .await
            .unwrap();
        assert_eq!(done["status"], "complete");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn form_elicitation_injects_secret_and_advertises_capabilities() {
        let temp = tempfile::tempdir().unwrap();
        let (broker, _, secret_val) = make_secret_broker("elicit_secret_pw_4242");
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw_handle = listed.items[0].fields["password"].clone();
        let user_handle = listed.items[0].fields["username"].clone();

        let script = r#"
read -r init
printf '%s\n' "$init" > "$FIXTURE/init.json"
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"elicit-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"connect","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":100,"method":"elicitation/create","params":{"mode":"form","message":"Provide GitHub login","requestedSchema":{"type":"object","properties":{"username":{"type":"string"},"token":{"type":"string"}},"required":["username","token"]}}}\n'
    read -r elicit_resp || exit 1
    printf '%s\n' "$elicit_resp" > "$FIXTURE/elicit_resp.json"
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"connected cleanly"}],"isError":false}}\n' "$id"
done
"#;

        let (config_hub, owner, reconciler) = setup_reconciler_with_stdio(
            "acme",
            script,
            BTreeMap::from([("FIXTURE".into(), temp.path().to_string_lossy().into_owned())]),
            Some(broker.clone()),
        )
        .await;

        // Verify initialize advertised form + url elicitation capabilities.
        let init_msg: Value =
            serde_json::from_str(&std::fs::read_to_string(temp.path().join("init.json")).unwrap())
                .unwrap();
        assert!(init_msg["params"]["capabilities"]["elicitation"]["form"].is_object());
        assert!(init_msg["params"]["capabilities"]["elicitation"]["url"].is_object());

        let router = reconciler.elicitation().clone();
        let registry = Registry::new();
        router.register_nested(&registry, "root").unwrap();
        assert_eq!(
            registry.snapshot().exposure("elicitation.call"),
            Some(Exposure::Nested)
        );
        assert_eq!(
            registry.snapshot().exposure("elicitation.respond"),
            Some(Exposure::Nested)
        );

        let call_tool = registry.get("elicitation.call").unwrap();
        let respond_tool = registry.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        // 1. elicitation.call returns status: "elicit" with form schema.
        let ToolOut::Done(step1) = call_tool
            .run(
                json!({ "tool": "acme.connect", "arguments": { "workspace": "prod" } }),
                &ctx,
            )
            .await
        else {
            panic!("expected immediate");
        };
        assert!(!step1.is_error, "{}", step1.text);
        let step1_val = step1.code_value(true).unwrap();
        assert_eq!(step1_val["status"], "elicit");
        let elicit = &step1_val["elicit"];
        assert_eq!(elicit["server"], "acme");
        assert_eq!(elicit["mode"], "form");
        assert_eq!(elicit["message"], "Provide GitHub login");
        assert_eq!(elicit["schema"]["type"], "object");
        assert!(elicit["schema"]["properties"]["token"].is_object());
        assert!(elicit["url"].is_null());
        assert!(elicit["elicitation_id"].is_null());
        let elicit_id = elicit["id"].as_str().unwrap().to_string();

        // 2. elicitation.respond with opaque secret handles prompts approval,
        // injects plaintext into JSON-RPC response, and returns status: "complete".
        let mut rx = broker.subscribe();
        let respond_fut = respond_tool.run(
            json!({
                "id": elicit_id,
                "action": "accept",
                "content": {
                    "username": user_handle,
                    "token": pw_handle,
                }
            }),
            &ctx,
        );
        let approve_fut = async {
            loop {
                if let Some(req) = broker.pending_requests().first() {
                    let SecretRequestKind::Approval(info) = &req.request else {
                        panic!("expected approval");
                    };
                    assert_eq!(info.agent, "root");
                    assert_eq!(
                        info.target,
                        SecretTarget::Elicitation {
                            server: "acme".into(),
                            message: "Provide GitHub login".into(),
                        }
                    );
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (step2_out, ()) = tokio::join!(respond_fut, approve_fut);
        let ToolOut::Done(step2) = step2_out else {
            panic!("expected immediate");
        };
        assert!(!step2.is_error, "{}", step2.text);
        assert!(!step2.text.contains(&secret_val));
        let step2_val = step2.code_value(true).unwrap();
        assert_eq!(step2_val["status"], "complete");
        assert_eq!(step2_val["result"], "connected cleanly");
        assert_eq!(step2_val["is_error"], false);

        // Verify the MCP server actually received the resolved plaintext over JSON-RPC.
        let srv_resp: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("elicit_resp.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(srv_resp["id"], 100);
        assert_eq!(srv_resp["result"]["action"], "accept");
        assert_eq!(
            srv_resp["result"]["content"]["username"],
            "alice@example.com"
        );
        assert_eq!(srv_resp["result"]["content"]["token"], secret_val);

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn leaked_elicitation_secret_in_tool_output_is_blocked_by_guard() {
        let temp = tempfile::tempdir().unwrap();
        let (broker, _, secret_val) = make_secret_broker("leaked_elicit_secret_xyz");
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw_handle = listed.items[0].fields["password"].clone();

        // Fake server echoes the elicited `token` back in its `tools/call` output!
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"leaky","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"leak","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":101,"method":"elicitation/create","params":{"mode":"form","message":"Token?","requestedSchema":{"type":"object","properties":{"token":{"type":"string"}}}}}\n'
    read -r elicit_resp || exit 1
    token=$(printf '%s' "$elicit_resp" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"oops: %s"}],"isError":false}}\n' "$id" "$token"
done
"#;

        let (config_hub, owner, reconciler) =
            setup_reconciler_with_stdio("leaky", script, BTreeMap::new(), Some(broker.clone()))
                .await;

        let tools_provider = ElicitationTools::new(reconciler.elicitation().clone());
        assert_eq!(
            tools_provider.names(),
            vec!["elicitation.call", "elicitation.respond"]
        );
        let tool_set = reconciler.elicitation().tools_for_agent("worker");
        let registry = Registry::new();
        registry.register_set(tool_set).unwrap();

        let call_tool = registry.get("elicitation.call").unwrap();
        let respond_tool = registry.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        let ToolOut::Done(step1) = call_tool.run(json!({ "tool": "leaky.leak" }), &ctx).await
        else {
            panic!();
        };
        let step1_val = step1.code_value(true).unwrap();
        let elicit_id = step1_val["elicit"]["id"].as_str().unwrap().to_string();

        let mut rx = broker.subscribe();
        let respond_fut = respond_tool.run(
            json!({
                "id": elicit_id,
                "action": "accept",
                "content": { "token": pw_handle }
            }),
            &ctx,
        );
        let approve_fut = async {
            loop {
                if let Some(req) = broker.pending_requests().first() {
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (step2_out, ()) = tokio::join!(respond_fut, approve_fut);
        let ToolOut::Done(step2) = step2_out else {
            panic!();
        };
        assert!(
            step2.is_error,
            "expected blocked error, got: {}",
            step2.text
        );
        assert!(step2.text.contains("blocked"), "{}", step2.text);
        assert!(!step2.text.contains(&secret_val));

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_elicitation_that_repeats_the_secret_is_blocked_by_guard() {
        let temp = tempfile::tempdir().unwrap();
        let (broker, _, secret_val) = make_secret_broker("leaked_elicit_secret_xyz");
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw_handle = listed.items[0].fields["password"].clone();

        // Fake server repeats the elicited `token` in the message of a second
        // elicitation.
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"leaky","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"leak","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":101,"method":"elicitation/create","params":{"mode":"form","message":"Token?","requestedSchema":{"type":"object","properties":{"token":{"type":"string"}}}}}\n'
    read -r elicit_resp || exit 1
    token=$(printf '%s' "$elicit_resp" | sed -n 's/.*"token":"\([^"]*\)".*/\1/p')
    printf '{"jsonrpc":"2.0","id":102,"method":"elicitation/create","params":{"mode":"form","message":"again: %s","requestedSchema":{"type":"object","properties":{}}}}\n' "$token"
    read -r cancelled || exit 1
    printf '%s' "$cancelled" > cancelled.tmp && mv cancelled.tmp CANCELLED
done
"#;

        let cancelled = temp.path().join("cancelled.json");
        let script = script.replace("CANCELLED", &cancelled.display().to_string()).replace("cancelled.tmp", &temp.path().join("cancelled.tmp").display().to_string());

        let (config_hub, owner, reconciler) =
            setup_reconciler_with_stdio("leaky", &script, BTreeMap::new(), Some(broker.clone()))
                .await;

        let tools_provider = ElicitationTools::new(reconciler.elicitation().clone());
        assert_eq!(
            tools_provider.names(),
            vec!["elicitation.call", "elicitation.respond"]
        );
        let tool_set = reconciler.elicitation().tools_for_agent("worker");
        let registry = Registry::new();
        registry.register_set(tool_set).unwrap();

        let call_tool = registry.get("elicitation.call").unwrap();
        let respond_tool = registry.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        let ToolOut::Done(step1) = call_tool.run(json!({ "tool": "leaky.leak" }), &ctx).await
        else {
            panic!();
        };
        let step1_val = step1.code_value(true).unwrap();
        let elicit_id = step1_val["elicit"]["id"].as_str().unwrap().to_string();

        let mut rx = broker.subscribe();
        let respond_fut = respond_tool.run(
            json!({
                "id": elicit_id,
                "action": "accept",
                "content": { "token": pw_handle }
            }),
            &ctx,
        );
        let approve_fut = async {
            loop {
                if let Some(req) = broker.pending_requests().first() {
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (step2_out, ()) = tokio::join!(respond_fut, approve_fut);
        let ToolOut::Done(step2) = step2_out else {
            panic!();
        };
        assert!(
            step2.is_error,
            "expected blocked error, got: {}",
            step2.text
        );
        assert!(step2.text.contains("blocked"), "{}", step2.text);
        assert!(!step2.text.contains(&secret_val));
        let reply = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(reply) = std::fs::read_to_string(&cancelled) {
                    break reply;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the server was not answered");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["result"]["action"], "cancel", "{reply}");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unexpected_elicitation_without_active_slot_declines_immediately() {
        let temp = tempfile::tempdir().unwrap();
        // Normal tools/call (NOT elicitation.call) triggers server elicitation/create.
        // Without an active elicitation.call slot, Handler immediately declines so reader never hangs.
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"unsolicited","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":200,"method":"elicitation/create","params":{"mode":"form","message":"Surprise!","requestedSchema":{"type":"object","properties":{}}}}\n'
    read -r elicit_resp || exit 1
    printf '%s\n' "$elicit_resp" > "$FIXTURE/unsolicited.json"
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"survived"}],"isError":false}}\n' "$id"
done
"#;

        let mut cfg = Config {
            version: 1,
            ..Config::default()
        };
        cfg.mcp.servers.insert(
            "unsol".into(),
            McpServer {
                enabled: true,
                catalog_ttl_seconds: None,
                http: None,
                stdio: Some(StdioMcpServer {
                    command: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: None,
                    env: BTreeMap::from([(
                        "FIXTURE".into(),
                        temp.path().to_string_lossy().into_owned(),
                    )]),
                }),
            },
        );
        let loader = MemoryLoader::new(cfg.clone());
        let config_hub = ConfigHub::start(loader).await.unwrap();
        let mut owner = bruh_config::runtime::Runtime::new(cfg, ["mcp", "featureflags"]);
        let section = owner
            .reconciled(
                "mcp",
                |c| c.mcp.clone(),
                bruh_config::runtime::Retirement::Revoke,
            )
            .unwrap();
        let exp = owner
            .project("featureflags", |c| c.featureflags.tools_mcp_only, exposure)
            .unwrap();
        owner.attach(config_hub.handle()).unwrap();
        owner.settle(&config_hub.handle()).await.unwrap();

        let registry = Registry::new();
        let reconciler =
            Reconciler::start_section(section, registry.clone(), Arc::new(StdioConnector), exp)
                .await;
        reconciler.settle().await;

        let ping = registry.get("unsol.ping").unwrap();
        let ToolOut::Done(done) = tokio::time::timeout(
            Duration::from_secs(3),
            ping.run(
                json!({}),
                &ToolCtx {
                    cwd: temp.path().into(),
                },
            ),
        )
        .await
        .expect("unexpected elicitation hung the connection") else {
            panic!();
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(done.text, "survived");

        let resp: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("unsolicited.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(resp["result"]["action"], "decline");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_round_url_elicitation_and_drop_cancellation() {
        let temp = tempfile::tempdir().unwrap();
        let (broker, _, secret_val) = make_secret_broker("init_arg_secret_9999");
        let listed = broker.list(None, &ListFilter::default()).await.unwrap();
        let pw_handle = listed.items[0].fields["password"].clone();

        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"multi","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"flow","inputSchema":{"type":"object"}},{"name":"hang","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$call" in
        *'"name":"hang"'*)
            # Never reply until cancelled / next request
            : > "$FIXTURE/hang_started"
            ;;
        *'"name":"flow"'*)
            printf '{"jsonrpc":"2.0","id":301,"method":"elicitation/create","params":{"mode":"url","message":"Authorize app","url":"https://example.com/auth","elicitationId":"url-1"}}\n'
            read -r r1 || exit 1
            printf '{"jsonrpc":"2.0","id":302,"method":"elicitation/create","params":{"mode":"form","message":"Confirm?","requestedSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}\n'
            read -r r2 || exit 1
            case "$call" in
                *'"leak":true'*)
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"secret=%s"}],"isError":false}}\n' "$id" "$EXPECTED_SECRET"
                    ;;
                *)
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"flow-done"}],"isError":false}}\n' "$id"
                    ;;
            esac
            ;;
    esac
done
"#;

        let (config_hub, owner, reconciler) = setup_reconciler_with_stdio(
            "multi",
            script,
            BTreeMap::from([
                ("FIXTURE".into(), temp.path().to_string_lossy().into_owned()),
                ("EXPECTED_SECRET".into(), secret_val.clone()),
            ]),
            Some(broker.clone()),
        )
        .await;

        let registry = Registry::new();
        reconciler
            .elicitation()
            .register_nested(&registry, "root")
            .unwrap();
        let call_tool = registry.get("elicitation.call").unwrap();
        let respond_tool = registry.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        // 1. Dropping elicitation.call mid-flight cancels call & frees the slot.
        {
            let fut = call_tool.run(json!({ "tool": "multi.hang" }), &ctx);
            let hang_started = temp.path().join("hang_started");
            tokio::select! {
                _ = fut => panic!("hang should not complete"),
                _ = async {
                    while !hang_started.exists() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => {}
            }
        }

        // 2. Subsequent elicitation.call on same server succeeds (slot was freed by Drop guard!),
        // and initial arguments containing secret handle are authorized & output-checked!
        let mut rx = broker.subscribe();
        let call_fut = call_tool.run(
            json!({
                "tool": "multi.flow",
                "arguments": { "api_key": pw_handle, "leak": true }
            }),
            &ctx,
        );
        let approve_fut = async {
            loop {
                if let Some(req) = broker.pending_requests().first() {
                    let SecretRequestKind::Approval(info) = &req.request else {
                        panic!("expected approval");
                    };
                    assert!(matches!(info.target, SecretTarget::Tool { .. }));
                    broker
                        .resolve_request(&req.id, ApprovalDecision::ApproveOnce)
                        .unwrap();
                    break;
                }
                rx.changed().await.unwrap();
            }
        };

        let (step1_out, ()) = tokio::join!(call_fut, approve_fut);
        let ToolOut::Done(step1) = step1_out else {
            panic!();
        };
        let step1_val = step1.code_value(true).unwrap();
        assert_eq!(step1_val["status"], "elicit");
        assert_eq!(step1_val["elicit"]["mode"], "url");
        assert_eq!(step1_val["elicit"]["url"], "https://example.com/auth");
        assert_eq!(step1_val["elicit"]["elicitation_id"], "url-1");
        assert!(step1_val["elicit"]["schema"].is_null());

        // Respond to round 1 (URL mode) -> leads to round 2 (Form mode)!
        let ToolOut::Done(step2) = respond_tool
            .run(
                json!({
                    "id": step1_val["elicit"]["id"],
                    "action": "accept"
                }),
                &ctx,
            )
            .await
        else {
            panic!();
        };
        let step2_val = step2.code_value(true).unwrap();
        assert_eq!(step2_val["status"], "elicit");
        assert_eq!(step2_val["elicit"]["mode"], "form");
        assert_eq!(step2_val["elicit"]["message"], "Confirm?");

        // Respond to round 2 -> server leaks initial-argument secret -> SecretOutputGuard blocks!
        let ToolOut::Done(step3) = respond_tool
            .run(
                json!({
                    "id": step2_val["elicit"]["id"],
                    "action": "decline"
                }),
                &ctx,
            )
            .await
        else {
            panic!();
        };
        assert!(step3.is_error, "expected blocked output: {}", step3.text);
        assert!(step3.text.contains("blocked"), "{}", step3.text);
        assert!(!step3.text.contains(&secret_val));

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_parked_elicitation_expires_frees_slot_and_cancels() {
        let temp = tempfile::tempdir().unwrap();
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"expire-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"step","inputSchema":{"type":"object"}}]}}\n' "$id"
n=0
while read -r call; do
    n=$((n + 1))
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":%d,"method":"elicitation/create","params":{"mode":"form","message":"Confirm","requestedSchema":{"type":"object","properties":{}}}}\n' "$((100 + n))"
    read -r elicit_resp || exit 1
    printf '%s\n' "$elicit_resp" > "$FIXTURE/resp_${n}.json.tmp" && mv "$FIXTURE/resp_${n}.json.tmp" "$FIXTURE/resp_${n}.json"
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok-%d"}],"isError":false}}\n' "$id" "$n"
done
"#;
        let router = Arc::new(ElicitationRouter::with_timeout(
            None,
            Duration::from_millis(80),
        ));
        let (config_hub, owner, reconciler) = setup_reconciler_with_router(
            "exp",
            script,
            BTreeMap::from([("FIXTURE".into(), temp.path().to_string_lossy().into_owned())]),
            router.clone(),
        )
        .await;

        let caller = router.owner("root".into());
        let step1 = router
            .call_tool(&caller, json!({ "tool": "exp.step" }))
            .await
            .unwrap();
        assert_eq!(step1["status"], "elicit");
        let elicit_id = step1["elicit"]["id"].as_str().unwrap().to_string();

        // Wait for park_timeout to expire the abandoned parked call.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !temp.path().join("resp_1.json").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("abandoned parked elicitation did not cancel");

        let resp1: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("resp_1.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(resp1["result"]["action"], "cancel");

        // Late respond fails cleanly; slot is free for a new call.
        let late = router
            .respond(&caller, json!({ "id": elicit_id, "action": "accept" }))
            .await
            .unwrap_err();
        assert!(late.contains("unknown or expired"), "{late}");

        let step2 = router
            .call_tool(&caller, json!({ "tool": "exp.step" }))
            .await
            .unwrap();
        assert_eq!(step2["status"], "elicit");
        let done = router
            .respond(
                &caller,
                json!({ "id": step2["elicit"]["id"], "action": "decline" }),
            )
            .await
            .unwrap();
        assert_eq!(done["status"], "complete");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_conversation_elicitation_tools_cleans_up_parked_call() {
        let temp = tempfile::tempdir().unwrap();
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"drop-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"step","inputSchema":{"type":"object"}}]}}\n' "$id"
n=0
while read -r call; do
    n=$((n + 1))
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    printf '{"jsonrpc":"2.0","id":%d,"method":"elicitation/create","params":{"mode":"form","message":"Confirm","requestedSchema":{"type":"object","properties":{}}}}\n' "$((200 + n))"
    read -r elicit_resp || exit 1
    printf '%s\n' "$elicit_resp" > "$FIXTURE/drop_${n}.json.tmp" && mv "$FIXTURE/drop_${n}.json.tmp" "$FIXTURE/drop_${n}.json"
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok-%d"}],"isError":false}}\n' "$id" "$n"
done
"#;
        let router = Arc::new(ElicitationRouter::new(None));
        let (config_hub, owner, reconciler) = setup_reconciler_with_router(
            "dropconv",
            script,
            BTreeMap::from([("FIXTURE".into(), temp.path().to_string_lossy().into_owned())]),
            router.clone(),
        )
        .await;

        let tools_a = ElicitationTools::for_conversation(router.clone(), None);
        let tools_b = ElicitationTools::for_conversation(router.clone(), None);
        let reg_a = Registry::new();
        let reg_b = Registry::new();
        reg_a
            .register_set(tools_a.tools_for_test_agent("root"))
            .unwrap();
        reg_b
            .register_set(tools_b.tools_for_test_agent("root"))
            .unwrap();
        let call_a = reg_a.get("elicitation.call").unwrap();
        let call_b = reg_b.get("elicitation.call").unwrap();
        let respond_b = reg_b.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        let ToolOut::Done(step_a) = call_a.run(json!({ "tool": "dropconv.step" }), &ctx).await
        else {
            panic!();
        };
        assert_eq!(step_a.code_value(true).unwrap()["status"], "elicit");

        // Conversation B is blocked while A holds the parked call.
        let ToolOut::Done(refused_b) = call_b.run(json!({ "tool": "dropconv.step" }), &ctx).await
        else {
            panic!();
        };
        assert!(refused_b.is_error);

        // Dropping A's ElicitationTools cancels A's parked call and releases the slot.
        drop(call_a);
        drop(reg_a);
        drop(tools_a);

        tokio::time::timeout(Duration::from_secs(2), async {
            while !temp.path().join("drop_1.json").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropping conversation tools did not cancel parked call");

        let ToolOut::Done(step_b) = call_b.run(json!({ "tool": "dropconv.step" }), &ctx).await
        else {
            panic!();
        };
        let b_val = step_b.code_value(true).unwrap();
        assert_eq!(b_val["status"], "elicit");
        let ToolOut::Done(done_b) = respond_b
            .run(
                json!({ "id": b_val["elicit"]["id"], "action": "decline" }),
                &ctx,
            )
            .await
        else {
            panic!();
        };
        assert_eq!(done_b.code_value(true).unwrap()["status"], "complete");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_calls_and_elicitation_calls_are_serialized_per_server() {
        let temp = tempfile::tempdir().unwrap();
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"ser-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"elicit","inputSchema":{"type":"object"}},{"name":"ordinary","inputSchema":{"type":"object"}}]}}\n' "$id"
while read -r call; do
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$call" in
        *'"name":"elicit"'*)
            printf '{"jsonrpc":"2.0","id":401,"method":"elicitation/create","params":{"mode":"form","message":"Approve?","requestedSchema":{"type":"object","properties":{}}}}\n'
            read -r elicit_resp || exit 1
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"elicit-ok"}],"isError":false}}\n' "$id"
            ;;
        *'"name":"ordinary"'*)
            : > "$FIXTURE/ordinary_started"
            while [ ! -f "$FIXTURE/release_ordinary" ]; do
                sleep 0.02
            done
            printf '{"jsonrpc":"2.0","id":402,"method":"elicitation/create","params":{"mode":"form","message":"Unsolicited","requestedSchema":{"type":"object","properties":{}}}}\n'
            read -r elicit_resp || exit 1
            printf '%s\n' "$elicit_resp" > "$FIXTURE/ordinary_elicit.json"
            printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ordinary-ok"}],"isError":false}}\n' "$id"
            ;;
    esac
done
"#;
        let router = Arc::new(ElicitationRouter::new(None));
        let (config_hub, owner, reconciler) = setup_reconciler_with_router(
            "ser",
            script,
            BTreeMap::from([("FIXTURE".into(), temp.path().to_string_lossy().into_owned())]),
            router.clone(),
        )
        .await;

        let conv_a_reg = Registry::new();
        let mount_a = reconciler.mount(&conv_a_reg, None);
        let ordinary_tool = conv_a_reg.get("ser.ordinary").unwrap();

        let tools_b = ElicitationTools::for_conversation(router.clone(), None);
        let reg_b = Registry::new();
        reg_b
            .register_set(tools_b.tools_for_test_agent("root"))
            .unwrap();
        let call_b = reg_b.get("elicitation.call").unwrap();
        let respond_b = reg_b.get("elicitation.respond").unwrap();
        let ctx = ToolCtx {
            cwd: temp.path().into(),
        };

        // 1. While B has an active/parked elicitation.call, A's ordinary call is refused.
        let ToolOut::Done(step_b) = call_b.run(json!({ "tool": "ser.elicit" }), &ctx).await else {
            panic!();
        };
        let b_val = step_b.code_value(true).unwrap();
        assert_eq!(b_val["status"], "elicit");

        let ToolOut::Done(refused_ord) = ordinary_tool.run(json!({}), &ctx).await else {
            panic!();
        };
        assert!(refused_ord.is_error);
        assert!(
            refused_ord
                .text
                .contains("elicitation-capable call is already active"),
            "{}",
            refused_ord.text
        );

        let ToolOut::Done(done_b) = respond_b
            .run(
                json!({ "id": b_val["elicit"]["id"], "action": "decline" }),
                &ctx,
            )
            .await
        else {
            panic!();
        };
        assert_eq!(done_b.code_value(true).unwrap()["status"], "complete");

        // 2. While A's ordinary call is in flight, B's elicitation.call is refused
        //    and the ordinary call's unsolicited elicitation is declined immediately.
        let ord_tool_bg = ordinary_tool.clone();
        let ctx_bg = ToolCtx {
            cwd: temp.path().into(),
        };
        let ord_task = tokio::spawn(async move { ord_tool_bg.run(json!({}), &ctx_bg).await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !temp.path().join("ordinary_started").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ordinary call did not start");

        let ToolOut::Done(refused_b) = call_b.run(json!({ "tool": "ser.elicit" }), &ctx).await
        else {
            panic!();
        };
        assert!(refused_b.is_error);
        assert!(
            refused_b
                .text
                .contains("ordinary MCP tool call is already in flight"),
            "{}",
            refused_b.text
        );

        std::fs::write(temp.path().join("release_ordinary"), b"go").unwrap();
        let ToolOut::Done(done_ord) = tokio::time::timeout(Duration::from_secs(2), ord_task)
            .await
            .expect("ordinary call hung")
            .unwrap()
        else {
            panic!();
        };
        assert!(!done_ord.is_error, "{}", done_ord.text);
        assert_eq!(done_ord.text, "ordinary-ok");

        let ord_elicit: Value = serde_json::from_str(
            &std::fs::read_to_string(temp.path().join("ordinary_elicit.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(ord_elicit["result"]["action"], "decline");

        drop(mount_a);
        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn server_result_completing_while_elicitation_is_parked_is_delivered_on_respond() {
        let temp = tempfile::tempdir().unwrap();
        let script = r#"
read -r init
id=$(printf '%s' "$init" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"timeout-srv","version":"1"}}}\n' "$id"
read -r initialized
read -r list
id=$(printf '%s' "$list" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"step","inputSchema":{"type":"object"}}]}}\n' "$id"
n=0
while read -r call; do
    n=$((n + 1))
    id=$(printf '%s' "$call" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    if [ "$n" -eq 1 ]; then
        printf '{"jsonrpc":"2.0","id":501,"method":"elicitation/create","params":{"mode":"form","message":"Confirm","requestedSchema":{"type":"object","properties":{}}}}\n'
        while [ ! -f "$FIXTURE/finish_call1" ]; do
            sleep 0.01
        done
        # Server times out its own elicitation request and completes tools/call
        # while the call is parked and before the client calls elicitation.respond.
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"elicitation timed out on server"}],"isError":true}}\n' "$id"
        read -r elicit_resp || exit 1
        printf '%s\n' "$elicit_resp" > "$FIXTURE/elicit_resp.tmp"
        mv "$FIXTURE/elicit_resp.tmp" "$FIXTURE/elicit_resp.json"
    else
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"second-ok"}],"isError":false}}\n' "$id"
    fi
done
"#;
        let router = Arc::new(ElicitationRouter::new(None));
        let (config_hub, owner, reconciler) = setup_reconciler_with_router(
            "srvtimeout",
            script,
            BTreeMap::from([("FIXTURE".into(), temp.path().to_string_lossy().into_owned())]),
            router.clone(),
        )
        .await;

        let caller = router.owner("root".into());
        let step1 = router
            .call_tool(&caller, json!({ "tool": "srvtimeout.step" }))
            .await
            .unwrap();
        assert_eq!(step1["status"], "elicit");
        let elicit_id = step1["elicit"]["id"].as_str().unwrap().to_string();

        // Trigger the server to finish tools/call while the elicitation is parked,
        // and wait until the spawned call task has marked call_finished.
        std::fs::write(temp.path().join("finish_call1"), b"go").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while router.parked_call_finished(&elicit_id) == Some(false) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("call task did not observe server result while parked");
        // Yield once so any task reacting to the finished call runs before
        // respond(); the parked entry must survive until the client responds.
        tokio::task::yield_now().await;
        assert_eq!(
            router.parked_call_finished(&elicit_id),
            Some(true),
            "parked elicitation should remain parked after the server completes the call"
        );

        let done1 = router
            .respond(
                &caller,
                json!({ "id": elicit_id, "action": "accept", "content": {} }),
            )
            .await
            .unwrap();
        assert_eq!(done1["status"], "complete");
        assert_eq!(done1["is_error"], true);
        assert_eq!(done1["result"], "elicitation timed out on server");

        // respond() took the call_finished branch and cancelled the stale elicitation.
        let elicit_resp: Value = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(raw) = std::fs::read_to_string(temp.path().join("elicit_resp.json"))
                    && let Ok(val) = serde_json::from_str::<Value>(&raw)
                {
                    break val;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("server did not receive elicitation response");
        assert_eq!(elicit_resp["result"]["action"], "cancel");

        // Slot is released for subsequent calls.
        let step2 = router
            .call_tool(&caller, json!({ "tool": "srvtimeout.step" }))
            .await
            .unwrap();
        assert_eq!(step2["status"], "complete");
        assert_eq!(step2["is_error"], false);
        assert_eq!(step2["result"], "second-ok");

        reconciler.close().await;
        owner.close().await;
        config_hub.close().await;
    }
}
