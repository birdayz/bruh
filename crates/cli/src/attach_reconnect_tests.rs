//! The attached terminal losing its daemon and getting it back.
//!
//! A scripted `BruhService` that can be killed and started again on the same
//! socket, so every way the connection fails — a broken stream, a restart, a
//! daemon gone silent, one that refuses or never answers — is a test away,
//! with no real daemon or terminal involved.

use super::*;
use async_trait::async_trait;
use bruh_core::provider::Provider;
use bruh_proto::service::{BruhService, BruhServiceExt as _};
use bruh_tui::link::{
    ActionKind, AgentTable as _, CommandSource as _, Connection as _, Queue as _, action,
};
use connectrpc::{RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream};
use futures_util::StreamExt as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const DEADLINE: Duration = Duration::from_secs(60);

type WatchTx = mpsc::UnboundedSender<Result<pb::WatchResponse, ConnectError>>;
type WatchRx = mpsc::UnboundedReceiver<Result<pb::WatchResponse, ConnectError>>;

#[track_caller]
fn bounded<T>(
    future: impl std::future::Future<Output = T>,
) -> impl std::future::Future<Output = T> {
    let at = std::panic::Location::caller();
    async move {
        tokio::time::timeout(DEADLINE, future)
            .await
            .unwrap_or_else(|_| panic!("made no progress at {at}"))
    }
}

/// What one Watch call does.
enum Plan {
    /// Streams what the test sends, for as long as it keeps the sender.
    Stream(WatchRx),
    /// Fails before any snapshot, as a daemon that cannot open it does.
    Fail(ConnectError),
}

/// A daemon that does what each test scripts and records what it was asked.
#[derive(Default)]
struct Fake {
    watches: Mutex<VecDeque<Plan>>,
    creates: Mutex<VecDeque<Result<String, ConnectError>>>,
    pages: Mutex<VecDeque<Result<pb::GetTranscriptResponse, ConnectError>>>,
    /// The next GetTranscript waits for this.
    page_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Sends are never answered.
    hang_sends: AtomicBool,
    /// The update sequence a Send says it published.
    send_seq: Mutex<Option<u64>>,
    watched: Mutex<Vec<String>>,
    created: Mutex<Vec<pb::CreateConversationRequest>>,
    sends: Mutex<Vec<pb::SendRequest>>,
    stops: Mutex<Vec<pb::StopRequest>>,
    actions: Mutex<Vec<pb::RunActionRequest>>,
    compacts: AtomicUsize,
    deletes: AtomicUsize,
}

impl Fake {
    fn stream(&self) -> WatchTx {
        let (tx, rx) = mpsc::unbounded_channel();
        self.watches.lock().unwrap().push_back(Plan::Stream(rx));
        tx
    }

    /// A Watch whose first message is `snapshot`.
    fn serving(&self, snapshot: pb::Snapshot) -> WatchTx {
        let tx = self.stream();
        tx.send(Ok(snapshot_message(snapshot))).unwrap();
        tx
    }

    fn fail_watch(&self, error: ConnectError) {
        self.watches.lock().unwrap().push_back(Plan::Fail(error));
    }

    fn create(&self, result: Result<&str, ConnectError>) {
        self.creates
            .lock()
            .unwrap()
            .push_back(result.map(str::to_owned));
    }

    /// Nothing that changes the conversation reached this daemon.
    fn untouched(&self) {
        assert!(self.sends.lock().unwrap().is_empty(), "a message was sent");
        assert!(self.stops.lock().unwrap().is_empty(), "a stop was sent");
        assert!(
            self.actions.lock().unwrap().is_empty(),
            "an action was sent"
        );
        assert_eq!(
            self.compacts.load(Ordering::SeqCst),
            0,
            "compaction was sent"
        );
        assert_eq!(
            self.deletes.load(Ordering::SeqCst),
            0,
            "a deletion was sent"
        );
    }
}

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
impl BruhService for Fake {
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
        get_model_info(GetModelInfoRequest) -> GetModelInfoResponse,
        get_provider_quota(GetProviderQuotaRequest) -> GetProviderQuotaResponse,
        list_conversations(ListConversationsRequest) -> ListConversationsResponse,
        fork_conversation(ForkConversationRequest) -> ForkConversationResponse,
        rename_conversation(RenameConversationRequest) -> RenameConversationResponse,
        configure(ConfigureRequest) -> ConfigureResponse,
        open_browser(OpenBrowserRequest) -> OpenBrowserResponse,
        start_browser_stream(StartBrowserStreamRequest) -> StartBrowserStreamResponse,
        answer_browser_stream(AnswerBrowserStreamRequest) -> AnswerBrowserStreamResponse,
        switch_browser_stream(SwitchBrowserStreamRequest) -> SwitchBrowserStreamResponse,
        stop_browser_stream(StopBrowserStreamRequest) -> StopBrowserStreamResponse,
        control_browser(ControlBrowserRequest) -> ControlBrowserResponse,
        browser_input(BrowserInputRequest) -> BrowserInputResponse,
        get_browser_frame(GetBrowserFrameRequest) -> GetBrowserFrameResponse,
        send_session_message(SendSessionMessageRequest) -> SendSessionMessageResponse,
        wait_session_message(WaitSessionMessageRequest) -> WaitSessionMessageResponse,
        validate_session_message_source(ValidateSessionMessageSourceRequest) -> ValidateSessionMessageSourceResponse,
        authorize_session_message(AuthorizeSessionMessageRequest) -> AuthorizeSessionMessageResponse,
        resolve_secret_request(ResolveSecretRequestRequest) -> ResolveSecretRequestResponse,
        unlock_vault(UnlockVaultRequest) -> UnlockVaultResponse,
        lock_vault(LockVaultRequest) -> LockVaultResponse,
        sync_vault(SyncVaultRequest) -> SyncVaultResponse,
        revoke_secret_lease(RevokeSecretLeaseRequest) -> RevokeSecretLeaseResponse,
        run_mcp_action(RunMcpActionRequest) -> RunMcpActionResponse,
        save_mcp_server(SaveMcpServerRequest) -> SaveMcpServerResponse,
        remove_mcp_server(RemoveMcpServerRequest) -> RemoveMcpServerResponse,
        save_mcp_settings(SaveMcpSettingsRequest) -> SaveMcpSettingsResponse,
    }

    async fn create_conversation(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::CreateConversationRequest>,
    ) -> ServiceResult<pb::CreateConversationResponse> {
        self.created
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        let planned = self.creates.lock().unwrap().pop_front();
        match planned {
            Some(Ok(id)) => Response::ok(pb::CreateConversationResponse {
                id,
                ..Default::default()
            }),
            Some(Err(error)) => Err(error),
            None => Err(ConnectError::internal("unplanned CreateConversation")),
        }
    }

    async fn watch(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::WatchRequest>,
    ) -> ServiceResult<ServiceStream<pb::WatchResponse>> {
        self.watched
            .lock()
            .unwrap()
            .push(request.conversation_id.to_string());
        let plan = self.watches.lock().unwrap().pop_front();
        match plan {
            Some(Plan::Stream(rx)) => Response::stream_ok(
                futures_util::stream::unfold(rx, |mut rx| async move {
                    let message = rx.recv().await?;
                    Some((message, rx))
                })
                .boxed(),
            ),
            Some(Plan::Fail(error)) => {
                Response::stream_ok(futures_util::stream::once(async move { Err(error) }).boxed())
            }
            None => Err(ConnectError::internal("unplanned Watch")),
        }
    }

    async fn get_transcript(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::GetTranscriptRequest>,
    ) -> ServiceResult<pb::GetTranscriptResponse> {
        let gate = self.page_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        let planned = self.pages.lock().unwrap().pop_front();
        match planned {
            Some(Ok(page)) => Response::ok(page),
            Some(Err(error)) => Err(error),
            None => Err(ConnectError::internal("unplanned GetTranscript")),
        }
    }

    async fn send(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::SendRequest>,
    ) -> ServiceResult<pb::SendResponse> {
        self.sends.lock().unwrap().push(request.to_owned_message());
        if self.hang_sends.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Response::ok(pb::SendResponse {
            watch_seq: *self.send_seq.lock().unwrap(),
            ..Default::default()
        })
    }

    async fn stop(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::StopRequest>,
    ) -> ServiceResult<pb::StopResponse> {
        self.stops.lock().unwrap().push(request.to_owned_message());
        Response::ok(pb::StopResponse::default())
    }

    async fn run_action(
        &self,
        _: RequestContext,
        request: ServiceRequest<'_, pb::RunActionRequest>,
    ) -> ServiceResult<pb::RunActionResponse> {
        self.actions
            .lock()
            .unwrap()
            .push(request.to_owned_message());
        Response::ok(pb::RunActionResponse::default())
    }

    async fn compact(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::CompactRequest>,
    ) -> ServiceResult<pb::CompactResponse> {
        self.compacts.fetch_add(1, Ordering::SeqCst);
        Response::ok(pb::CompactResponse::default())
    }

    async fn delete_agent(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::DeleteAgentRequest>,
    ) -> ServiceResult<pb::DeleteAgentResponse> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Response::ok(pb::DeleteAgentResponse::default())
    }
    async fn force_switch(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::ForceSwitchRequest>,
    ) -> ServiceResult<pb::ForceSwitchResponse> {
        Response::ok(pb::ForceSwitchResponse::default())
    }
    async fn switch_session(
        &self,
        _: RequestContext,
        _: ServiceRequest<'_, pb::SwitchSessionRequest>,
    ) -> ServiceResult<pb::SwitchSessionResponse> {
        Err(ConnectError::unimplemented("switch_session"))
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
}

/// A fake daemon serving on a socket until killed, as a crash or restart
/// kills a real one: its listener and every connection go at once.
struct Daemon(Option<tokio::task::JoinHandle<Result<()>>>);

impl Daemon {
    fn serve(socket: &Path, fake: Arc<Fake>) -> Self {
        let listener = bruh_web::socket::bind(socket).unwrap();
        let service = connectrpc::ConnectRpcService::new(fake.register(connectrpc::Router::new()));
        Daemon(Some(tokio::spawn(bruh_web::socket::serve_unix(
            listener,
            service,
            std::future::pending(),
        ))))
    }

    async fn kill(mut self) {
        let job = self.0.take().unwrap();
        job.abort();
        let _ = job.await;
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            job.abort();
        }
    }
}

fn quick() -> Timing {
    Timing {
        stall: Duration::from_secs(600),
        call: Duration::from_secs(10),
        attempt: Duration::from_secs(10),
        backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(100),
    }
}

fn message(text: &str) -> pb::Entry {
    pb::Entry {
        kind: Some(pb::__buffa::oneof::entry::Kind::Message(Box::new(
            pb::Message {
                role: pb::message::Role::ROLE_ASSISTANT.into(),
                text: text.into(),
                ..Default::default()
            },
        ))),
        ..Default::default()
    }
}

/// The root of a conversation in `/project`, its transcript named `epoch`.
fn snapshot(
    epoch: u64,
    history: &[&str],
    running: Option<u64>,
    journal: Option<&str>,
) -> pb::Snapshot {
    pb::Snapshot {
        running_turn: running,
        session_path: journal.map(Into::into),
        agents: vec![pb::Agent {
            status: pb::AgentStatus {
                name: bruh_agents::ROOT.into(),
                cwd: "/project".into(),
                model: "remembered-model".into(),
                effort: "high".into(),
                provider: bruh_web::provider_identity::to_proto(&ProviderId::default_instance(
                    "openai-compat",
                ))
                .into(),
                ..Default::default()
            }
            .into(),
            transcript: history.iter().map(|text| message(text)).collect(),
            transcript_epoch: epoch,
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn snapshot_message(snapshot: pb::Snapshot) -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Snapshot(Box::new(snapshot))),
        ..Default::default()
    }
}

fn ended() -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Agent(Box::new(pb::AgentUpdate {
            agent: bruh_agents::ROOT.into(),
            change: Some(Change::TurnEnded(Box::default())),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

fn heartbeat() -> pb::WatchResponse {
    pb::WatchResponse {
        update: Some(Update::Heartbeat(Box::default())),
        ..Default::default()
    }
}

/// A terminal attached to the fake: the adapter and its pump, with the
/// terminal's side of the root and recovery barrier held by the test.
struct Attached {
    link: Arc<Link>,
    root: Root,
    recoveries: mpsc::UnboundedReceiver<bruh_tui::link::Recovery>,
    connection: watch::Receiver<ConnectionState>,
    /// How much of the link's connection log `until` has read.
    logged: usize,
    pump: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
    socket: PathBuf,
}

impl Attached {
    /// Attach to `fake`, whose first planned Watch is the initial snapshot.
    async fn to(fake: Arc<Fake>, timing: Timing) -> (Self, Daemon) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/daemon.sock");
        let daemon = Daemon::serve(&socket, fake);
        let attached = Self::watching(dir, socket, "conversation", timing).await;
        (attached, daemon)
    }

    /// Attach to conversation `id` of whatever serves `socket`.
    async fn watching(dir: tempfile::TempDir, socket: PathBuf, id: &str, timing: Timing) -> Self {
        let client = Channel::unix(&socket).client();
        let stream = bounded(client.watch(pb::WatchRequest {
            conversation_id: id.into(),
            ..Default::default()
        }))
        .await
        .unwrap();
        let (root, elsewhere) = Root::elsewhere();
        let (recoveries, recovery_rx) = mpsc::unbounded_channel();
        let link = Arc::new(
            Link::new(
                client,
                id.into(),
                State::default(),
                elsewhere.news.clone(),
                recoveries,
            )
            .timed(timing)
            .reopening(Reopen {
                options: Some(pb::ConversationOptions {
                    profile: pb::ConversationProfile::Terminal.into(),
                    model: "startup-flag-model".into(),
                    no_skills: true,
                    ..Default::default()
                }),
            }),
        );
        let connection = bruh_tui::link::Connection::subscribe(&*link);
        let (tasks, _) = mpsc::unbounded_channel();
        let pump = tokio::spawn(pump(link.clone(), stream, elsewhere, tasks));
        let mut attached = Attached {
            link,
            root,
            recoveries: recovery_rx,
            connection,
            logged: 0,
            pump,
            _dir: dir,
            socket,
        };
        attached.shown().await;
        attached
    }

    /// The next replacement, acknowledged as the terminal does once drawn.
    async fn shown(&mut self) -> bruh_tui::link::Recovery {
        let mut recovery = bounded(self.recoveries.recv()).await.unwrap();
        recovery.applied.take().unwrap().send(()).unwrap();
        recovery
    }

    /// The first state since the last one returned that is `wanted`, from
    /// every state the link was set to: an outage the pump got through before
    /// this thread looked still counts. Otherwise the current state.
    /// The first state since the last one returned that is `wanted`, from
    /// every state the link was set to: an outage the pump got through before
    /// this thread looked still counts. Otherwise the current state.
    async fn until(&mut self, mut wanted: impl FnMut(&ConnectionState) -> bool) -> ConnectionState {
        bounded(async {
            loop {
                let pending = {
                    let log = self.link.connection_log.lock().unwrap();
                    let found = log[self.logged..]
                        .iter()
                        .position(&mut wanted)
                        .map(|at| (self.logged + at + 1, log[self.logged + at].clone()));
                    found.ok_or(log.len())
                };
                match pending {
                    Ok((next, state)) => {
                        self.logged = next;
                        return state;
                    }
                    Err(len) => {
                        // Seen: `changed` then waits for the next one.
                        let current = self.connection.borrow_and_update().clone();
                        // Nothing set yet: the state the link started in.
                        if len == 0 && wanted(&current) {
                            return current;
                        }
                        self.logged = len;
                    }
                }
                self.connection.changed().await.unwrap();
            }
        })
        .await
    }

    async fn offline(&mut self) -> ConnectionState {
        self.until(|state| !state.is_connected()).await
    }

    /// Everything the terminal was told, without waiting.
    fn news(&mut self) -> Vec<News> {
        std::iter::from_fn(|| self.root.news.try_recv().ok()).collect()
    }

    fn notices(&mut self) -> Vec<(String, String)> {
        self.news()
            .into_iter()
            .filter_map(|news| match news {
                News::Root(Change::Notice(notice)) => Some((
                    notice.source.unwrap_or_else(|| "daemon".into()),
                    notice.text,
                )),
                _ => None,
            })
            .collect()
    }

    /// Let go of the root as the terminal does on exit; the pump must follow.
    async fn detach(self) {
        let Attached { root, pump, .. } = self;
        drop(root);
        bounded(pump).await.unwrap();
    }
}

fn reason(state: &ConnectionState) -> &str {
    match state {
        ConnectionState::Connected => "",
        ConnectionState::Reconnecting { error, .. } | ConnectionState::Lost { error, .. } => error,
    }
}

#[test]
fn backoff_starts_at_once_doubles_and_is_capped() {
    let timing = Timing::default();
    let pauses: Vec<_> = (0..9).map(|attempts| timing.backoff(attempts)).collect();
    assert_eq!(pauses[0], Duration::ZERO);
    assert_eq!(pauses[1], Duration::from_millis(250));
    assert_eq!(pauses[2], Duration::from_millis(500));
    assert_eq!(pauses[3], Duration::from_secs(1));
    assert_eq!(pauses[6], Duration::from_secs(8));
    assert_eq!(pauses[7], Duration::from_secs(10));
    assert_eq!(timing.backoff(u32::MAX), Duration::from_secs(10));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_daemon_reopens_the_journal_as_it_was_built_and_shows_it_again() {
    let first = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let _old = first.serving(snapshot(7, &["asked", "answered"], Some(3), Some(journal)));
    let (mut attached, daemon) = Attached::to(first.clone(), quick()).await;
    let socket = attached.socket.clone();
    daemon.kill().await;

    // While it is down, every attempt fails and is counted; the terminal is
    // told why.
    let down = attached
        .until(|state| matches!(state, ConnectionState::Reconnecting { attempts, .. } if *attempts >= 2))
        .await;
    assert_eq!(
        reason(&down),
        "daemon not running (connection refused)",
        "{down:?}"
    );

    let second = Arc::new(Fake::default());
    second.create(Ok("conversation"));
    let new = second.serving(snapshot(
        8,
        &["asked", "answered", "after the restart"],
        None,
        Some(journal),
    ));
    let _daemon = Daemon::serve(&socket, second.clone());
    let recovery = attached.shown().await;
    let reconnected = recovery.reconnected.clone().expect("said as a reconnect");
    assert!(
        reconnected.reopened,
        "a new epoch is a reopened conversation"
    );
    assert!(!reconnected.replaced);
    assert!(
        recovery.switch_from.is_none(),
        "the same session: drafts stay"
    );
    assert_eq!(recovery.items.len(), 3);
    assert_eq!(recovery.running_turn, None, "the restart ended that turn");
    attached.until(ConnectionState::is_connected).await;

    // Reopened as this terminal built it, but with the journal's selection,
    // not the one the command line started with.
    let created = second.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].path.as_deref(), Some(journal));
    let options = created[0]
        .options
        .as_option()
        .expect("construction options");
    assert_eq!(options.profile, pb::ConversationProfile::Terminal);
    assert!(options.no_skills);
    assert!(options.model.is_empty() && options.provider.as_option().is_none());
    assert_eq!(*second.watched.lock().unwrap(), ["conversation"]);

    // The new daemon numbers turns from 1 again; the terminal's numbering
    // carries on past the old route, and a stop reaches the right turn.
    new.send(Ok(pb::WatchResponse {
        update: Some(Update::Agent(Box::new(pb::AgentUpdate {
            agent: bruh_agents::ROOT.into(),
            change: Some(Change::Status(Box::new(pb::AgentStatus {
                running_turn: Some(1),
                ..Default::default()
            }))),
            ..Default::default()
        }))),
        seq: 1,
        ..Default::default()
    }))
    .unwrap();
    let turn = loop {
        if let News::Started(turn) = bounded(attached.root.news.recv()).await.unwrap() {
            break turn;
        }
    };
    assert!(turn > 3, "{turn}");
    attached.root.stop(turn);
    bounded(async {
        while second.stops.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(second.stops.lock().unwrap()[0].turn, Some(1));
    assert!(first.stops.lock().unwrap().is_empty());
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_stream_rejoins_the_live_conversation_and_its_running_turn() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let old = fake.serving(snapshot(7, &["asked"], Some(42), Some(journal)));
    fake.create(Ok("conversation"));
    let new = fake.serving(snapshot(7, &["asked", "working"], Some(42), Some(journal)));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    old.send(Err(ConnectError::unavailable("stream reset by peer")))
        .unwrap();
    let recovery = attached.shown().await;
    let reconnected = recovery.reconnected.clone().unwrap();
    assert_eq!(reconnected.error, "stream reset by peer");
    assert!(!reconnected.reopened, "the same epoch: the daemon kept it");
    let turn = recovery.running_turn.expect("still running");
    attached.until(ConnectionState::is_connected).await;
    attached.root.stop(turn);
    bounded(async {
        while fake.stops.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(fake.stops.lock().unwrap()[0].turn, Some(42));
    new.send(Ok(ended())).unwrap();
    loop {
        if let News::Root(Change::TurnEnded(ended)) =
            bounded(attached.root.news.recv()).await.unwrap()
        {
            assert_eq!(ended.error, "", "the turn's real end, from the daemon");
            break;
        }
    }
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_gone_silent_is_noticed_and_reconnected() {
    let fake = Arc::new(Fake::default());
    let _silent = fake.serving(snapshot(7, &[], None, None));
    let fresh = fake.serving(snapshot(7, &[], None, None));
    // The stream it reconnects to stays alive. Left quiet it would go
    // "silent" too, 300 ms after the reconnect, and a machine slow to get from
    // the recovery to the check below would find it offline again with no
    // stream left to rejoin.
    let heartbeats = tokio::spawn(async move {
        while fresh.send(Ok(heartbeat())).is_ok() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let timing = Timing {
        stall: Duration::from_millis(300),
        ..quick()
    };
    let (mut attached, _daemon) = Attached::to(fake.clone(), timing).await;
    let lost = attached.offline().await;
    assert!(
        reason(&lost).contains("no word from the daemon"),
        "{lost:?}"
    );
    let recovery = attached.shown().await;
    assert!(recovery.reconnected.is_some());
    attached.until(ConnectionState::is_connected).await;
    attached.detach().await;
    heartbeats.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn heartbeats_keep_a_quiet_stream_from_looking_dead() {
    let fake = Arc::new(Fake::default());
    let tx = fake.serving(snapshot(7, &[], None, None));
    let timing = Timing {
        stall: Duration::from_millis(400),
        ..quick()
    };
    let (attached, _daemon) = Attached::to(fake.clone(), timing).await;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        tx.send(Ok(heartbeat())).unwrap();
        assert!(attached.connection.borrow().is_connected());
    }
    assert_eq!(fake.watched.lock().unwrap().len(), 1);
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsaved_conversation_the_daemon_lost_is_replaced_in_the_same_directory() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/web-conversation.jsonl";
    let old = fake.serving(snapshot(7, &[], None, Some(journal)));
    // Never written: no journal to open, and Watch no longer finds it.
    fake.create(Err(ConnectError::failed_precondition(
        "open conversation: no such file",
    )));
    fake.fail_watch(ConnectError::not_found("no conversation `conversation`"));
    fake.create(Ok("fresh"));
    let _new = fake.serving(snapshot(9, &[], None, Some("/sessions/web-fresh.jsonl")));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    drop(old);
    let recovery = attached.shown().await;
    let reconnected = recovery.reconnected.clone().unwrap();
    assert!(reconnected.replaced && !reconnected.reopened);
    assert_eq!(attached.link.id(), "fresh");
    assert_eq!(
        attached.link.session_path().as_deref(),
        Some(Path::new("/sessions/web-fresh.jsonl"))
    );
    let created = fake.created.lock().unwrap().clone();
    assert_eq!(created.len(), 2);
    assert_eq!(created[1].cwd, "/project");
    let options = created[1].options.as_option().unwrap();
    assert_eq!(
        options.model, "remembered-model",
        "the selection it had, not the flag's"
    );
    assert_eq!(options.effort, "high");
    assert!(options.no_skills, "built as the lost one was");
    assert_eq!(
        *fake.watched.lock().unwrap(),
        ["conversation", "conversation", "fresh"]
    );
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_conversation_is_never_silently_replaced() {
    let fake = Arc::new(Fake::default());
    // History but no journal path known: Watch is the only way back, and its
    // absence is not something a new conversation may paper over.
    let old = fake.serving(snapshot(7, &["precious"], None, None));
    fake.fail_watch(ConnectError::not_found("no conversation `conversation`"));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    drop(old);
    let lost = attached
        .until(|state| matches!(state, ConnectionState::Lost { .. }))
        .await;
    assert!(reason(&lost).contains("no conversation"), "{lost:?}");
    assert!(fake.created.lock().unwrap().is_empty());
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_journal_held_by_another_process_is_retried_until_it_is_free() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let old = fake.serving(snapshot(7, &["asked"], None, Some(journal)));
    for _ in 0..3 {
        fake.create(Err(ConnectError::aborted("in use by another bruh process")));
    }
    fake.create(Ok("conversation"));
    let _new = fake.serving(snapshot(8, &["asked"], None, Some(journal)));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    drop(old);
    let waiting = attached
        .until(|state| reason(state).contains("in use"))
        .await;
    assert!(matches!(waiting, ConnectionState::Reconnecting { .. }));
    let recovery = attached.shown().await;
    assert!(recovery.reconnected.unwrap().reopened);
    assert_eq!(fake.created.lock().unwrap().len(), 4);
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_waits_for_the_human_and_retrying_tries_again() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let old = fake.serving(snapshot(7, &["asked"], None, Some(journal)));
    fake.create(Err(ConnectError::invalid_argument(
        "not in this daemon's sessions",
    )));
    fake.create(Ok("conversation"));
    let _new = fake.serving(snapshot(7, &["asked"], None, Some(journal)));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    drop(old);
    let lost = attached
        .until(|state| matches!(state, ConnectionState::Lost { .. }))
        .await;
    assert!(reason(&lost).contains("not in this daemon's sessions"));
    // Many backoffs later, still only the one attempt: nothing retries a
    // refusal by itself.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(fake.created.lock().unwrap().len(), 1);
    attached.link.retry();
    let recovery = attached.shown().await;
    assert!(recovery.reconnected.is_some());
    attached.until(ConnectionState::is_connected).await;
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attempt_that_never_completes_times_out_and_the_next_one_succeeds() {
    let fake = Arc::new(Fake::default());
    let old = fake.serving(snapshot(7, &[], None, None));
    // Accepted, then nothing: not even a heartbeat.
    let _hung = fake.stream();
    let _new = fake.serving(snapshot(7, &[], None, None));
    let timing = Timing {
        attempt: Duration::from_millis(300),
        ..quick()
    };
    let (mut attached, _daemon) = Attached::to(fake.clone(), timing).await;
    drop(old);
    let waiting = attached
        .until(|state| reason(state).contains("no answer within"))
        .await;
    assert!(matches!(waiting, ConnectionState::Reconnecting { .. }));
    attached.shown().await;
    assert_eq!(fake.watched.lock().unwrap().len(), 3);
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retry_during_a_long_backoff_starts_the_next_attempt_at_once() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let _old = fake.serving(snapshot(7, &["asked"], None, Some(journal)));
    let timing = Timing {
        backoff: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..quick()
    };
    let (mut attached, daemon) = Attached::to(fake.clone(), timing).await;
    daemon.kill().await;
    let waiting = attached
        .until(|state| {
            matches!(
                state,
                ConnectionState::Reconnecting {
                    attempts: 1,
                    retry_at: Some(_),
                    ..
                }
            )
        })
        .await;
    let ConnectionState::Reconnecting {
        retry_at: Some(at), ..
    } = waiting
    else {
        unreachable!()
    };
    assert!(at > Instant::now() + Duration::from_secs(60));
    attached.link.retry();
    attached
        .until(|state| matches!(state, ConnectionState::Reconnecting { attempts: 2.., .. }))
        .await;
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_asked_for_while_disconnected_is_sent_or_kept_for_later() {
    let first = Arc::new(Fake::default());
    let journal = "/sessions/conversation.jsonl";
    let mut running = snapshot(7, &["asked"], Some(5), Some(journal));
    running.commands = pb::CommandCatalog {
        names: vec!["probe".into()],
        ..Default::default()
    }
    .into();
    let _old = first.serving(running);
    let (mut attached, daemon) = Attached::to(first.clone(), quick()).await;
    let socket = attached.socket.clone();
    let turn = attached.link.state.lock().unwrap().frontend_turn().unwrap();
    daemon.kill().await;
    attached.offline().await;
    attached.news();

    let link = attached.link.clone();
    let generation = link.snapshot().generation;
    let refused = tokio::task::spawn_blocking(move || {
        let sent = link.push_user("typed while away".into());
        let command = link.prepare(":probe now");
        let told = link.tell("worker", "for the worker");
        let deleted = link.delete("worker");
        link.push_action(action(ActionKind::Compact(true)));
        let selected = link.push_action_for(
            generation,
            action(ActionKind::Resume("/sessions/other.jsonl".into())),
        );
        (sent, command, told, deleted, selected)
    })
    .await
    .unwrap();
    for error in [
        refused.0.unwrap_err(),
        refused.1.unwrap_err(),
        refused.2.unwrap_err(),
        refused.3.unwrap_err(),
    ] {
        assert_eq!(error.to_string(), OFFLINE);
    }
    assert_eq!(refused.4, None, "no session is selected while away");
    attached.root.stop(turn);
    // The stop is said to be unsent, then forgotten.
    let notices = bounded(async {
        let mut notices = Vec::new();
        while !notices
            .iter()
            .any(|(_, message): &(String, String)| message.contains("was not stopped"))
        {
            notices.extend(attached.notices());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        notices
    })
    .await;
    assert!(
        notices
            .iter()
            .all(|(source, _)| source == bruh_tui::link::CONNECTION || source == "session"),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|(_, message)| message.contains("the change was not sent")),
        "{notices:?}"
    );

    let second = Arc::new(Fake::default());
    second.create(Ok("conversation"));
    let _new = second.serving(snapshot(7, &["asked"], Some(5), Some(journal)));
    let _daemon = Daemon::serve(&socket, second.clone());
    attached.shown().await;
    attached.until(ConnectionState::is_connected).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    first.untouched();
    second.untouched();
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_waiting_for_its_own_update_is_let_go_by_a_loss() {
    let fake = Arc::new(Fake::default());
    let old = fake.serving(snapshot(7, &[], None, None));
    // Published far ahead of anything this stream will carry.
    *fake.send_seq.lock().unwrap() = Some(1_000);
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    let link = attached.link.clone();
    let sending = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        link.push_user("hello".into()).unwrap();
        started.elapsed()
    });
    bounded(async {
        while fake.sends.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    old.send(Err(ConnectError::unavailable("gone"))).unwrap();
    attached.offline().await;
    let waited = bounded(sending).await.unwrap();
    assert!(waited < CATCH_UP, "{waited:?}");
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_the_daemon_never_answers_does_not_freeze_the_terminal() {
    let fake = Arc::new(Fake::default());
    let _tx = fake.serving(snapshot(7, &[], None, None));
    fake.hang_sends.store(true, Ordering::SeqCst);
    let timing = Timing {
        call: Duration::from_millis(200),
        ..quick()
    };
    let (attached, _daemon) = Attached::to(fake.clone(), timing).await;
    let link = attached.link.clone();
    let error = bounded(tokio::task::spawn_blocking(move || {
        link.push_user("into the void".into())
    }))
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        error.to_string().contains("did not answer within"),
        "{error}"
    );
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loss_before_the_terminal_has_shown_the_reconnect_reconnects_again() {
    let fake = Arc::new(Fake::default());
    let old = fake.serving(snapshot(7, &["a"], None, None));
    let flaky = fake.serving(snapshot(7, &["a", "b"], None, None));
    let _steady = fake.serving(snapshot(7, &["a", "b", "c"], None, None));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    drop(old);
    let mut first = bounded(attached.recoveries.recv()).await.unwrap();
    assert_eq!(first.items.len(), 2);
    // Lost again while the terminal is still drawing the first reconnect.
    flaky
        .send(Err(ConnectError::unavailable("lost again")))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    first.applied.take().unwrap().send(()).unwrap();
    let second = attached.shown().await;
    assert_eq!(second.items.len(), 3);
    assert_eq!(second.reconnected.unwrap().error, "lost again");
    attached.until(ConnectionState::is_connected).await;
    assert_eq!(fake.watched.lock().unwrap().len(), 3);
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lag_snapshot_whose_history_cannot_be_read_reconnects_instead_of_dying() {
    let fake = Arc::new(Fake::default());
    let old = fake.serving(snapshot(7, &["a"], None, None));
    let _new = fake.serving(snapshot(7, &["a", "b"], None, None));
    fake.pages
        .lock()
        .unwrap()
        .push_back(Err(ConnectError::unavailable("history went away")));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    let mut behind = snapshot(7, &["b"], None, None);
    behind.agents[0].transcript_start = 1;
    old.send(Ok(snapshot_message(behind))).unwrap();
    let lost = attached.offline().await;
    assert!(
        reason(&lost).contains("could not resynchronize"),
        "{lost:?}"
    );
    let recovery = attached.shown().await;
    assert_eq!(recovery.items.len(), 2);
    attached.detach().await;
}

/// The harness's own guarantee: an outage the link got through before the
/// test looked is still seen. A watch keeps only the latest state, and a
/// loaded machine (macOS CI) can run the whole reconnect first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outage_over_before_the_test_looks_is_still_seen() {
    let fake = Arc::new(Fake::default());
    let old = fake.serving(snapshot(7, &["a"], None, None));
    let _new = fake.serving(snapshot(7, &["a"], None, None));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    old.send(Err(ConnectError::unavailable("gone"))).unwrap();
    // Back before this thread asks: reconnected, the replacement waiting.
    bounded(async {
        while !(attached.connection.borrow().is_connected()
            && attached.link.connection_log.lock().unwrap().len() > 1)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let lost = attached.offline().await;
    assert!(reason(&lost).contains("gone"), "{lost:?}");
    attached.shown().await;
    attached.until(ConnectionState::is_connected).await;
    attached.detach().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaving_while_disconnected_ends_the_pump_at_once() {
    let fake = Arc::new(Fake::default());
    let _old = fake.serving(snapshot(7, &[], Some(2), None));
    let timing = Timing {
        backoff: Duration::from_secs(600),
        max_backoff: Duration::from_secs(600),
        ..quick()
    };
    let (mut attached, daemon) = Attached::to(fake.clone(), timing).await;
    daemon.kill().await;
    attached.offline().await;
    let started = Instant::now();
    attached.detach().await;
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_switch_prepared_before_a_loss_is_not_selected_after_it() {
    let fake = Arc::new(Fake::default());
    let journal = "/sessions/a.jsonl";
    let old = fake.serving(snapshot(7, &["a"], None, Some(journal)));
    let (mut attached, _daemon) = Attached::to(fake.clone(), quick()).await;
    let link = attached.link.clone();
    // The pump is not running a stream while reconnecting; a request queued
    // from before must be refused, not committed onto the new route.
    let (stream_tx, stream) = {
        let tx = fake.serving(snapshot(11, &["b"], None, Some("/sessions/b.jsonl")));
        let client = link.client.clone();
        let stream = bounded(client.watch(pb::WatchRequest {
            conversation_id: "b".into(),
            ..Default::default()
        }))
        .await
        .unwrap();
        (tx, stream)
    };
    let mut stream = stream;
    let target = loop {
        let message = bounded(stream.message())
            .await
            .unwrap()
            .unwrap()
            .to_owned_message();
        if let Some(Update::Snapshot(snapshot)) = message.update {
            break *snapshot;
        }
    };
    let generation = link.snapshot().generation;
    fake.create(Err(ConnectError::unavailable("still restarting")));
    drop(old);
    attached.offline().await;
    let (accepted, ready) = tokio::sync::oneshot::channel();
    link.switches
        .send(SwitchRequest {
            reload: false,
            id: "b".into(),
            generation,
            stream,
            snapshot: target,
            accepted,
        })
        .ok()
        .unwrap();
    assert!(!bounded(ready).await.unwrap());
    assert_eq!(link.id(), "conversation");
    drop(stream_tx);
    attached.detach().await;
}

/// A real daemon's conversation hub over a scripted model, as `bruh daemon`
/// runs it, on a socket and session directory a restart reuses.
struct RealFactory(Arc<bruh_core::mock::Mock>);

#[async_trait]
impl bruh_web::Factory for RealFactory {
    async fn create(&self, cwd: PathBuf) -> Result<bruh_web::SessionAgent> {
        Ok(bruh_web::SessionAgent {
            agent: bruh_core::Agent::new(
                self.0.clone(),
                bruh_core::mock::tools(),
                bruh_core::ToolCtx { cwd },
            ),
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(self.0.clone())
    }
    fn providers(&self) -> Vec<bruh_web::ProviderChoice> {
        vec![bruh_web::ProviderChoice {
            id: self.0.id(),
            available: true,
        }]
    }
}

struct RealDaemon {
    server: Arc<bruh_web::Server>,
    serving: tokio::task::JoinHandle<Result<()>>,
}

impl RealDaemon {
    fn start(dir: &Path, socket: &Path, steps: serde_json::Value) -> Self {
        let mock = bruh_core::mock::Mock::new(
            serde_json::from_value(serde_json::json!({ "steps": steps })).unwrap(),
        );
        let options = bruh_web::Options::new(
            "127.0.0.1:7777".parse().unwrap(),
            dir.into(),
            dir.join("sessions"),
            "reconnect_fixture_token".into(),
        )
        .unwrap();
        let store = Arc::new(bruh_session_store::LocalStore::new(dir).unwrap());
        let server = bruh_web::Server::new(Arc::new(RealFactory(Arc::new(mock))), store, options);
        let listener = bruh_web::socket::bind(socket).unwrap();
        let serving = {
            let server = server.clone();
            tokio::spawn(async move {
                server
                    .serve_all(None, Some(listener), std::future::pending())
                    .await
            })
        };
        RealDaemon { server, serving }
    }

    /// As a restart does: every conversation closed, the socket gone.
    async fn stop(self) {
        bounded(self.server.close()).await;
        self.serving.abort();
        let _ = self.serving.await;
    }
}

/// `entries` hold a message from `role` saying `text`.
fn says(entries: &[pb::Entry], role: pb::message::Role, text: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Message(message))
            if message.role.as_known() == Some(role) && message.text == text)
    })
}

/// Run one turn from the terminal's side and return what it said.
async fn turn(attached: &mut Attached, text: &str) -> Vec<pb::Entry> {
    let link = attached.link.clone();
    let text = text.to_string();
    tokio::task::spawn_blocking(move || link.push_user(text))
        .await
        .unwrap()
        .unwrap();
    let mut items = Vec::new();
    loop {
        match bounded(attached.root.news.recv()).await.unwrap() {
            News::Root(Change::Entry(entry)) => items.push(*entry),
            News::Root(Change::TurnEnded(ended)) => {
                assert_eq!(ended.error, "");
                return items;
            }
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_daemon_restart_is_reconnected_with_the_saved_conversation_and_carries_on() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    let socket = home.join("run/daemon.sock");
    let first = RealDaemon::start(
        &home,
        &socket,
        serde_json::json!([{"text": "Before the restart."}]),
    );
    let id = bounded(
        Channel::unix(&socket)
            .client()
            .create_conversation(pb::CreateConversationRequest {
                cwd: home.display().to_string(),
                options: pb::ConversationOptions {
                    profile: pb::ConversationProfile::Terminal.into(),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }),
    )
    .await
    .unwrap()
    .into_owned()
    .id;
    let mut attached = Attached::watching(dir, socket.clone(), &id, quick()).await;
    let said = turn(&mut attached, "first question").await;
    assert!(
        says(
            &said,
            pb::message::Role::ROLE_ASSISTANT,
            "Before the restart."
        ),
        "{said:?}"
    );
    let journal = attached.link.session_path().expect("a saved conversation");
    assert!(journal.is_file());

    first.stop().await;
    let lost = attached.offline().await;
    assert!(!reason(&lost).is_empty());
    let second = RealDaemon::start(
        &home,
        &socket,
        serde_json::json!([{"text": "After the restart."}]),
    );
    let recovery = attached.shown().await;
    let reconnected = recovery.reconnected.clone().unwrap();
    assert!(reconnected.reopened, "{reconnected:?}");
    assert!(!reconnected.replaced);
    assert!(
        says(
            &recovery.items,
            pb::message::Role::ROLE_USER,
            "first question"
        ),
        "{:?}",
        recovery.items
    );
    assert!(says(
        &recovery.items,
        pb::message::Role::ROLE_ASSISTANT,
        "Before the restart."
    ));
    attached.until(ConnectionState::is_connected).await;
    assert_eq!(
        attached.link.session_path().as_deref(),
        Some(journal.as_path())
    );

    let said = turn(&mut attached, "second question").await;
    assert!(
        says(
            &said,
            pb::message::Role::ROLE_ASSISTANT,
            "After the restart."
        ),
        "{said:?}"
    );
    let written = std::fs::read_to_string(&journal).unwrap();
    for text in [
        "first question",
        "Before the restart.",
        "second question",
        "After the restart.",
    ] {
        assert_eq!(written.matches(text).count(), 1, "{text} in {written}");
    }
    attached.detach().await;
    second.stop().await;
}

fn page(start: u64, texts: &[&str]) -> Result<pb::GetTranscriptResponse, ConnectError> {
    Ok(pb::GetTranscriptResponse {
        start,
        entries: texts.iter().map(|text| message(text)).collect(),
        ..Default::default()
    })
}

/// A root whose window starts at entry 4 of 6, and a worker at 2 of 3.
fn windowed() -> pb::Snapshot {
    let mut snapshot = snapshot(7, &["e4", "e5"], None, None);
    snapshot.agents[0].transcript_start = 4;
    snapshot.agents.push(pb::Agent {
        status: pb::AgentStatus {
            name: "worker".into(),
            parent: bruh_agents::ROOT.into(),
            depth: 1,
            ..Default::default()
        }
        .into(),
        transcript: vec![message("c2")],
        transcript_start: 2,
        transcript_epoch: 9,
        ..Default::default()
    });
    snapshot
}

async fn windowed_link(fake: Arc<Fake>) -> (Arc<Link>, Daemon, tempfile::TempDir, Root) {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("run/daemon.sock");
    let daemon = Daemon::serve(&socket, fake);
    let (root, elsewhere) = Root::elsewhere();
    let (recoveries, _) = mpsc::unbounded_channel();
    let mut state = State::from_snapshot(&windowed()).unwrap();
    state.id = "conversation".into();
    let link = Arc::new(Link::new(
        Channel::unix(&socket).client(),
        "conversation".into(),
        state,
        elsewhere.news.clone(),
        recoveries,
    ));
    (link, daemon, dir, root)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn earlier_history_is_paged_in_after_the_newest_window_is_shown() {
    let fake = Arc::new(Fake::default());
    {
        let mut pages = fake.pages.lock().unwrap();
        pages.push_back(page(1, &["e1", "e2", "e3"]));
        pages.push_back(page(0, &["e0"]));
        pages.push_back(page(0, &["c0", "c1"]));
    }
    let (link, _daemon, _dir, _root) = windowed_link(fake.clone()).await;
    let mut agents = bruh_tui::link::AgentTable::subscribe(&*link);
    let (earlier, backfill) = backfill(&windowed());
    let earlier = earlier.expect("the root starts partway");
    assert_eq!(earlier.count, 4);
    link.backfill(backfill.unwrap());
    let items = bounded(earlier.items).await.unwrap();
    assert_eq!(items, ["e0", "e1", "e2", "e3"].map(message).to_vec());
    bounded(agents.changed()).await.unwrap();
    let worker = bruh_tui::link::AgentTable::transcript(&*link, "worker").unwrap();
    assert_eq!(worker.items, ["c0", "c1", "c2"].map(message).to_vec());
    assert!(worker.revision > 1);
    // The root's earlier history went to the terminal's ledger only.
    let root = bruh_tui::link::AgentTable::transcript(&*link, bruh_agents::ROOT).unwrap();
    assert_eq!(root.items.len(), 2);
    assert!(link.state.lock().unwrap().windows.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn earlier_history_never_lands_in_a_projection_that_replaced_its_own() {
    let fake = Arc::new(Fake::default());
    let (release, gate) = tokio::sync::oneshot::channel();
    *fake.page_gate.lock().unwrap() = Some(gate);
    {
        let mut pages = fake.pages.lock().unwrap();
        pages.push_back(page(1, &["stale1", "stale2", "stale3"]));
        pages.push_back(page(0, &["stale0"]));
        pages.push_back(page(0, &["stale c0", "stale c1"]));
    }
    let (link, _daemon, _dir, _root) = windowed_link(fake.clone()).await;
    let (earlier, backfill) = backfill(&windowed());
    link.backfill(backfill.unwrap());
    // Replaced while the first page is held: what it pages belongs to the
    // projection that is gone.
    let mut fresh = windowed();
    fresh.agents[0].transcript_start = 0;
    fresh.agents[1].transcript_start = 0;
    // Nobody acknowledges the replacement here; it is the state that counts.
    let _ = link.replace_snapshot(fresh);
    release.send(()).unwrap();
    assert!(
        bounded(earlier.unwrap().items).await.is_err(),
        "nothing is sent for a replaced projection"
    );
    let worker = bruh_tui::link::AgentTable::transcript(&*link, "worker").unwrap();
    assert_eq!(worker.items, vec![message("c2")]);
}
