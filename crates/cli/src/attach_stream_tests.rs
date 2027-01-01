//! Regression tests at the generated-service/Unix-transport/attached-pump seam.

use super::*;
use async_trait::async_trait;
use bruh_core::provider::Provider;
use bruh_core::session::{Loaded, Meta, SessionWriter};
use bruh_core::session_store::{SessionInfo, SessionPage, SessionQuery, SessionStore};

#[path = "attach_switch_tests.rs"]
mod switch_tests;
use bruh_core::event::Event;
use bruh_core::item::Usage;
use bruh_proto::service::{BruhService, BruhServiceExt as _};
use buffa::Message as _;
use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use futures_util::StreamExt as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::{Semaphore, oneshot};

const DEADLINE: Duration = Duration::from_secs(60);
type WatchTx = mpsc::UnboundedSender<Result<pb::WatchResponse, ConnectError>>;
type WatchRx = mpsc::UnboundedReceiver<Result<pb::WatchResponse, ConnectError>>;
type Histories = HashMap<(String, u64), Vec<pb::Entry>>;

#[track_caller]
fn bounded<T>(
    future: impl std::future::Future<Output = T>,
) -> impl std::future::Future<Output = T> {
    let at = std::panic::Location::caller();
    async move {
        tokio::time::timeout(DEADLINE, future)
            .await
            .unwrap_or_else(|_| panic!("seam test made no progress at {at}"))
    }
}

/// All ordering comes from the service stream, not calls to Link::apply.
#[derive(Default)]
struct Controlled {
    watches: Mutex<VecDeque<WatchRx>>,
    histories: Histories,
    requests: Mutex<Vec<pb::GetTranscriptRequest>>,
    pages: Mutex<VecDeque<pb::GetTranscriptResponse>>,
    published: Option<mpsc::UnboundedSender<usize>>,
    stops: Mutex<Vec<pb::StopRequest>>,
    stop_completed: Option<mpsc::UnboundedSender<pb::StopRequest>>,
    forward: Option<BruhServiceClient<Transport>>,
    invalidated: Mutex<Option<(String, u64)>>,
    watch_requests: Mutex<Vec<pb::WatchRequest>>,
    creates: Mutex<VecDeque<Result<pb::CreateConversationResponse, ConnectError>>>,
    create_requests: Mutex<Vec<pb::CreateConversationRequest>>,
    fork_entered: Option<mpsc::UnboundedSender<pb::ForkConversationRequest>>,
    fork_gate: Option<Arc<Semaphore>>,
    action_requests: Mutex<Vec<pb::RunActionRequest>>,
    sends: Mutex<Vec<pb::SendRequest>>,
    deletes: Mutex<Vec<pb::DeleteAgentRequest>>,
    resolve_secret_requests: Mutex<Vec<pb::ResolveSecretRequestRequest>>,
    unlock_vault_requests: Mutex<Vec<pb::UnlockVaultRequest>>,
    lock_vault_requests: Mutex<Vec<pb::LockVaultRequest>>,
    sync_vault_requests: Mutex<Vec<pb::SyncVaultRequest>>,
    revoke_secret_lease_requests: Mutex<Vec<pb::RevokeSecretLeaseRequest>>,
    mcp_requests: Mutex<Vec<pb::RunMcpActionRequest>>,
    browser_controls: Mutex<Vec<pb::ControlBrowserRequest>>,
    browser_inputs: Mutex<Vec<pb::BrowserInputRequest>>,
    page_gate: Option<Arc<Semaphore>>,
    page_entered: Option<mpsc::UnboundedSender<()>>,
}

impl Controlled {
    fn watch_channel(&self) -> WatchTx {
        let (tx, rx) = mpsc::unbounded_channel();
        self.watches.lock().unwrap().push_back(rx);
        tx
    }
}

// The generated trait deliberately has no defaults. Unexpected RPCs fail rather
// than accidentally starting/stopping work or hiding an adapter call.
macro_rules! unsupported {
    ($($method:ident($request:ident) -> $response:ident),* $(,)?) => {$(
        async fn $method(
            &self,
            _: RequestContext,
            _: ServiceRequest<'_, pb::$request>,
        ) -> ServiceResult<pb::$response> {
            Err(ConnectError::unimplemented(stringify!($method)))
        }
    )*};
}

#[allow(refining_impl_trait)]
impl BruhService for Controlled {
    async fn dictate(
        &self,
        _: connectrpc::RequestContext,
        _: connectrpc::InboundStream<pb::DictateRequest>,
    ) -> connectrpc::ServiceResult<connectrpc::ServiceStream<pb::DictateResponse>> {
        Err(connectrpc::ConnectError::unimplemented("not in this fake"))
    }

    async fn watch_conversations(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchConversationsRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchConversationsResponse>> {
        Err(ConnectError::unimplemented("watch_conversations"))
    }

    async fn prepare_provider_setup(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::PrepareProviderSetupRequest>,
    ) -> ServiceResult<ServiceStream<pb::PrepareProviderSetupResponse>> {
        Err(ConnectError::unimplemented("prepare_provider_setup"))
    }

    async fn start_provider_login(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::StartProviderLoginRequest>,
    ) -> ServiceResult<ServiceStream<pb::StartProviderLoginResponse>> {
        Err(ConnectError::unimplemented("start_provider_login"))
    }

    async fn watch_host(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchHostRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchHostResponse>> {
        Err(ConnectError::unimplemented("watch_host"))
    }

    async fn watch_task_output(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::WatchTaskOutputRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchTaskOutputResponse>> {
        Err(ConnectError::unimplemented("watch_task_output"))
    }

    unsupported! {
        get_account(GetAccountRequest) -> GetAccountResponse,
        report_panel_view(ReportPanelViewRequest) -> ReportPanelViewResponse,
        list_execution_calls(ListExecutionCallsRequest) -> ListExecutionCallsResponse,
        list_providers(ListProvidersRequest) -> ListProvidersResponse,
        submit_provider_login(SubmitProviderLoginRequest) -> SubmitProviderLoginResponse,
        get_provider_setup(GetProviderSetupRequest) -> GetProviderSetupResponse,
        save_provider_setup(SaveProviderSetupRequest) -> SaveProviderSetupResponse,
        get_model_info(GetModelInfoRequest) -> GetModelInfoResponse,
        get_provider_quota(GetProviderQuotaRequest) -> GetProviderQuotaResponse,
        list_conversations(ListConversationsRequest) -> ListConversationsResponse,
        rename_conversation(RenameConversationRequest) -> RenameConversationResponse,
        configure(ConfigureRequest) -> ConfigureResponse,
        compact(CompactRequest) -> CompactResponse,
        open_browser(OpenBrowserRequest) -> OpenBrowserResponse,
        start_browser_stream(StartBrowserStreamRequest) -> StartBrowserStreamResponse,
        answer_browser_stream(AnswerBrowserStreamRequest) -> AnswerBrowserStreamResponse,
        switch_browser_stream(SwitchBrowserStreamRequest) -> SwitchBrowserStreamResponse,
        stop_browser_stream(StopBrowserStreamRequest) -> StopBrowserStreamResponse,
        get_browser_frame(GetBrowserFrameRequest) -> GetBrowserFrameResponse,
        send_session_message(SendSessionMessageRequest) -> SendSessionMessageResponse,
        wait_session_message(WaitSessionMessageRequest) -> WaitSessionMessageResponse,
        validate_session_message_source(ValidateSessionMessageSourceRequest) -> ValidateSessionMessageSourceResponse,
        authorize_session_message(AuthorizeSessionMessageRequest) -> AuthorizeSessionMessageResponse,
        save_mcp_server(SaveMcpServerRequest) -> SaveMcpServerResponse,
        remove_mcp_server(RemoveMcpServerRequest) -> RemoveMcpServerResponse,
        save_mcp_settings(SaveMcpSettingsRequest) -> SaveMcpSettingsResponse,
    }

    async fn control_browser(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ControlBrowserRequest>,
    ) -> ServiceResult<pb::ControlBrowserResponse> {
        self.browser_controls
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::ControlBrowserResponse::default())
    }

    async fn browser_input(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::BrowserInputRequest>,
    ) -> ServiceResult<pb::BrowserInputResponse> {
        self.browser_inputs
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::BrowserInputResponse::default())
    }

    async fn resolve_secret_request(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ResolveSecretRequestRequest>,
    ) -> ServiceResult<pb::ResolveSecretRequestResponse> {
        self.resolve_secret_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::ResolveSecretRequestResponse::default())
    }

    async fn unlock_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::UnlockVaultRequest>,
    ) -> ServiceResult<pb::UnlockVaultResponse> {
        self.unlock_vault_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::UnlockVaultResponse::default())
    }

    async fn lock_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::LockVaultRequest>,
    ) -> ServiceResult<pb::LockVaultResponse> {
        self.lock_vault_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::LockVaultResponse::default())
    }

    async fn sync_vault(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SyncVaultRequest>,
    ) -> ServiceResult<pb::SyncVaultResponse> {
        self.sync_vault_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::SyncVaultResponse::default())
    }

    async fn revoke_secret_lease(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RevokeSecretLeaseRequest>,
    ) -> ServiceResult<pb::RevokeSecretLeaseResponse> {
        self.revoke_secret_lease_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::RevokeSecretLeaseResponse::default())
    }

    async fn run_mcp_action(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunMcpActionRequest>,
    ) -> ServiceResult<pb::RunMcpActionResponse> {
        self.mcp_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::RunMcpActionResponse::default())
    }

    async fn create_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateConversationRequest>,
    ) -> ServiceResult<pb::CreateConversationResponse> {
        let request = request.to_owned_message();
        self.create_requests.lock().unwrap().push(request.clone());
        if let Some(client) = &self.forward {
            return Response::ok(client.create_conversation(request).await?.into_owned());
        }
        match self
            .creates
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected CreateConversation")
        {
            Ok(response) => Response::ok(response),
            Err(error) => Err(error),
        }
    }

    async fn run_action(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunActionRequest>,
    ) -> ServiceResult<pb::RunActionResponse> {
        self.action_requests
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::RunActionResponse {
            action_id: Some(17),
            ..Default::default()
        })
    }

    async fn send(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SendRequest>,
    ) -> ServiceResult<pb::SendResponse> {
        self.sends.lock().unwrap().push(request.to_owned_message());
        Response::ok(pb::SendResponse::default())
    }

    async fn delete_agent(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::DeleteAgentRequest>,
    ) -> ServiceResult<pb::DeleteAgentResponse> {
        self.deletes
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::DeleteAgentResponse::default())
    }
    async fn force_switch(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ForceSwitchRequest>,
    ) -> ServiceResult<pb::ForceSwitchResponse> {
        Response::ok(pb::ForceSwitchResponse::default())
    }
    async fn fork_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::ForkConversationRequest>,
    ) -> ServiceResult<pb::ForkConversationResponse> {
        if let Some(entered) = &self.fork_entered {
            let _ = entered.send(request.to_owned_message());
        }
        if let Some(gate) = &self.fork_gate {
            gate.acquire().await.unwrap().forget();
        }
        Response::ok(pb::ForkConversationResponse {
            id: "fork-b".into(),
            ..Default::default()
        })
    }

    async fn switch_session(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::SwitchSessionRequest>,
    ) -> ServiceResult<pb::SwitchSessionResponse> {
        Err(ConnectError::unimplemented("switch_session\nnot available"))
    }
    async fn list_browser_profiles(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ListBrowserProfilesRequest>,
    ) -> ServiceResult<pb::ListBrowserProfilesResponse> {
        Err(ConnectError::unimplemented("list_browser_profiles"))
    }
    async fn set_browser_profile(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::SetBrowserProfileRequest>,
    ) -> ServiceResult<pb::SetBrowserProfileResponse> {
        Err(ConnectError::unimplemented("set_browser_profile"))
    }

    async fn watch(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::WatchRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchResponse>> {
        let request = request.to_owned_message();
        self.watch_requests.lock().unwrap().push(request.clone());
        if let Some(client) = &self.forward {
            let stream = client.watch(request).await?;
            return Response::stream_ok(
                futures_util::stream::unfold(stream, |mut stream| async move {
                    match stream.message().await {
                        Ok(Some(message)) => Some((Ok(message.to_owned_message()), stream)),
                        Ok(None) => None,
                        Err(error) => Some((Err(error), stream)),
                    }
                })
                .boxed(),
            );
        }
        let rx = self.watches.lock().unwrap().pop_front().unwrap();
        let published = self.published.clone();
        Response::stream_ok(
            futures_util::stream::unfold(
                (rx, 0, published),
                |(mut rx, index, published)| async move {
                    let message = rx.recv().await?;
                    if let Some(published) = &published {
                        let _ = published.send(index);
                    }
                    Some((message, (rx, index + 1, published)))
                },
            )
            .boxed(),
        )
    }

    async fn get_transcript(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::GetTranscriptRequest>,
    ) -> ServiceResult<pb::GetTranscriptResponse> {
        let request = request.to_owned_message();
        self.requests.lock().unwrap().push(request.clone());
        if let Some(entered) = &self.page_entered {
            let _ = entered.send(());
        }
        if let Some(gate) = &self.page_gate {
            gate.acquire().await.unwrap().forget();
        }
        {
            let mut invalidated = self.invalidated.lock().unwrap();
            if invalidated.as_ref() == Some(&(request.agent.clone(), request.epoch)) {
                invalidated.take();
                return Err(ConnectError::failed_precondition(
                    "This transcript has changed; reload it.",
                ));
            }
        }
        if let Some(client) = &self.forward {
            return Response::ok(client.get_transcript(request).await?.into_owned());
        }
        if let Some(page) = self.pages.lock().unwrap().pop_front() {
            return Response::ok(page);
        }
        assert_eq!(request.conversation_id, "conversation");
        let history = self
            .histories
            .get(&(request.agent.clone(), request.epoch))
            .expect("adapter sent the wrong agent or transcript epoch");
        let before = request.before as usize;
        let start = before.saturating_sub(3);
        Response::ok(pb::GetTranscriptResponse {
            start: start as u64,
            entries: history[start..before].to_vec(),
            ..Default::default()
        })
    }

    async fn stop(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StopRequest>,
    ) -> ServiceResult<pb::StopResponse> {
        let request = request.to_owned_message();
        if let Some(client) = &self.forward {
            client.stop(request.clone()).await?;
        }
        self.stops.lock().unwrap().push(request.clone());
        if let Some(completed) = &self.stop_completed {
            let _ = completed.send(request);
        }
        Response::ok(pb::StopResponse::default())
    }
}

struct SocketFixture {
    _dir: tempfile::TempDir,
    client: BruhServiceClient<Transport>,
    job: tokio::task::JoinHandle<Result<()>>,
}

impl Drop for SocketFixture {
    fn drop(&mut self) {
        // Drop also aborts serve_unix's owned connection JoinSet. No detached
        // listener, server, or long grace-period timer survives a failed test.
        self.job.abort();
    }
}

fn controlled(service: Arc<Controlled>) -> SocketFixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run/daemon.sock");
    let listener = bruh_web::socket::bind(&path).unwrap();
    let service = connectrpc::ConnectRpcService::new(service.register(connectrpc::Router::new()));
    let job = tokio::spawn(bruh_web::socket::serve_unix(
        listener,
        service,
        std::future::pending(),
    ));
    SocketFixture {
        client: Channel::unix(path).client(),
        _dir: dir,
        job,
    }
}

fn make_link(
    client: BruhServiceClient<Transport>,
    id: &str,
) -> (
    Arc<Link>,
    Root,
    Elsewhere,
    mpsc::UnboundedReceiver<bruh_tui::link::Recovery>,
) {
    let (root, elsewhere) = Root::elsewhere();
    let (recoveries, rx) = mpsc::unbounded_channel();
    let link = Arc::new(Link::new(
        client,
        id.into(),
        State::default(),
        elsewhere.news.clone(),
        recoveries,
    ));
    (link, root, elsewhere, rx)
}

async fn open(client: &BruhServiceClient<Transport>, id: &str) -> WatchStream {
    bounded(client.watch(pb::WatchRequest {
        conversation_id: id.into(),
        ..Default::default()
    }))
    .await
    .unwrap()
}

async fn next_snapshot(stream: &mut WatchStream) -> pb::Snapshot {
    bounded(async {
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            if let Some(Update::Snapshot(snapshot)) = message.update {
                return *snapshot;
            }
        }
    })
    .await
}

fn message(text: impl Into<String>) -> pb::Entry {
    pb::Entry {
        kind: Some(EntryKind::Message(Box::new(pb::Message {
            role: pb::message::Role::ROLE_ASSISTANT.into(),
            text: text.into(),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

fn agent(name: &str, epoch: u64, history: &[pb::Entry], start: usize) -> pb::Agent {
    pb::Agent {
        status: pb::AgentStatus {
            name: name.into(),
            ..Default::default()
        }
        .into(),
        transcript_epoch: epoch,
        transcript_start: start as u64,
        transcript: history[start..].to_vec(),
        ..Default::default()
    }
}

fn snapshot_message(snapshot: pb::Snapshot) -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Snapshot(Box::new(snapshot))),
        ..Default::default()
    }
}

fn change_message(name: &str, change: Change) -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Agent(Box::new(pb::AgentUpdate {
            agent: name.into(),
            change: Some(change),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

fn marker() -> pb::WatchResponse {
    change_message(
        bruh_agents::ROOT,
        Change::Notice(Box::new(pb::Notice {
            text: "after all preceding updates".into(),
            ..Default::default()
        })),
    )
}

fn ended() -> pb::WatchResponse {
    change_message(bruh_agents::ROOT, Change::TurnEnded(Box::default()))
}

fn running_snapshot() -> pb::Snapshot {
    pb::Snapshot {
        running_turn: Some(42),
        agents: vec![agent(bruh_agents::ROOT, 9, &[], 0)],
        ..Default::default()
    }
}

/// The ordered root notice [`marker`] sends.
fn is_marker(news: &News) -> bool {
    matches!(news, News::Root(Change::Notice(notice)) if notice.text == "after all preceding updates")
}

/// The turn ended because it was stopped: the terminal shows what it interrupted.
fn stopped(ended: &pb::TurnEnded) -> bool {
    ended.reason.as_known() == Some(pb::turn_ended::Reason::REASON_STOPPED)
}

/// A step's timing as the host measured it: nanoseconds where it sends them.
fn timing(usage: &pb::StepUsage) -> (Duration, Option<Duration>) {
    (
        usage.elapsed_ns.map_or_else(
            || Duration::from_millis(usage.elapsed_ms),
            Duration::from_nanos,
        ),
        usage
            .ttft_ns
            .map(Duration::from_nanos)
            .or(usage.ttft_ms.map(Duration::from_millis)),
    )
}

fn counts(usage: &pb::StepUsage) -> Usage {
    Usage {
        input: usage.input,
        cached_input: usage.cached_input,
        cache_write: usage.cache_write,
        output: usage.output,
        reasoning: usage.reasoning,
    }
}

fn acknowledge(mut recovery: bruh_tui::link::Recovery) {
    recovery.applied.take().unwrap().send(()).unwrap();
}

#[tokio::test]
async fn hydrates_oversized_root_and_child_with_exact_cursors_and_replaces_repeatedly() {
    let mut service = Controlled::default();
    let mut snapshots = Vec::new();
    for epoch in [19, 23] {
        let root: Vec<_> = (0..11)
            .map(|i| message(format!("root-{epoch}-{i}:{}", "r".repeat(24 * 1024))))
            .collect();
        let child: Vec<_> = (0..9)
            .map(|i| message(format!("child-{epoch}-{i}:{}", "c".repeat(4 * 1024))))
            .collect();
        assert!(root.iter().map(|e| e.encoded_len() as usize).sum::<usize>() > 128 * 1024);
        assert!(
            child
                .iter()
                .map(|e| e.encoded_len() as usize)
                .sum::<usize>()
                > 16 * 1024
        );
        let agents = vec![
            agent(bruh_agents::ROOT, epoch, &root, 9),
            agent("worker", epoch + 100, &child, 7),
        ];
        assert!(
            agents[0]
                .transcript
                .iter()
                .map(|e| e.encoded_len() as usize)
                .sum::<usize>()
                < 128 * 1024
        );
        assert!(
            agents[1]
                .transcript
                .iter()
                .map(|e| e.encoded_len() as usize)
                .sum::<usize>()
                < 16 * 1024
        );
        service
            .histories
            .insert((bruh_agents::ROOT.into(), epoch), root);
        service
            .histories
            .insert(("worker".into(), epoch + 100), child);
        snapshots.push(pb::Snapshot {
            agents,
            ..Default::default()
        });
    }
    let service = Arc::new(service);
    let fixture = controlled(service.clone());
    let (link, _root, _elsewhere, mut recoveries) =
        make_link(fixture.client.clone(), "conversation");
    for (iteration, mut snapshot) in snapshots.into_iter().enumerate() {
        bounded(hydrate_snapshot(
            &fixture.client,
            "conversation",
            &mut snapshot,
        ))
        .await
        .unwrap();
        for agent in &snapshot.agents {
            assert_eq!(agent.transcript_start, 0);
            assert_eq!(
                agent.transcript,
                service.histories[&(agent.status.name.clone(), agent.transcript_epoch)]
            );
        }
        let applied = link.replace_snapshot(snapshot.clone()).unwrap();
        let recovery = bounded(recoveries.recv()).await.unwrap();
        assert_eq!(recovery.items, transcript_items(&snapshot.agents[0]));
        for agent in &snapshot.agents {
            let cached =
                bruh_tui::link::AgentTable::transcript(&*link, &agent.status.name).unwrap();
            assert_eq!(cached.items, transcript_items(agent));
            assert_eq!(cached.revision, iteration as u64 + 1);
        }
        acknowledge(recovery);
        bounded(applied).await.unwrap();
    }
    let requests: Vec<_> = service
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| (r.agent.clone(), r.before, r.epoch))
        .collect();
    let expected: Vec<_> = [19, 23]
        .into_iter()
        .flat_map(|epoch| {
            [
                (bruh_agents::ROOT.into(), 9, epoch),
                (bruh_agents::ROOT.into(), 6, epoch),
                (bruh_agents::ROOT.into(), 3, epoch),
                ("worker".into(), 7, epoch + 100),
                ("worker".into(), 4, epoch + 100),
                ("worker".into(), 1, epoch + 100),
            ]
        })
        .collect();
    assert_eq!(requests, expected);
}

#[tokio::test]
async fn rejects_malformed_and_nonprogressing_transcript_pages_without_mutating_history() {
    for (start, entries) in [
        (2, vec![]),
        (3, vec![]),
        (1, vec![]),
        (0, vec![message("short")]),
    ] {
        let service = Arc::new(Controlled::default());
        service
            .pages
            .lock()
            .unwrap()
            .push_back(pb::GetTranscriptResponse {
                start,
                entries,
                ..Default::default()
            });
        let fixture = controlled(service.clone());
        let mut snapshot = pb::Snapshot {
            agents: vec![agent(
                bruh_agents::ROOT,
                31,
                &[message("a"), message("b"), message("tail")],
                2,
            )],
            ..Default::default()
        };
        let original = snapshot.clone();
        let error = bounded(hydrate_snapshot(
            &fixture.client,
            "conversation",
            &mut snapshot,
        ))
        .await
        .unwrap_err();
        assert!(
            error.to_string().contains("invalid transcript page"),
            "{error:#}"
        );
        assert_eq!(snapshot, original);
        assert_eq!(service.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn idle_startup_supplies_the_panel_and_local_microphone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(
        &path,
        "speech: {capture: {terminal: {source: conference-mic}}}\n",
    )
    .unwrap();
    let config = bruh_config::load(&path).unwrap();
    let components = crate::configuration::Components::new(config.clone())
        .await
        .unwrap();
    let engine = crate::configuration::speech_engine(components.speech.clone());
    assert_eq!(
        bruh_speech::Dictate::source(engine.as_ref()),
        "conference-mic"
    );
    let service = Arc::new(Controlled::default());
    let tx = service.watch_channel();
    let panel = pb::Panel {
        sections: vec![pb::PanelSection {
            title: "Already published".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    tx.send(Ok(snapshot_message(pb::Snapshot {
        running_turn: None,
        panel: panel.clone().into(),
        ..running_snapshot()
    })))
    .unwrap();
    let fixture = controlled(service);
    let mut stream = open(&fixture.client, "conversation").await;
    let snapshot = next_snapshot(&mut stream).await;
    let startup = Startup {
        client: fixture.client.clone(),
        provider: ProviderId::default_instance("mock"),
        cwd: PathBuf::from("/project"),
        home: None,
        providers: Default::default(),
        timing: Timing::default(),
        think: false,
        palette: watch::channel(Default::default()).1,
        scrollback: watch::channel(Default::default()).1,
        owned: false,
        save_selection: None,
        daemon: None,
    };
    let view = startup
        .open("conversation".into(), stream, snapshot, Reopen::default())
        .unwrap();
    assert_eq!(view.start.panel.borrow().as_ref(), &panel);
    let attached = startup.options(&view, &config).speech.unwrap();
    assert_eq!(attached.source(), "conference-mic");
    drop(attached);
    drop(view.root);
    drop(tx);
    bounded(view.pump).await.unwrap();
    components.runtime.close().await;
}

#[tokio::test]
async fn panel_tracks_the_latest_publication_and_clears_on_recovery() {
    let service = Arc::new(Controlled::default());
    let tx = service.watch_channel();
    let panel = |title: &str| pb::Panel {
        sections: vec![pb::PanelSection {
            title: title.into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    tx.send(Ok(snapshot_message(pb::Snapshot {
        panel: panel("First").into(),
        ..running_snapshot()
    })))
    .unwrap();
    for title in ["Intermediate", "Latest"] {
        tx.send(Ok(pb::WatchResponse {
            update: Some(Update::Panel(Box::new(panel(title)))),
            ..Default::default()
        }))
        .unwrap();
    }
    tx.send(Ok(marker())).unwrap();
    let fixture = controlled(service);
    let stream = open(&fixture.client, "conversation").await;
    let (link, mut root, elsewhere, mut recoveries) =
        make_link(fixture.client.clone(), "conversation");
    let mut panels = link.panel.subscribe();
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link, stream, elsewhere, tasks));
    let recovery = bounded(recoveries.recv()).await.unwrap();
    assert_eq!(panels.borrow_and_update().sections[0].title, "First");
    acknowledge(recovery);
    assert!(is_marker(&bounded(root.news.recv()).await.unwrap()));
    assert_eq!(panels.borrow_and_update().sections[0].title, "Latest");
    // An older host can omit the panel entirely. Do not retain the old one.
    tx.send(Ok(snapshot_message(running_snapshot()))).unwrap();
    let recovery = bounded(recoveries.recv()).await.unwrap();
    assert!(panels.borrow_and_update().sections.is_empty());
    acknowledge(recovery);
    drop(root);
    drop(tx);
    bounded(pumping).await.unwrap();
}

#[tokio::test]
async fn pump_waits_for_replacement_ack_before_delivering_immediately_following_completion_once() {
    let (published, mut published_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        published: Some(published),
        ..Default::default()
    });
    let tx = service.watch_channel();
    tx.send(Ok(snapshot_message(running_snapshot()))).unwrap();
    tx.send(Ok(ended())).unwrap();
    tx.send(Ok(marker())).unwrap();
    let fixture = controlled(service);
    let stream = open(&fixture.client, "conversation").await;
    let (link, mut root, elsewhere, mut recoveries) =
        make_link(fixture.client.clone(), "conversation");
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    let recovery = bounded(recoveries.recv()).await.unwrap();
    assert_eq!(recovery.running_turn, Some(42));
    for index in 0..3 {
        assert_eq!(bounded(published_rx.recv()).await, Some(index));
    }
    // The service already queued the completion; the only release is the TUI's
    // acknowledgement. A timeout asserts absence, not readiness after a sleep.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), root.news.recv())
            .await
            .is_err()
    );
    assert_eq!(link.state.lock().unwrap().running_turn, Some(42));
    acknowledge(recovery);
    assert!(matches!(
        bounded(root.news.recv()).await.unwrap(),
        News::Root(Change::TurnEnded(ended)) if ended.error.is_empty()
    ));
    assert!(is_marker(&bounded(root.news.recv()).await.unwrap()));
    assert!(
        root.news.try_recv().is_err(),
        "completion was delivered twice"
    );
    assert_eq!(link.state.lock().unwrap().running_turn, None);
    drop(root);
    drop(tx);
    bounded(pumping).await.unwrap();
}

async fn watch_loss(error: bool) {
    let service = Arc::new(Controlled::default());
    let tx = service.watch_channel();
    tx.send(Ok(snapshot_message(running_snapshot()))).unwrap();
    let fresh_tx = service.watch_channel();
    fresh_tx
        .send(Ok(snapshot_message(running_snapshot())))
        .unwrap();
    let fixture = controlled(service.clone());
    let stream = open(&fixture.client, "conversation").await;
    let (link, mut root, elsewhere, mut recoveries) =
        make_link(fixture.client.clone(), "conversation");
    let mut connection = ConnectionWatch::new(&link);
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge(bounded(recoveries.recv()).await.unwrap());
    if error {
        tx.send(Err(ConnectError::unavailable("only this Watch failed")))
            .unwrap();
    }
    drop(tx);
    // The loss is the connection's state, not a turn's end: the daemon may
    // still be running that turn.
    let lost = bounded(connection.next(|state| !state.is_connected())).await;
    let ConnectionState::Reconnecting { error: reason, .. } = lost else {
        panic!("an ordinary loss reconnects by itself: {lost:?}")
    };
    assert!(
        reason.contains(if error {
            "only this Watch failed"
        } else {
            "closed the conversation's stream"
        }),
        "{reason}"
    );
    // Reconnecting opens the conversation again and replaces the projection.
    let recovery = bounded(recoveries.recv()).await.unwrap();
    let reconnected = recovery.reconnected.clone().expect("a reconnect says so");
    assert_eq!(reconnected.error, reason);
    assert!(!reconnected.reopened && !reconnected.replaced);
    let turn = recovery
        .running_turn
        .expect("the daemon's turn is still running");
    acknowledge(recovery);
    bounded(connection.next(|state| state.is_connected())).await;
    assert!(
        root.news.try_recv().is_err(),
        "a lost Watch must not invent news about the turn"
    );
    assert_eq!(service.watch_requests.lock().unwrap().len(), 2);
    // The fresh stream carries on where the daemon is.
    fresh_tx
        .send(Ok(change_message(
            bruh_agents::ROOT,
            Change::Entry(Box::new(message("continued work"))),
        )))
        .unwrap();
    fresh_tx.send(Ok(ended())).unwrap();
    assert!(matches!(
        bounded(root.news.recv()).await.unwrap(),
        News::Root(Change::Entry(entry)) if *entry == message("continued work")
    ));
    assert!(matches!(
        bounded(root.news.recv()).await.unwrap(),
        News::Root(Change::TurnEnded(ended)) if ended.error.is_empty()
    ));
    assert!(turn > 42, "turns are numbered past the old route: {turn}");
    assert_eq!(
        service.stops.lock().unwrap().len(),
        0,
        "losing the connection must not stop backend work"
    );
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test]
async fn watch_eof_reconnects_without_inventing_a_turn_end_or_stopping_work() {
    watch_loss(false).await;
}

#[tokio::test]
async fn watch_error_reconnects_without_inventing_a_turn_end_or_stopping_work() {
    watch_loss(true).await;
}

const MAIN_USAGE: Usage = Usage {
    input: 12_345,
    cached_input: 3_456,
    cache_write: 789,
    output: 234,
    reasoning: 56,
};
const AUX_USAGE: Usage = Usage {
    input: 73,
    cached_input: 5,
    cache_write: 7,
    output: 19,
    reasoning: 11,
};

struct ScriptedProvider(AtomicUsize);

#[async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "attach-script"
    }
    fn default_model(&self) -> &str {
        "script-1"
    }

    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        tx: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
        if first {
            for reset_output in [true, false] {
                tx.send(Event::Retry {
                    attempt: if reset_output { 2 } else { 3 },
                    max_retries: 5,
                    delay: Duration::from_millis(1_777),
                    error: if reset_output {
                        "request retry"
                    } else {
                        "auxiliary retry"
                    }
                    .into(),
                    reset_output,
                })
                .unwrap();
            }
            tx.send(Event::Notice {
                source: "custom-policy".into(),
                message: "colon: retained".into(),
            })
            .unwrap();
            for outcome in [
                bruh_core::stop::StopOutcome::Completed,
                bruh_core::stop::StopOutcome::Continued,
                bruh_core::stop::StopOutcome::Paused,
                bruh_core::stop::StopOutcome::Failed,
            ] {
                tx.send(Event::StopEvaluated {
                    source: "policy".into(),
                    outcome,
                    message: format!("{outcome:?}"),
                })
                .unwrap();
            }
            tx.send(Event::Progress {
                purpose: "auxiliary check".into(),
                completed: 3,
                total: 7,
            })
            .unwrap();
            tx.send(Event::Repaired("repaired authoritative exchange".into()))
                .unwrap();
            // A controlled provider-side auxiliary operation has an independent,
            // exact measurement. Main usage is emitted by core from Response.
            tx.send(Event::AuxiliaryUsage {
                usage: AUX_USAGE,
                elapsed: Duration::from_millis(2_468),
                ttft: Some(Duration::from_millis(321)),
            })
            .unwrap();
        }
        Ok(bruh_core::provider::Response {
            items: if first {
                vec![bruh_core::Item::ToolCall {
                    id: "held-call".into(),
                    name: "held".into(),
                    args: "{}".into(),
                    opaque: None,
                }]
            } else {
                vec![bruh_core::Item::assistant("continued after detached Watch")]
            },
            usage: if first { MAIN_USAGE } else { Usage::default() },
            ttft: Some(Duration::from_millis(123)),
        })
    }
}

struct HeldTool {
    entered: mpsc::UnboundedSender<()>,
    release: Mutex<Option<oneshot::Receiver<()>>>,
    completed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

struct WorkGuard {
    completed: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        if !self.completed.load(Ordering::SeqCst) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl bruh_core::tool::Tool for HeldTool {
    async fn run(&self, _: serde_json::Value, _: &bruh_core::ToolCtx) -> bruh_core::tool::ToolOut {
        let release = self.release.lock().unwrap().take().unwrap();
        let entered = self.entered.clone();
        let guard = WorkGuard {
            completed: self.completed.clone(),
            cancelled: self.cancelled.clone(),
        };
        bruh_core::tool::ToolOut::foreground(async move {
            let guard = guard;
            entered.send(()).unwrap();
            release.await.unwrap();
            guard.completed.store(true, Ordering::SeqCst);
            bruh_core::tool::Done::ok("daemon-owned tool finished")
        })
    }
}

struct RealFactory {
    provider: Arc<ScriptedProvider>,
    tool: Arc<HeldTool>,
}

#[async_trait]
impl bruh_web::Factory for RealFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        let tools = bruh_core::tool::Registry::new();
        tools.register(self.tool.clone(), bruh_core::tool::ToolDef {
            name: "held".into(),
            description: "Barrier-controlled daemon-owned work".into(),
            parameters: serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
            asyncness: bruh_core::tool::Async::Sometimes,
            concurrency: bruh_core::tool::Concurrency::Parallel,
        }).unwrap();
        Ok(bruh_web::SessionAgent {
            agent: bruh_core::Agent::new(self.provider.clone(), tools, bruh_core::ToolCtx { cwd }),
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }

    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(self.provider.clone())
    }

    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        vec![bruh_web::ProviderChoice {
            id: ProviderId::default_instance("attach-script"),
            available: true,
        }]
    }
}

#[tokio::test]
async fn real_producer_usage_precedes_dispatch_and_connection_loss_does_not_cancel_owned_work() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, mut entered_rx) = mpsc::unbounded_channel();
    let (release, release_rx) = oneshot::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let factory = Arc::new(RealFactory {
        provider: Arc::new(ScriptedProvider(AtomicUsize::new(0))),
        tool: Arc::new(HeldTool {
            entered,
            release: Mutex::new(Some(release_rx)),
            completed: completed.clone(),
            cancelled: cancelled.clone(),
        }),
    });
    let options = bruh_web::Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        "attach_stream_fixture".into(),
    )
    .unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let server = bruh_web::Server::new(factory, store, options);
    let backend_path = dir.path().join("backend/daemon.sock");
    let listener = bruh_web::socket::bind(&backend_path).unwrap();
    let serving = {
        let server = server.clone();
        tokio::spawn(async move {
            server
                .serve_all(None, Some(listener), std::future::pending())
                .await
        })
    };
    let direct = Channel::unix(&backend_path).client();
    let id = bounded(direct.create_conversation(pb::CreateConversationRequest::default()))
        .await
        .unwrap()
        .into_owned()
        .id;

    // Cut this one HTTP/2 connection without closing the daemon, its listener,
    // conversation, or owned tool. A new attachment uses the backend directly.
    let proxy_path = dir.path().join("proxy/daemon.sock");
    let proxy_listener = bruh_web::socket::bind(&proxy_path).unwrap();
    let (cut, cut_rx) = oneshot::channel();
    let proxy = tokio::spawn(async move {
        let (mut frontend, _) = proxy_listener.accept().await.unwrap();
        let mut backend = bruh_proto::client::connect(&backend_path).await.unwrap();
        tokio::select! {
            _ = tokio::io::copy_bidirectional(&mut frontend, &mut backend) => {}
            _ = cut_rx => {}
        }
    });
    let client = Channel::unix(&proxy_path).client();
    let stream = open(&client, &id).await;
    let (link, mut root, elsewhere, mut recoveries) = make_link(client, &id);
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge(bounded(recoveries.recv()).await.unwrap());
    bounded(direct.send(pb::SendRequest {
        conversation_id: id.clone(),
        text: "run controlled tool".into(),
        ..Default::default()
    }))
    .await
    .unwrap();
    bounded(entered_rx.recv()).await.unwrap();

    let mut observed = Vec::new();
    let mut main = None;
    let mut auxiliary = None;
    let mut retries = Vec::new();
    let mut notices = Vec::new();
    let mut stop_outcomes = Vec::new();
    let mut progress = Vec::new();
    let mut repairs = Vec::new();
    loop {
        match bounded(root.news.recv()).await.unwrap() {
            News::Root(Change::Status(status)) => {
                if let Some(usage) = status.last_step_usage.as_option() {
                    let (elapsed, ttft) = timing(usage);
                    if usage.auxiliary {
                        observed.push("auxiliary");
                        auxiliary = Some((counts(usage), elapsed, ttft));
                    } else {
                        observed.push("usage");
                        main = Some((usage.clone(), elapsed, ttft));
                    }
                }
                if let Some(id) = status.activity.id.as_deref().filter(|id| !id.is_empty()) {
                    assert_eq!((id, status.activity.tool.as_str()), ("held-call", "held"));
                    observed.push("dispatch");
                    break;
                }
            }
            News::Root(Change::Notice(notice)) => {
                if let Some(retry) = notice.retry.as_option() {
                    retries.push((
                        retry.attempt,
                        retry.max_retries,
                        Duration::from_millis(retry.delay_ms),
                        retry.error.clone(),
                        retry.reset_output,
                    ));
                } else if let Some(stop) = notice.stop_evaluated.as_option() {
                    assert_eq!(stop.source, "policy");
                    stop_outcomes.push((stop.outcome.as_known(), stop.message.clone()));
                } else if notice.repaired == Some(true) {
                    repairs.push(notice.text);
                } else {
                    notices.push((notice.source.unwrap_or_default(), notice.text));
                }
            }
            News::Root(Change::Progress(p)) => progress.push((p.purpose, p.completed, p.total)),
            News::Root(Change::TurnEnded(ended)) => panic!("tool was not held: {ended:?}"),
            _ => {}
        }
    }
    assert_eq!(observed, ["auxiliary", "usage", "dispatch"]);
    assert_eq!(
        retries,
        [
            (
                2,
                5,
                Duration::from_millis(1_777),
                "request retry".into(),
                true
            ),
            (
                3,
                5,
                Duration::from_millis(1_777),
                "auxiliary retry".into(),
                false
            ),
        ]
    );
    assert!(notices.contains(&(
        "custom-policy".into(),
        "custom-policy: colon: retained".into()
    )));
    assert_eq!(
        stop_outcomes,
        [
            (Some(pb::StopOutcomeKind::Completed), "Completed".into()),
            (Some(pb::StopOutcomeKind::Continued), "Continued".into()),
            (Some(pb::StopOutcomeKind::Paused), "Paused".into()),
            (Some(pb::StopOutcomeKind::Failed), "Failed".into()),
        ]
    );
    assert_eq!(progress, [("auxiliary check".into(), 3, 7)]);
    assert_eq!(repairs, ["repaired authoritative exchange"]);
    let (usage, elapsed, ttft) = main.unwrap();
    assert_eq!(counts(&usage), MAIN_USAGE);
    // Core's own measurement, exactly: the terminal derives the step's rate
    // from it, as in process, and whole milliseconds would change that.
    assert!(usage.ttft_ns.is_some() && usage.elapsed_ns.is_some());
    assert_eq!(ttft.map(|ttft| ttft.as_millis()), Some(123));
    assert!(elapsed < DEADLINE);
    assert_eq!(
        auxiliary.unwrap(),
        (
            AUX_USAGE,
            Duration::from_millis(2_468),
            Some(Duration::from_millis(321))
        )
    );
    assert_eq!((usage.reasoning, usage.output), (56, 234));
    assert!(!completed.load(Ordering::SeqCst));
    assert!(!cancelled.load(Ordering::SeqCst));

    let mut connection = ConnectionWatch::new(&link);
    cut.send(()).unwrap();
    bounded(proxy).await.unwrap();
    // Nothing listens on the proxy any more: the terminal keeps trying, and
    // keeps showing the turn it last saw as running rather than ending it.
    bounded(connection.next(
        |state| matches!(state, ConnectionState::Reconnecting { attempts, .. } if *attempts >= 1),
    ))
    .await;
    while let Ok(news) = root.news.try_recv() {
        assert!(
            !matches!(news, News::Root(Change::TurnEnded(_))),
            "a lost connection invented a turn end: {news:?}"
        );
    }
    assert!(link.state.lock().unwrap().running_turn.is_some());
    drop(root);
    bounded(pumping).await.unwrap();
    let mut fresh = open(&direct, &id).await;
    let snapshot = next_snapshot(&mut fresh).await;
    assert!(
        snapshot.running_turn.is_some(),
        "a lost client stopped the daemon turn"
    );
    assert_eq!(
        snapshot.agents[0].status.activity.id.as_deref(),
        Some("held-call")
    );
    assert!(!completed.load(Ordering::SeqCst));
    assert!(!cancelled.load(Ordering::SeqCst));
    release.send(()).unwrap();
    let mut saw_result = false;
    let mut saw_answer = false;
    bounded(async {
        loop {
            let message = fresh.message().await.unwrap().unwrap().to_owned_message();
            if let Some(Update::Agent(update)) = message.update {
                match update.change {
                    Some(Change::Entry(entry)) => match &entry.kind {
                        Some(EntryKind::ToolResult(result)) if result.id == "held-call" => {
                            assert_eq!(result.output, "daemon-owned tool finished");
                            saw_result = true;
                        }
                        Some(EntryKind::Message(message))
                            if message.text == "continued after detached Watch" =>
                        {
                            saw_answer = true
                        }
                        _ => {}
                    },
                    Some(Change::TurnEnded(ended)) => {
                        assert!(ended.error.is_empty());
                        break;
                    }
                    _ => {}
                }
            }
        }
    })
    .await;
    assert!(saw_result && saw_answer);
    assert!(completed.load(Ordering::SeqCst));
    assert!(!cancelled.load(Ordering::SeqCst));
    drop(fresh);
    bounded(server.close()).await;
    serving.abort();
    let _ = serving.await;
}

#[tokio::test]
async fn child_status_before_first_entry_exposes_remote_cache_and_tracks_replacement_and_deletion()
{
    use bruh_tui::link::AgentTable as _;
    let service = Arc::new(Controlled::default());
    let tx = service.watch_channel();
    let fixture = controlled(service);
    let stream = open(&fixture.client, "conversation").await;
    let (link, root, elsewhere, mut recoveries) = make_link(fixture.client.clone(), "conversation");
    let mut changes = link.subscribe();
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    let status = pb::AgentStatus {
        name: "worker".into(),
        parent: bruh_agents::ROOT.into(),
        depth: 1,
        state: pb::AgentState::AGENT_STATE_RUNNING.into(),
        provider: bruh_web::provider_identity::to_proto(&ProviderId::default_instance(
            "attach-script",
        ))
        .into(),
        model: "child-model".into(),
        effort: "deep".into(),
        cwd: "/daemon-only/project".into(),
        journal: Some("/unavailable-on-client/worker.jsonl".into()),
        ..Default::default()
    };
    tx.send(Ok(change_message(
        "worker",
        Change::Status(Box::new(status.clone())),
    )))
    .unwrap();
    bounded(changes.changed()).await.unwrap();
    changes.borrow_and_update();
    let empty = link
        .transcript("worker")
        .expect("status must select remote viewing even before the first entry");
    assert!(empty.items.is_empty());
    let entries = link.entries();
    let child = &entries[0];
    assert_eq!(
        (child.name.as_str(), child.parent.as_str(), child.depth),
        ("worker", bruh_agents::ROOT, 1)
    );
    assert_eq!(child.model, "child-model");
    assert_eq!(child.effort, "deep");
    assert_eq!(child.cwd, "/daemon-only/project");
    assert_eq!(
        child.journal.as_deref(),
        Some("/unavailable-on-client/worker.jsonl")
    );
    tx.send(Ok(change_message(
        "worker",
        Change::Entry(Box::new(message("first child output"))),
    )))
    .unwrap();
    bounded(changes.changed()).await.unwrap();
    changes.borrow_and_update();
    let live = link.transcript("worker").unwrap();
    assert!(live.revision > empty.revision);
    assert_eq!(live.items, vec![message("first child output")]);
    let mut replacement = running_snapshot();
    let mut child = agent("worker", 71, &[message("replaced child history")], 0);
    child.status = status.into();
    replacement.agents.push(child);
    tx.send(Ok(snapshot_message(replacement))).unwrap();
    let recovery = bounded(recoveries.recv()).await.unwrap();
    let replaced = link.transcript("worker").unwrap();
    assert!(replaced.revision > live.revision);
    assert_eq!(replaced.items, vec![message("replaced child history")]);
    acknowledge(recovery);
    changes.borrow_and_update();
    tx.send(Ok(pb::WatchResponse {
        update: Some(Update::Removed(Box::new(pb::AgentsRemoved {
            names: vec!["worker".into()],
            ..Default::default()
        }))),
        ..Default::default()
    }))
    .unwrap();
    tx.send(Ok(pb::WatchResponse {
        update: Some(Update::DeletedAgents(Box::new(pb::DeletedAgentsUpdate {
            agents: vec![pb::DeletedAgent {
                name: "worker".into(),
                parent: bruh_agents::ROOT.into(),
                model: "child-model".into(),
                ..Default::default()
            }],
            ..Default::default()
        }))),
        ..Default::default()
    }))
    .unwrap();
    // Ordered root marker proves both table changes have crossed the real pump.
    tx.send(Ok(marker())).unwrap();
    let mut root = root;
    assert!(is_marker(&bounded(root.news.recv()).await.unwrap()));
    assert!(link.entries().is_empty());
    assert!(link.transcript("worker").is_none());
    let deleted = link.deleted();
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].name, "worker");
    assert_eq!(deleted[0].model, "child-model");
    assert!(changes.has_changed().unwrap());
    drop(root);
    drop(tx);
    bounded(pumping).await.unwrap();
}

async fn invalidated_snapshot_refreshes(initial: bool, deleted: bool) {
    use bruh_tui::link::AgentTable as _;
    let child_history = vec![message("new child prefix"), message("new child tail")];
    let mut histories = Histories::new();
    histories.insert(("worker".into(), 52), child_history.clone());
    let service = Arc::new(Controlled {
        histories,
        invalidated: Mutex::new(Some(("worker".into(), 51))),
        ..Default::default()
    });
    let old_tx = service.watch_channel();
    let fresh_tx = service.watch_channel();
    let mut stale = running_snapshot();
    stale.agents[0].transcript = vec![message("superseded root history")];
    stale.agents.push(agent(
        "worker",
        51,
        &[message("old prefix"), message("old tail")],
        1,
    ));
    old_tx.send(Ok(snapshot_message(stale))).unwrap();
    old_tx
        .send(Ok(change_message(
            bruh_agents::ROOT,
            Change::Entry(Box::new(message("superseded live output"))),
        )))
        .unwrap();
    let mut current = running_snapshot();
    current.agents[0].transcript = vec![message("current root history")];
    if !deleted {
        current.agents.push(agent("worker", 52, &child_history, 1));
    }
    fresh_tx
        .send(Ok(snapshot_message(current.clone())))
        .unwrap();
    fresh_tx
        .send(Ok(change_message(
            bruh_agents::ROOT,
            Change::Entry(Box::new(message("fresh live output"))),
        )))
        .unwrap();
    fresh_tx.send(Ok(marker())).unwrap();
    let fixture = controlled(service.clone());
    let (link, mut root, elsewhere, mut recoveries) =
        make_link(fixture.client.clone(), "conversation");
    let stream = if initial {
        let (stream, snapshot) = bounded(watch_snapshot(&fixture.client, "conversation"))
            .await
            .unwrap();
        let (stream, snapshot) = bounded(hydrate_or_refresh(
            &fixture.client,
            "conversation",
            stream,
            snapshot,
        ))
        .await
        .unwrap();
        assert_eq!(snapshot.agents[0].transcript, current.agents[0].transcript);
        let applied = link.replace_snapshot(snapshot).unwrap();
        acknowledge(bounded(recoveries.recv()).await.unwrap());
        bounded(applied).await.unwrap();
        stream
    } else {
        open(&fixture.client, "conversation").await
    };
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    if !initial {
        let recovery = bounded(recoveries.recv()).await.unwrap();
        assert_eq!(recovery.items, vec![message("current root history")]);
        acknowledge(recovery);
    }
    let mut output = Vec::new();
    loop {
        match bounded(root.news.recv()).await.unwrap() {
            News::Root(Change::Entry(entry)) => output.push(*entry),
            news if is_marker(&news) => break,
            other => panic!(
                "ordinary transcript invalidation detached or diagnosed a healthy attachment: {other:?}"
            ),
        }
    }
    assert_eq!(output, vec![message("fresh live output")]);
    assert_eq!(link.state.lock().unwrap().running_turn, Some(42));
    if deleted {
        assert!(link.transcript("worker").is_none());
    } else {
        assert_eq!(link.transcript("worker").unwrap().items, child_history);
    }
    let watches = service.watch_requests.lock().unwrap().clone();
    assert_eq!(
        watches.len(),
        2,
        "one invalidation must open exactly one fresh Watch"
    );
    assert!(
        watches
            .iter()
            .all(|request| request.conversation_id == "conversation")
    );
    let requests = service.requests.lock().unwrap().clone();
    assert_eq!(requests[0].agent, "worker");
    assert_eq!((requests[0].before, requests[0].epoch), (1, 51));
    assert_eq!(requests.len(), if deleted { 1 } else { 2 });
    if !deleted {
        assert_eq!(
            (
                requests[1].agent.as_str(),
                requests[1].before,
                requests[1].epoch
            ),
            ("worker", 1, 52)
        );
    }
    assert!(service.stops.lock().unwrap().is_empty());
    drop(root);
    drop(old_tx);
    drop(fresh_tx);
    bounded(pumping).await.unwrap();
}

#[tokio::test]
async fn initial_hydration_refreshes_when_a_paged_child_is_deleted() {
    invalidated_snapshot_refreshes(true, true).await;
}

#[tokio::test]
async fn initial_hydration_refreshes_when_a_paged_child_epoch_changes() {
    invalidated_snapshot_refreshes(true, false).await;
}

#[tokio::test]
async fn replacement_hydration_refreshes_when_a_paged_child_is_deleted() {
    invalidated_snapshot_refreshes(false, true).await;
}

#[tokio::test]
async fn replacement_hydration_refreshes_when_a_paged_child_epoch_changes() {
    invalidated_snapshot_refreshes(false, false).await;
}

async fn attach_pump(
    client: &BruhServiceClient<Transport>,
    id: &str,
) -> (Arc<Link>, Root, tokio::task::JoinHandle<()>) {
    let stream = open(client, id).await;
    let (link, root, elsewhere, mut recoveries) = make_link(client.clone(), id);
    let (tasks, _task_rx) = mpsc::unbounded_channel();
    let pumping = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
    acknowledge(bounded(recoveries.recv()).await.unwrap());
    (link, root, pumping)
}

#[tokio::test]
async fn root_handles_forward_exact_numbered_and_maintenance_only_stop_requests() {
    let (completed, mut completed_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        stop_completed: Some(completed),
        ..Default::default()
    });
    let tx = service.watch_channel();
    tx.send(Ok(snapshot_message(running_snapshot()))).unwrap();
    let fixture = controlled(service.clone());
    let (_link, root, pumping) = attach_pump(&fixture.client, "conversation").await;
    root.stop(42);
    let requests = [
        bounded(completed_rx.recv()).await.unwrap(),
        bounded(completed_rx.recv()).await.unwrap(),
    ];
    let numbered = pb::StopRequest {
        conversation_id: "conversation".into(),
        turn: Some(42),
        ..Default::default()
    };
    let maintenance = pb::StopRequest {
        conversation_id: "conversation".into(),
        maintenance_only: Some(true),
        ..Default::default()
    };
    assert!(requests.contains(&numbered), "{requests:?}");
    assert!(requests.contains(&maintenance), "{requests:?}");
    root.cancel_maintenance();
    assert_eq!(bounded(completed_rx.recv()).await.unwrap(), maintenance);
    assert_eq!(service.stops.lock().unwrap().len(), 3);
    drop(root);
    drop(tx);
    bounded(pumping).await.unwrap();
}

struct ProviderGate {
    entered: Semaphore,
    release: Semaphore,
    dropped: Semaphore,
    completed: AtomicBool,
}

impl Default for ProviderGate {
    fn default() -> Self {
        Self {
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
            dropped: Semaphore::new(0),
            completed: AtomicBool::new(false),
        }
    }
}

impl ProviderGate {
    async fn entered(&self) {
        bounded(self.entered.acquire()).await.unwrap().forget();
    }
    async fn dropped(&self) {
        bounded(self.dropped.acquire()).await.unwrap().forget();
    }
}

struct ProviderGuard(Arc<ProviderGate>);
impl Drop for ProviderGuard {
    fn drop(&mut self) {
        self.0.dropped.add_permits(1);
    }
}

struct ScopedProvider {
    holds: HashMap<String, Arc<ProviderGate>>,
    automatic: Option<Arc<ProviderGate>>,
    automatic_calls: AtomicUsize,
}

#[async_trait]
impl Provider for ScopedProvider {
    fn name(&self) -> &str {
        "scoped-stop"
    }
    fn default_model(&self) -> &str {
        "scoped-model"
    }
    async fn stream(
        &self,
        request: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        let text = request
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                bruh_core::Item::Message {
                    role: bruh_core::item::Role::User,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        let automatic = text.starts_with(bruh_core::agent::AUTOMATIC_NAME_PROMPT_PREFIX);
        let gate = if automatic {
            let first = self.automatic_calls.fetch_add(1, Ordering::SeqCst) == 0;
            first.then_some(self.automatic.as_ref()).flatten()
        } else {
            self.holds.get(text)
        };
        if let Some(gate) = gate {
            let _guard = ProviderGuard(gate.clone());
            gate.entered.add_permits(1);
            gate.release.acquire().await.unwrap().forget();
            gate.completed.store(true, Ordering::SeqCst);
        }
        Ok(bruh_core::provider::Response {
            items: vec![bruh_core::Item::assistant(if automatic {
                "{\"name\":null}".into()
            } else {
                format!("finished {text}")
            })],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

struct ScopedChildren(Arc<ScopedProvider>);
#[async_trait]
impl bruh_agents::Factory for ScopedChildren {
    async fn build(&self, build: bruh_agents::Build) -> Result<bruh_core::Agent> {
        Ok(bruh_core::Agent::new(
            self.0.clone(),
            build.tools,
            bruh_core::ToolCtx {
                cwd: build.spec.cwd,
            },
        )
        .with_system(build.preamble))
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(
        &self,
        path: &Path,
    ) -> Result<(
        Box<dyn SessionWriter>,
        Vec<bruh_core::session::SessionRecord>,
    )> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

struct ScopedFactory {
    provider: Arc<ScopedProvider>,
    automatic: bool,
    with_children: bool,
    children: Mutex<Option<bruh_agents::Agents>>,
}

#[async_trait]
impl bruh_web::Factory for ScopedFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        let tools = bruh_core::tool::Registry::new();
        let agents = self.with_children.then(|| {
            bruh_agents::Agents::new(
                Arc::new(ScopedChildren(self.provider.clone())),
                tools.clone(),
                vec![],
                bruh_agents::Limits::default(),
            )
        });
        *self.children.lock().unwrap() = agents.clone();
        Ok(bruh_web::SessionAgent {
            agent: bruh_core::Agent::new(self.provider.clone(), tools, bruh_core::ToolCtx { cwd })
                .with_automatic_names(self.automatic),
            agents,
            resources: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(self.provider.clone())
    }
    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        vec![bruh_web::ProviderChoice {
            id: ProviderId::default_instance("scoped-stop"),
            available: true,
        }]
    }
}

struct StopHosted {
    dir: tempfile::TempDir,
    server: Arc<bruh_web::Server>,
    client: BruhServiceClient<Transport>,
    id: String,
    job: tokio::task::JoinHandle<Result<()>>,
}

impl Drop for StopHosted {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl StopHosted {
    async fn new(factory: Arc<dyn bruh_web::Factory>) -> Self {
        Self::with_store(factory, |path| {
            Arc::new(bruh_session_store::LocalStore::new(path).unwrap())
        })
        .await
    }
    async fn with_store(
        factory: Arc<dyn bruh_web::Factory>,
        make_store: impl FnOnce(&Path) -> Arc<dyn SessionStore>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let options = bruh_web::Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            dir.path().into(),
            dir.path().join("sessions"),
            "scoped_stop_fixture".into(),
        )
        .unwrap();
        let store = make_store(dir.path());
        let server = bruh_web::Server::new(factory, store, options);
        let socket = dir.path().join("run/daemon.sock");
        let listener = bruh_web::socket::bind(&socket).unwrap();
        let serving = server.clone();
        let job = tokio::spawn(async move {
            serving
                .serve_all(None, Some(listener), std::future::pending())
                .await
        });
        let client = Channel::unix(socket).client();
        let id = bounded(client.create_conversation(pb::CreateConversationRequest::default()))
            .await
            .unwrap()
            .into_owned()
            .id;
        Self {
            dir,
            server,
            client,
            id,
            job,
        }
    }
    async fn send(&self, text: &str) {
        bounded(self.client.send(pb::SendRequest {
            conversation_id: self.id.clone(),
            text: text.into(),
            ..Default::default()
        }))
        .await
        .unwrap();
    }
    async fn snapshot(&self) -> pb::Snapshot {
        let mut stream = open(&self.client, &self.id).await;
        next_snapshot(&mut stream).await
    }
    async fn close(mut self) {
        bounded(self.server.close()).await;
        self.job.abort();
        let _ = (&mut self.job).await;
    }
}

async fn started_turn(root: &mut Root) -> u64 {
    bounded(async {
        loop {
            match root.news.recv().await.unwrap() {
                News::Started(turn) => return turn,
                News::Root(Change::TurnEnded(ended)) => {
                    panic!("unexpected turn end before the next start: {ended:?}")
                }
                _ => {}
            }
        }
    })
    .await
}

async fn ended_turn(root: &mut Root) -> pb::TurnEnded {
    bounded(async {
        loop {
            if let News::Root(Change::TurnEnded(ended)) = root.news.recv().await.unwrap() {
                return *ended;
            }
        }
    })
    .await
}

async fn completed_stop(
    rx: &mut mpsc::UnboundedReceiver<pb::StopRequest>,
    accept: impl Fn(&pb::StopRequest) -> bool,
) -> pb::StopRequest {
    bounded(async {
        loop {
            let request = rx.recv().await.unwrap();
            if accept(&request) {
                return request;
            }
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attached_root_current_and_stale_stops_and_named_child_stops_are_isolated() {
    let first = Arc::new(ProviderGate::default());
    let second = Arc::new(ProviderGate::default());
    let child = Arc::new(ProviderGate::default());
    let provider = Arc::new(ScopedProvider {
        holds: HashMap::from([
            ("first held".into(), first.clone()),
            ("second held".into(), second.clone()),
            ("child held".into(), child.clone()),
        ]),
        automatic: None,
        automatic_calls: AtomicUsize::new(0),
    });
    let factory = Arc::new(ScopedFactory {
        provider,
        automatic: false,
        with_children: true,
        children: Mutex::new(None),
    });
    let hosted = StopHosted::new(factory.clone()).await;
    let (completed, mut completed_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        forward: Some(hosted.client.clone()),
        stop_completed: Some(completed),
        ..Default::default()
    });
    let fixture = controlled(service.clone());
    let (_link, mut root, pumping) = attach_pump(&fixture.client, &hosted.id).await;
    hosted.send("first held").await;
    first.entered().await;
    let first_turn = started_turn(&mut root).await;
    root.stop(first_turn);
    let request = completed_stop(&mut completed_rx, |r| r.turn == Some(first_turn)).await;
    assert_eq!(
        request,
        pb::StopRequest {
            conversation_id: hosted.id.clone(),
            turn: Some(first_turn),
            ..Default::default()
        }
    );
    first.dropped().await;
    assert!(
        !first.completed.load(Ordering::SeqCst),
        "the current provider operation was not cancelled"
    );
    let ended = ended_turn(&mut root).await;
    assert!(stopped(&ended));
    drop(root);
    bounded(pumping).await.unwrap();

    while completed_rx.try_recv().is_ok() {}
    // A fresh Root has not deduplicated turn N in its local Stopper, so this
    // genuinely forwards a stale numbered request while N+1 is held.
    let (link, mut root, pumping) = attach_pump(&fixture.client, &hosted.id).await;
    hosted.send("second held").await;
    second.entered().await;
    let successor = started_turn(&mut root).await;
    assert!(successor > first_turn);
    root.stop(first_turn);
    let forwarded = [
        bounded(completed_rx.recv()).await.unwrap(),
        bounded(completed_rx.recv()).await.unwrap(),
    ];
    assert!(forwarded.iter().any(|r| r.turn == Some(first_turn)));
    assert!(forwarded.iter().any(|r| r.maintenance_only == Some(true)));
    root.cancel_maintenance();
    let maintenance = bounded(completed_rx.recv()).await.unwrap();
    assert_eq!(
        maintenance,
        pb::StopRequest {
            conversation_id: hosted.id.clone(),
            maintenance_only: Some(true),
            ..Default::default()
        }
    );
    assert_eq!(hosted.snapshot().await.running_turn, Some(successor));
    assert_eq!(second.dropped.available_permits(), 0);
    assert!(!second.completed.load(Ordering::SeqCst));

    let agents = factory.children.lock().unwrap().as_ref().unwrap().clone();
    bounded(agents.create(
        bruh_agents::ROOT,
        bruh_agents::Create {
            name: "worker".into(),
            provider: None,
            model: None,
            effort: None,
            cwd: hosted.dir.path().into(),
            computer: None,
            tools: None,
        },
    ))
    .await
    .unwrap();
    agents.from_human("worker", "child held").unwrap();
    child.entered().await;
    bruh_tui::link::AgentTable::stop(&*link, "worker").unwrap();
    let request = completed_stop(&mut completed_rx, |r| r.agent == "worker").await;
    assert_eq!(
        request,
        pb::StopRequest {
            conversation_id: hosted.id.clone(),
            agent: "worker".into(),
            ..Default::default()
        }
    );
    child.dropped().await;
    assert!(!child.completed.load(Ordering::SeqCst));
    assert_eq!(
        hosted.snapshot().await.running_turn,
        Some(successor),
        "a named child stop cancelled the root"
    );
    assert_eq!(second.dropped.available_permits(), 0);
    second.release.add_permits(1);
    second.dropped().await;
    assert!(second.completed.load(Ordering::SeqCst));
    let ended = ended_turn(&mut root).await;
    assert!(ended.error.is_empty());
    assert!(
        !stopped(&ended),
        "a late numbered stop cancelled the successor"
    );
    let stops = service.stops.lock().unwrap().clone();
    assert_eq!(
        stops.iter().filter(|r| r.turn == Some(first_turn)).count(),
        2
    );
    assert_eq!(stops.iter().filter(|r| r.agent == "worker").count(), 1);
    drop(root);
    bounded(pumping).await.unwrap();
    hosted.close().await;
}

#[tokio::test]
async fn attached_cancel_maintenance_positively_cancels_held_idle_automatic_naming() {
    let title = Arc::new(ProviderGate::default());
    let provider = Arc::new(ScopedProvider {
        holds: HashMap::new(),
        automatic: Some(title.clone()),
        automatic_calls: AtomicUsize::new(0),
    });
    let factory = Arc::new(ScopedFactory {
        provider: provider.clone(),
        automatic: true,
        with_children: false,
        children: Mutex::new(None),
    });
    let hosted = StopHosted::new(factory).await;
    let (completed, mut completed_rx) = mpsc::unbounded_channel();
    let service = Arc::new(Controlled {
        forward: Some(hosted.client.clone()),
        stop_completed: Some(completed),
        ..Default::default()
    });
    let fixture = controlled(service.clone());
    let (link, mut root, pumping) = attach_pump(&fixture.client, &hosted.id).await;
    hosted.send("first useful question").await;
    let ended = ended_turn(&mut root).await;
    assert!(!stopped(&ended));
    title.entered().await;
    assert_eq!(provider.automatic_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        hosted.snapshot().await.running_turn,
        None,
        "the naming request must be idle maintenance"
    );
    assert_eq!(link.state.lock().unwrap().running_turn, None);
    assert_eq!(title.dropped.available_permits(), 0);
    root.cancel_maintenance();
    let request = bounded(completed_rx.recv()).await.unwrap();
    assert_eq!(
        request,
        pb::StopRequest {
            conversation_id: hosted.id.clone(),
            maintenance_only: Some(true),
            ..Default::default()
        }
    );
    title.dropped().await;
    assert!(
        !title.completed.load(Ordering::SeqCst),
        "maintenance cancellation was a no-op"
    );
    assert_eq!(
        title.release.available_permits(),
        0,
        "the title must be cancelled, not released"
    );
    assert!(hosted.snapshot().await.title.is_empty());
    while let Ok(news) = root.news.try_recv() {
        assert!(
            !matches!(news, News::Root(Change::TurnEnded(_))),
            "idle cancellation invented a conversational turn end"
        );
    }
    hosted
        .send("main input after maintenance cancellation")
        .await;
    let next = started_turn(&mut root).await;
    assert!(next > 0);
    let ended = ended_turn(&mut root).await;
    assert!(ended.error.is_empty() && !stopped(&ended));
    assert!(
        service
            .stops
            .lock()
            .unwrap()
            .iter()
            .all(|r| r.maintenance_only == Some(true) && r.turn.is_none())
    );
    drop(root);
    bounded(pumping).await.unwrap();
    hosted.close().await;
}

struct RejectControlFacts;

impl bruh_core::plugin::SessionPlugin for RejectControlFacts {
    fn on_record(
        &mut self,
        record: &bruh_core::session::SessionRecord,
        _: &mut bruh_core::plugin::SessionCx<'_>,
    ) -> Result<()> {
        if matches!(record, bruh_core::session::SessionRecord::Plugin(record) if record.plugin == "diagnostic")
        {
            bail!("fixture refused control fact");
        }
        Ok(())
    }
}

struct ErrorFactory {
    provider: Arc<dyn Provider>,
    automatic: bool,
    reject_controls: bool,
}

#[async_trait]
impl bruh_web::Factory for ErrorFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        let mut agent = bruh_core::Agent::new(
            self.provider.clone(),
            bruh_core::tool::Registry::new(),
            bruh_core::ToolCtx { cwd },
        )
        .with_automatic_names(self.automatic);
        if self.reject_controls {
            agent = agent.with_plugin("diagnostic", |host| {
                host.on_record(|| RejectControlFacts)?;
                host.command(
                    "reject-control",
                    |_: &str, _: &[bruh_core::session::SessionRecord]| {
                        Ok(bruh_core::plugin::CommandOutput {
                            control: Some(bruh_core::plugin::PluginControl::new(
                                vec![bruh_core::plugin::PluginRecord::new(
                                    "diagnostic",
                                    1,
                                    serde_json::json!({"reject":true}),
                                )],
                                false,
                                "must not commit",
                            )),
                            ..Default::default()
                        })
                    },
                )
            })?;
        }
        Ok(bruh_web::SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(self.provider.clone())
    }
    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        vec![bruh_web::ProviderChoice {
            id: self.provider.id(),
            available: true,
        }]
    }
}

/// The actual journal append succeeds, but a derived metadata update reports a
/// PostCommitError once during idle naming. Core, not this transport fixture,
/// produces the core error notice and still accepts the auxiliary operation.
struct AuxiliaryMetadataStore {
    inner: bruh_session_store::LocalStore,
    reports: Arc<AtomicUsize>,
}

struct AuxiliaryMetadataWriter {
    inner: Box<dyn SessionWriter>,
    reports: Arc<AtomicUsize>,
}

impl SessionWriter for AuxiliaryMetadataWriter {
    fn path(&self) -> &Path {
        self.inner.path()
    }
    fn append_records(&mut self, records: &[bruh_core::session::SessionRecord]) -> Result<()> {
        self.inner.append_records(records)?;
        if records
            .iter()
            .any(|r| matches!(r, bruh_core::session::SessionRecord::Auxiliary(_)))
            && self.reports.fetch_add(1, Ordering::SeqCst) == 0
        {
            return Err(
                bruh_core::session::PostCommitError("idle metadata fixture error".into()).into(),
            );
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.inner.sync()
    }
}

impl AuxiliaryMetadataStore {
    fn wrap(&self, inner: Box<dyn SessionWriter>) -> Box<dyn SessionWriter> {
        Box::new(AuxiliaryMetadataWriter {
            inner,
            reports: self.reports.clone(),
        })
    }
}

impl SessionStore for AuxiliaryMetadataStore {
    fn create(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        Ok(self.wrap(self.inner.create(path, meta)?))
    }
    fn open(&self, path: &Path) -> Result<Box<dyn SessionWriter>> {
        Ok(self.wrap(self.inner.open(path)?))
    }
    fn load(&self, path: &Path) -> Result<Loaded> {
        self.inner.load(path)
    }
    fn list(&self, query: &SessionQuery) -> Result<SessionPage> {
        self.inner.list(query)
    }
    fn metadata(&self, path: &Path) -> Result<SessionInfo> {
        self.inner.metadata(path)
    }
    fn automatic_name_state(
        &self,
        path: &Path,
    ) -> Result<Option<bruh_core::session_store::AutoNameState>> {
        self.inner.automatic_name_state(path)
    }
    fn claim_automatic_name(
        &self,
        path: &Path,
        revision: u64,
        through: u64,
    ) -> Result<Option<bruh_core::session_store::AutoNameState>> {
        self.inner.claim_automatic_name(path, revision, through)
    }
    fn save_automatic_name(
        &self,
        path: &Path,
        revision: u64,
        through: u64,
        name: &str,
    ) -> Result<Option<SessionInfo>> {
        self.inner
            .save_automatic_name(path, revision, through, name)
    }
    fn rename(&self, path: &Path, revision: u64, name: Option<&str>) -> Result<SessionInfo> {
        self.inner.rename(path, revision, name)
    }
    fn reconcile(&self) -> Result<Vec<String>> {
        self.inner.reconcile()
    }
}

async fn expect_core_error(root: &mut Root, needle: &str) -> String {
    bounded(async {
        loop {
            match root.news.recv().await.unwrap() {
                News::Root(Change::Notice(notice)) if notice.core_error => {
                    assert!(
                        notice.text.contains(needle),
                        "unexpected core diagnostic: {}",
                        notice.text
                    );
                    return notice.text;
                }
                News::Root(Change::Notice(notice)) if notice.text.contains(needle) => {
                    panic!(
                        "core error was downgraded to an informational notice: {}",
                        notice.text
                    );
                }
                News::Root(Change::TurnEnded(ended)) => {
                    panic!("core diagnostic was lost until a turn end: {ended:?}")
                }
                _ => {}
            }
        }
    })
    .await
}

async fn finish_without_error_event(root: &mut Root) -> pb::TurnEnded {
    bounded(async {
        loop {
            match root.news.recv().await.unwrap() {
                News::Root(Change::Notice(notice)) if notice.core_error => {
                    panic!("unexpected or duplicate core diagnostic: {}", notice.text)
                }
                News::Root(Change::TurnEnded(ended)) => return *ended,
                _ => {}
            }
        }
    })
    .await
}

#[tokio::test]
async fn rejected_plugin_control_during_a_successful_held_turn_forwards_exact_core_error_once() {
    let held = Arc::new(ProviderGate::default());
    let provider = Arc::new(ScopedProvider {
        holds: HashMap::from([("successful held turn".into(), held.clone())]),
        automatic: None,
        automatic_calls: AtomicUsize::new(0),
    });
    let hosted = StopHosted::new(Arc::new(ErrorFactory {
        provider,
        automatic: false,
        reject_controls: true,
    }))
    .await;
    let (link, mut root, pumping) = attach_pump(&hosted.client, &hosted.id).await;
    hosted.send("successful held turn").await;
    held.entered().await;
    let turn = started_turn(&mut root).await;
    bounded(hosted.client.send(pb::SendRequest {
        conversation_id: hosted.id.clone(),
        text: ":reject-control".into(),
        command_only: Some(true),
        ..Default::default()
    }))
    .await
    .unwrap();
    let error = expect_core_error(&mut root, "fixture refused control fact").await;
    assert_eq!(
        error,
        "control rejected: plugin `diagnostic` record handler failed: fixture refused control fact"
    );
    assert_eq!(link.state.lock().unwrap().running_turn, Some(turn));
    assert_eq!(held.release.available_permits(), 0);
    assert!(!held.completed.load(Ordering::SeqCst));
    assert_eq!(
        held.dropped.available_permits(),
        0,
        "the diagnostic must not end its owning turn"
    );
    held.release.add_permits(1);
    let ended = finish_without_error_event(&mut root).await;
    assert!(
        ended.error.is_empty(),
        "the isolated core error must not be printed again by the turn footer"
    );
    assert!(!stopped(&ended));
    assert!(held.completed.load(Ordering::SeqCst));
    drop(root);
    bounded(pumping).await.unwrap();
    hosted.close().await;
}

#[tokio::test]
async fn idle_automatic_name_core_error_is_preserved_without_a_later_turn_end() {
    let title = Arc::new(ProviderGate::default());
    let provider = Arc::new(ScopedProvider {
        holds: HashMap::new(),
        automatic: Some(title.clone()),
        automatic_calls: AtomicUsize::new(0),
    });
    let reports = Arc::new(AtomicUsize::new(0));
    let report_count = reports.clone();
    let hosted = StopHosted::with_store(
        Arc::new(ErrorFactory {
            provider,
            automatic: true,
            reject_controls: false,
        }),
        move |path| {
            Arc::new(AuxiliaryMetadataStore {
                inner: bruh_session_store::LocalStore::new(path).unwrap(),
                reports: report_count,
            })
        },
    )
    .await;
    let (link, mut root, pumping) = attach_pump(&hosted.client, &hosted.id).await;
    hosted
        .send("first useful answer before idle metadata")
        .await;
    let ended = finish_without_error_event(&mut root).await;
    assert!(ended.error.is_empty() && !stopped(&ended));
    title.entered().await;
    assert_eq!(link.state.lock().unwrap().running_turn, None);
    assert_eq!(hosted.snapshot().await.running_turn, None);
    title.release.add_permits(1);
    let error = expect_core_error(&mut root, "idle metadata fixture error").await;
    assert_eq!(
        error,
        "journal committed; derived metadata update failed: idle metadata fixture error"
    );
    bounded(async {
        loop {
            match root.news.recv().await.unwrap() {
                News::Root(Change::Status(status))
                    if status
                        .last_step_usage
                        .as_option()
                        .is_some_and(|usage| usage.auxiliary) =>
                {
                    break;
                }
                News::Root(Change::TurnEnded(ended)) => {
                    panic!("idle maintenance manufactured a turn footer: {ended:?}")
                }
                News::Root(Change::Notice(notice)) if notice.core_error => {
                    panic!("idle diagnostic printed twice: {}", notice.text)
                }
                _ => {}
            }
        }
    })
    .await;
    assert_eq!(reports.load(Ordering::SeqCst), 1);
    assert_eq!(link.state.lock().unwrap().running_turn, None);
    assert_eq!(hosted.snapshot().await.running_turn, None);
    // This next successful turn is an ordered boundary: idle maintenance has
    // no Ended carrying its error later. started_turn rejects any stray Ended.
    hosted
        .send("continued after idle metadata diagnostic")
        .await;
    started_turn(&mut root).await;
    let ended = finish_without_error_event(&mut root).await;
    assert!(ended.error.is_empty() && !stopped(&ended));
    drop(root);
    bounded(pumping).await.unwrap();
    hosted.close().await;
}

#[tokio::test]
async fn terminal_provider_failure_is_reported_only_by_ended_not_a_duplicate_error_event() {
    let provider = Arc::new(bruh_core::mock::Mock::new(
        serde_json::from_value(serde_json::json!({
            "steps": [
                {"error":"terminal fixture failure", "retryable":false},
                {"text":"next turn succeeded"}
            ]
        }))
        .unwrap(),
    ));
    let hosted = StopHosted::new(Arc::new(ErrorFactory {
        provider,
        automatic: false,
        reject_controls: false,
    }))
    .await;
    let (_link, mut root, pumping) = attach_pump(&hosted.client, &hosted.id).await;
    hosted.send("fail this request").await;
    let mut failed_footers = 0;
    for first in [true, false] {
        if !first {
            hosted.send("recover on the next request").await;
        }
        let ended = bounded(async {
            loop {
                match root.news.recv().await.unwrap() {
                    News::Root(Change::TurnEnded(ended)) => break ended,
                    News::Root(Change::Notice(notice)) if notice.core_error => {
                        panic!(
                            "terminal error would be printed before and again by its turn end: {}",
                            notice.text
                        )
                    }
                    News::Root(Change::Notice(notice))
                        if notice.text.contains("terminal fixture failure") =>
                    {
                        panic!("terminal error was duplicated as a notice: {}", notice.text)
                    }
                    _ => {}
                }
            }
        })
        .await;
        if first {
            assert!(ended.error.contains("terminal fixture failure"));
            failed_footers += 1;
        } else {
            assert!(ended.error.is_empty());
        }
        assert!(!stopped(&ended));
    }
    assert_eq!(failed_footers, 1);
    drop(root);
    bounded(pumping).await.unwrap();
    hosted.close().await;
}

#[tokio::test]
async fn watch_secrets_updates_state_and_secret_control_forwards_rpcs() {
    use bruh_tui::SecretControl as _;

    let service = Arc::new(Controlled::default());
    let watch_tx = service.watch_channel();
    let initial_snapshot = pb::Snapshot {
        agents: vec![agent(bruh_agents::ROOT, 1, &[], 0)],
        secrets: pb::SecretState {
            vaults: vec![pb::VaultStatusInfo {
                id: "bw".into(),
                kind: "bitwarden".into(),
                state: pb::VaultState::VAULT_STATE_LOCKED.into(),
                reason: "locked".into(),
                can_unlock_interactive: true,
                ..Default::default()
            }],
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    watch_tx
        .send(Ok(snapshot_message(initial_snapshot)))
        .unwrap();

    let socket = controlled(service.clone());
    let mut stream = open(&socket.client, "conversation").await;
    let snap = next_snapshot(&mut stream).await;
    let initial_state = State::from_snapshot(&snap).unwrap();
    let (link, root, elsewhere, mut recoveries) = make_link(socket.client.clone(), "conversation");
    *link.state.lock().unwrap() = initial_state;
    link.state.lock().unwrap().id = "conversation".into();

    assert_eq!(link.state().vaults.len(), 1);
    assert_eq!(link.state().default_ttl_secs, None);
    assert_eq!(
        link.state().vaults[0].state.as_known(),
        Some(pb::VaultState::VAULT_STATE_LOCKED)
    );

    let mut sub = link.subscribe();
    let (task_tx, _task_rx) = mpsc::unbounded_channel();
    let pump_link = link.clone();
    let pumping = tokio::spawn(async move { pump(pump_link, stream, elsewhere, task_tx).await });

    // Send Update::Secrets over Watch with an unlocked vault, pending approval, and active lease.
    watch_tx
        .send(Ok(pb::WatchResponse {
            update: Some(Update::Secrets(Box::new(pb::SecretState {
                vaults: vec![pb::VaultStatusInfo {
                    id: "bw".into(),
                    kind: "bitwarden".into(),
                    state: pb::VaultState::VAULT_STATE_UNLOCKED.into(),
                    ..Default::default()
                }],
                pending_requests: vec![pb::SecretRequestInfo {
                    id: "req-1".into(),
                    created_at_ms: 42,
                    kind: Some(pb::__buffa::oneof::secret_request_info::Kind::Approval(
                        Box::new(pb::SecretApprovalInfo {
                            agent: "root".into(),
                            target: pb::SecretTargetInfo {
                                kind: Some(pb::__buffa::oneof::secret_target_info::Kind::Tool(
                                    Box::new(pb::SecretToolTarget {
                                        name: "bash".into(),
                                        summary: "curl".into(),
                                        ..Default::default()
                                    }),
                                )),
                                ..Default::default()
                            }
                            .into(),
                            items: vec![pb::SecretApprovalItemInfo {
                                vault: "bw".into(),
                                item_id: "item-1".into(),
                                item_name: "GitHub".into(),
                                item_kind: pb::SecretItemKind::SECRET_ITEM_KIND_LOGIN.into(),
                                fields: vec!["password".into()],
                                origin_match:
                                    pb::SecretOriginMatch::SECRET_ORIGIN_MATCH_EXTERNAL_TOOL.into(),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    )),
                    ..Default::default()
                }],
                active_leases: vec![pb::SecretLeaseInfo {
                    id: "lease-1".into(),
                    agent: "root".into(),
                    vault: "bw".into(),
                    item_id: "item-1".into(),
                    item_name: "GitHub".into(),
                    target_label: "Tool · bash".into(),
                    fields: vec!["password".into()],
                    expires_in_secs: 299,
                    ..Default::default()
                }],
                default_ttl_secs: Some(900),
                ..Default::default()
            }))),
            ..Default::default()
        }))
        .unwrap();

    bounded(sub.changed()).await.unwrap();
    let state = link.state();
    assert_eq!(state.default_ttl_secs, Some(900));
    assert_eq!(
        state.vaults[0].state.as_known(),
        Some(pb::VaultState::VAULT_STATE_UNLOCKED)
    );
    assert_eq!(state.pending_requests.len(), 1);
    assert_eq!(state.pending_requests[0].id, "req-1");
    assert_eq!(state.active_leases.len(), 1);
    assert_eq!(state.active_leases[0].id, "lease-1");

    // Verify all 5 SecretControl methods forward over gRPC!
    link.resolve(pb::ResolveSecretRequestRequest {
        request_id: "req-1".into(),
        decision: pb::SecretDecision::SECRET_DECISION_APPROVE_LEASE.into(),
        ttl_secs: Some(60),
        ..Default::default()
    })
    .await
    .unwrap();
    link.unlock("bw", Some(zeroize::Zeroizing::new("master-pw".into())))
        .await
        .unwrap();
    link.sync("bw").await.unwrap();
    link.lock("bw").await.unwrap();
    link.revoke(Some("lease-1")).await.unwrap();

    {
        let resolved = service.resolve_secret_requests.lock().unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].conversation_id, "conversation");
        assert_eq!(resolved[0].request_id, "req-1");
        assert_eq!(
            resolved[0].decision.as_known(),
            Some(pb::SecretDecision::SECRET_DECISION_APPROVE_LEASE)
        );
        assert_eq!(resolved[0].ttl_secs, Some(60));
    }
    {
        let unlocked = service.unlock_vault_requests.lock().unwrap();
        assert_eq!(unlocked.len(), 1);
        assert_eq!(unlocked[0].vault, "bw");
        assert_eq!(unlocked[0].password, "master-pw");
    }
    assert_eq!(service.sync_vault_requests.lock().unwrap()[0].vault, "bw");
    assert_eq!(service.lock_vault_requests.lock().unwrap()[0].vault, "bw");
    assert_eq!(
        service.revoke_secret_lease_requests.lock().unwrap()[0].lease_id,
        "lease-1"
    );

    // Snapshot replacement also updates SecretState and notifies subscribers.
    sub.borrow_and_update();
    watch_tx
        .send(Ok(snapshot_message(pb::Snapshot {
            agents: vec![agent(bruh_agents::ROOT, 1, &[], 0)],
            secrets: pb::SecretState {
                vaults: vec![pb::VaultStatusInfo {
                    id: "bw".into(),
                    kind: "bitwarden".into(),
                    state: pb::VaultState::VAULT_STATE_LOCKED.into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })))
        .unwrap();
    let mut rec = bounded(recoveries.recv()).await.unwrap();
    rec.applied.take().unwrap().send(()).unwrap();
    assert!(sub.has_changed().unwrap());
    assert_eq!(
        link.state().vaults[0].state.as_known(),
        Some(pb::VaultState::VAULT_STATE_LOCKED)
    );

    drop(watch_tx);
    drop(root);
    bounded(pumping).await.unwrap();
}

#[tokio::test]
async fn pinned_browser_input_and_handback_keep_the_original_conversation() {
    use bruh_tui::BrowserView as _;

    let service = Arc::new(Controlled::default());
    let socket = controlled(service.clone());
    let (link, _root, _elsewhere, _recoveries) = make_link(socket.client.clone(), "shown");
    let pinned = Arc::new(BrowserLink {
        link: link.clone(),
        conversation: None,
    })
    .pin();
    link.state.lock().unwrap().id = "different-conversation".into();

    let events = vec![pb::BrowserInputEvent {
        kind: Some(pb::browser_input_event::Kind::Text("hello".into())),
        ..Default::default()
    }];
    pinned.input("worker", events.clone()).await.unwrap();
    pinned.release_control("worker").await.unwrap();

    assert_eq!(
        service.browser_inputs.lock().unwrap().as_slice(),
        &[pb::BrowserInputRequest {
            conversation_id: "shown".into(),
            agent: "worker".into(),
            events,
            ..Default::default()
        }]
    );
    assert_eq!(
        service.browser_controls.lock().unwrap().as_slice(),
        &[pb::ControlBrowserRequest {
            conversation_id: "shown".into(),
            agent: "worker".into(),
            action: pb::BrowserControlAction::BROWSER_CONTROL_ACTION_RELEASE.into(),
            ..Default::default()
        }]
    );
}

#[tokio::test]
async fn watch_keeps_mcp_servers_current_and_mcp_control_forwards_rpcs() {
    use bruh_tui::McpControl as _;

    let service = Arc::new(Controlled::default());
    let watch_tx = service.watch_channel();
    let server = |generation, state: pb::McpServerState, detail: &str| pb::McpServer {
        id: "files".into(),
        generation,
        tools: 3,
        state: state.into(),
        detail: detail.into(),
        transport: "HTTP".into(),
        endpoint: Some("https://files.example/mcp".into()),
        ..Default::default()
    };
    watch_tx
        .send(Ok(snapshot_message(pb::Snapshot {
            agents: vec![agent(bruh_agents::ROOT, 1, &[], 0)],
            mcp: pb::McpServerList {
                servers: vec![server(
                    1,
                    pb::McpServerState::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED,
                    "sign in",
                )],
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })))
        .unwrap();
    let socket = controlled(service.clone());
    let mut stream = open(&socket.client, "conversation").await;
    let snap = next_snapshot(&mut stream).await;
    let (link, root, elsewhere, _recoveries) = make_link(socket.client.clone(), "conversation");
    *link.state.lock().unwrap() = State::from_snapshot(&snap).unwrap();
    link.state.lock().unwrap().id = "conversation".into();
    let shown = link.mcp();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].tools, 3);
    assert_eq!(
        shown[0].state.as_known(),
        Some(pb::McpServerState::MCP_SERVER_STATE_AUTHORIZATION_REQUIRED)
    );
    assert_eq!(shown[0].detail, "sign in");

    let (task_tx, _task_rx) = mpsc::unbounded_channel();
    let pump_link = link.clone();
    let pumping = tokio::spawn(async move { pump(pump_link, stream, elsewhere, task_tx).await });
    watch_tx
        .send(Ok(pb::WatchResponse {
            update: Some(Update::Mcp(Box::new(pb::McpServerList {
                servers: vec![server(
                    2,
                    pb::McpServerState::MCP_SERVER_STATE_AUTHORIZING,
                    "",
                )],
                ..Default::default()
            }))),
            ..Default::default()
        }))
        .unwrap();
    bounded(async {
        while link.mcp()[0].generation != 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        link.mcp()[0].state.as_known(),
        Some(pb::McpServerState::MCP_SERVER_STATE_AUTHORIZING)
    );
    assert_eq!(link.mcp()[0].detail, "");

    link.action("files".into(), 2, pb::McpAction::MCP_ACTION_RECONNECT)
        .await
        .unwrap();
    link.action("files".into(), 2, pb::McpAction::MCP_ACTION_DISABLE)
        .await
        .unwrap();
    // A link the daemon no longer shows is not opened.
    let stale = link
        .open_authorization("files".into(), 2, "https://login.example/old".into())
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("no longer current"));
    {
        let requests = service.mcp_requests.lock().unwrap();
        let sent: Vec<_> = requests
            .iter()
            .map(|r| {
                (
                    r.conversation_id.as_str(),
                    r.server_id.as_str(),
                    r.generation,
                    r.action.as_known(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            vec![
                (
                    "conversation",
                    "files",
                    2,
                    Some(pb::McpAction::MCP_ACTION_RECONNECT)
                ),
                (
                    "conversation",
                    "files",
                    2,
                    Some(pb::McpAction::MCP_ACTION_DISABLE)
                ),
            ]
        );
    }

    drop(watch_tx);
    drop(root);
    bounded(pumping).await.unwrap();
}
