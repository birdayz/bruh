use super::*;
use crate::connect::bruh::web::v1::BruhServiceExt as _;
use axum::body::Body;
use bruh_core::plugin::{
    CommandOutput, CommandRow, CommandTable, PluginControl, PluginInput, PluginRecord,
    PluginStatus, PluginStatusState, SessionCx, SessionPlugin,
};
use bruh_core::provider::{Provider, Providers};
use bruh_core::tool::{Done, Tool, ToolDef, ToolOut, ToolPresentation, ToolRenderer};
use bruh_core::{Agent, ToolCtx, mock::Mock};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

const TOKEN: &str = "rpc_validation_test_token";

#[path = "rpc_compaction_tests.rs"]
mod compaction;
#[path = "rpc_mcp_tests.rs"]
mod mcp_tests;
#[path = "rpc_metadata_tests.rs"]
mod metadata_tests;
#[path = "rpc_provider_login_tests.rs"]
mod provider_login;
#[path = "rpc_provider_setup_tests.rs"]
mod provider_setup;
#[path = "rpc_validation_tests.rs"]
mod validation_tests;

struct Fixture {
    builds: AtomicUsize,
    provider_lists: AtomicUsize,
    native: Mutex<Vec<pb::ConversationOptions>>,
    script: Mutex<Value>,
    held: Arc<Held>,
    metadata: Arc<MetadataGate>,
    events: Arc<Mutex<Option<Vec<bruh_core::Event>>>>,
    agents_enabled: AtomicBool,
    mcp: Mutex<Option<Arc<dyn crate::McpServers>>>,
    login: Mutex<Option<Arc<dyn bruh_core::provider::ProviderLogin>>>,
    setup: Mutex<Option<Arc<dyn crate::ProviderSetup>>>,
    not_ready: AtomicBool,
}

struct ChildFactory;
#[async_trait::async_trait]
impl bruh_agents::Factory for ChildFactory {
    async fn build(&self, build: bruh_agents::Build) -> anyhow::Result<Agent> {
        Ok(Agent::new(
            Arc::new(Mock::new(serde_json::from_value(json!({"steps":[
                {"calls":[{"id":"child-held","name":"hold","args":"{}"}]},
                {"text":"child survived rejected guarded stop"}
            ]}))?)),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd,
            },
        ))
    }
    fn create_journal(
        &self,
        path: &std::path::Path,
        meta: &bruh_core::session::Meta,
    ) -> anyhow::Result<Box<dyn bruh_core::session::SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(
        &self,
        path: &std::path::Path,
    ) -> anyhow::Result<(
        Box<dyn bruh_core::session::SessionWriter>,
        Vec<bruh_core::session::SessionRecord>,
    )> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}

struct MetadataGate {
    enabled: AtomicBool,
    started: Semaphore,
    release: Semaphore,
}

struct WireProvider {
    not_ready: bool,
    inner: Arc<dyn Provider>,
    metadata: Arc<MetadataGate>,
    events: Arc<Mutex<Option<Vec<bruh_core::Event>>>>,
}

#[async_trait::async_trait]
impl Provider for WireProvider {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn default_model(&self) -> &str {
        self.inner.default_model()
    }
    fn ready(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.not_ready, "mock: no key");
        self.inner.ready()
    }
    async fn models(&self) -> Vec<String> {
        self.inner.models().await
    }
    async fn context_window(&self, model: &str) -> Option<u64> {
        self.inner.context_window(model).await
    }
    async fn effort_options(&self, model: &str) -> bruh_core::provider::EffortOptions {
        if self.metadata.enabled.load(Ordering::SeqCst) {
            self.metadata.started.add_permits(1);
            self.metadata.release.acquire().await.unwrap().forget();
        }
        self.inner.effort_options(model).await
    }
    async fn stream(
        &self,
        request: bruh_core::provider::Request<'_>,
        tx: &bruh_core::event::EventTx,
    ) -> anyhow::Result<bruh_core::provider::Response> {
        let events = self.events.lock().unwrap().take();
        for event in events.into_iter().flatten() {
            let _ = tx.send(event);
        }
        self.inner.stream(request, tx).await
    }
}

struct Held {
    started: Semaphore,
    release: Semaphore,
    dropped: Semaphore,
}

impl Held {
    async fn started(&self) {
        tokio::time::timeout(Duration::from_secs(3), self.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
    }
}

struct HeldGuard<'a>(&'a Semaphore);
impl Drop for HeldGuard<'_> {
    fn drop(&mut self) {
        self.0.add_permits(1);
    }
}

impl ToolRenderer for Held {
    fn render(&self, _: &Value, _: &Done) -> Option<ToolPresentation> {
        Some(ToolPresentation::Diff(bruh_core::tool::Diff {
            path: Some("barrier.txt".into()),
            added: 1,
            removed: 0,
            lines: vec![bruh_core::tool::PresentationLine {
                kind: bruh_core::tool::PresentationKind::Added,
                text: "restored rich result".into(),
                line: Some(1),
            }],
        }))
    }
}

#[async_trait::async_trait]
impl Tool for Held {
    fn renderer(&self) -> Option<&dyn ToolRenderer> {
        Some(self)
    }
    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOut {
        let _guard = HeldGuard(&self.dropped);
        self.started.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        let mut done = Done::ok("barrier released");
        done.presentation = self.render(&json!({}), &done);
        ToolOut::Done(done)
    }
}

struct NoCompaction;
#[async_trait::async_trait]
impl bruh_core::compaction::Compactor for NoCompaction {
    async fn compact(
        &mut self,
        _: &[bruh_core::Item],
        _: &mut dyn bruh_core::InterceptorCx,
    ) -> anyhow::Result<Option<Vec<bruh_core::Item>>> {
        Ok(None)
    }
}

struct StatusPlugin;
impl SessionPlugin for StatusPlugin {
    fn on_record(
        &mut self,
        record: &bruh_core::session::SessionRecord,
        cx: &mut SessionCx<'_>,
    ) -> anyhow::Result<()> {
        if matches!(record, bruh_core::session::SessionRecord::Plugin(record) if record.plugin == "probe")
        {
            cx.set_status(Some(PluginStatus {
                label: "probe ready".into(),
                description: "accepted command facts".into(),
                state: PluginStatusState::Completed,
            }))?;
        }
        Ok(())
    }
}

struct NotReady;

#[async_trait::async_trait]
impl Provider for NotReady {
    fn name(&self) -> &str {
        "unready"
    }
    fn default_model(&self) -> &str {
        "unready-model"
    }
    fn ready(&self) -> anyhow::Result<()> {
        anyhow::bail!("Sign in first")
    }
    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        _: &bruh_core::event::EventTx,
    ) -> anyhow::Result<bruh_core::provider::Response> {
        anyhow::bail!("not ready")
    }
}

#[async_trait::async_trait]
impl crate::Factory for Fixture {
    async fn create(&self, cwd: std::path::PathBuf) -> anyhow::Result<crate::SessionAgent> {
        self.builds.fetch_add(1, Ordering::SeqCst);
        let mut providers = Providers::new();
        providers.register(self.provider(None)?);
        let tools = bruh_core::mock::tools();
        tools.register(
            self.held.clone(),
            ToolDef {
                name: "hold".into(),
                description: "Barrier-controlled test tool".into(),
                parameters: json!({"type":"object"}),
                asyncness: Default::default(),
                concurrency: Default::default(),
            },
        )?;
        let agents = self.agents_enabled.load(Ordering::SeqCst).then(|| {
            bruh_agents::Agents::new(
                Arc::new(ChildFactory),
                tools.clone(),
                vec![],
                bruh_agents::Limits::default(),
            )
        });
        if self.not_ready.load(Ordering::SeqCst) {
            anyhow::bail!(crate::ProviderNotReady {
                provider: ProviderId::default_instance("mock"),
                reason: "mock: no key".into(),
                chosen: true,
            });
        }
        let mut agent = Agent::new(self.provider(None)?, tools, ToolCtx { cwd });
        agent.set_providers(providers);
        agent = agent.with_plugin("probe", |host| {
            host.on_record(|| StatusPlugin)?;
            host.compactor(NoCompaction)?;
            host.command(
                "table",
                |_: &str, _: &[bruh_core::session::SessionRecord]| {
                    Ok(CommandOutput {
                        message: "caller-only reply".into(),
                        table: Some(CommandTable {
                            title: "Probe table".into(),
                            subtitle: "Details".into(),
                            columns: vec!["State".into()],
                            rows: vec![CommandRow {
                                id: "row-1".into(),
                                cells: vec!["ready".into()],
                                details: vec![("key".into(), "value".into())],
                            }],
                            notice: "one row".into(),
                        }),
                        ..Default::default()
                    })
                },
            )?;
            host.command(
                "input",
                |_: &str, _: &[bruh_core::session::SessionRecord]| {
                    Ok(CommandOutput {
                        input: Some(PluginInput::runtime(
                            "plugin queued input",
                            vec![PluginRecord::new("probe", 1, json!({"from":"input"}))],
                        )),
                        ..Default::default()
                    })
                },
            )?;
            host.command(
                "control",
                |_: &str, _: &[bruh_core::session::SessionRecord]| {
                    Ok(CommandOutput {
                        control: Some(PluginControl::new(
                            vec![PluginRecord::new("probe", 1, json!({"from":"control"}))],
                            false,
                            "control committed",
                        )),
                        ..Default::default()
                    })
                },
            )
        })?;
        Ok(crate::SessionAgent {
            agent,
            resources: None,
            agents,
            browsers: None,
            secrets: None,
            mcp: self.mcp.lock().unwrap().clone(),
            computers: None,
        })
    }

    async fn create_native(
        &self,
        cwd: std::path::PathBuf,
        options: &pb::ConversationOptions,
    ) -> anyhow::Result<crate::SessionAgent> {
        self.native.lock().unwrap().push(options.clone());
        let mut session = self.create(cwd).await?;
        if !options.model.is_empty() {
            session.agent.switch_model(options.model.clone())?;
        }
        session
            .agent
            .set_effort((!options.effort.is_empty()).then(|| options.effort.clone()))?;
        Ok(session)
    }

    async fn create_native_for_resume(
        &self,
        cwd: std::path::PathBuf,
        _: &bruh_core::session::Meta,
        options: &pb::ConversationOptions,
    ) -> anyhow::Result<crate::SessionAgent> {
        self.create_native(cwd, options).await
    }

    fn provider(&self, id: Option<&ProviderId>) -> anyhow::Result<Arc<dyn Provider>> {
        let id = id
            .cloned()
            .unwrap_or_else(|| ProviderId::default_instance("mock"));
        match (id.kind.as_str(), id.name.as_str()) {
            ("mock", "default") => Ok(Arc::new(WireProvider {
                not_ready: self.not_ready.load(Ordering::SeqCst),
                inner: Arc::new(Mock::new(serde_json::from_value(
                    self.script.lock().unwrap().clone(),
                )?)),
                metadata: self.metadata.clone(),
                events: self.events.clone(),
            })),
            ("unready", "default") => Ok(Arc::new(NotReady)),
            _ => anyhow::bail!("Unknown provider"),
        }
    }

    fn providers(&self) -> Vec<crate::ProviderChoice> {
        self.provider_lists.fetch_add(1, Ordering::SeqCst);
        vec![crate::ProviderChoice {
            id: ProviderId::default_instance("mock"),
            available: !self.not_ready.load(Ordering::SeqCst),
        }]
    }

    fn provider_login(&self) -> Option<Arc<dyn bruh_core::provider::ProviderLogin>> {
        self.login.lock().unwrap().clone()
    }

    fn first_run(&self, providers: &[crate::ProviderChoice]) -> bool {
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, ProviderId::default_instance("mock"));
        assert_eq!(
            providers[0].available,
            !self.not_ready.load(Ordering::SeqCst)
        );
        self.setup.lock().unwrap().is_some() && !providers[0].available
    }

    fn setup(&self) -> Option<Arc<dyn crate::ProviderSetup>> {
        self.setup.lock().unwrap().clone()
    }

    fn mcp(&self) -> Option<Arc<dyn crate::McpServers>> {
        self.mcp.lock().unwrap().clone()
    }
}

fn fixture() -> (tempfile::TempDir, Arc<Server>, Arc<Fixture>) {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(Fixture {
        builds: AtomicUsize::new(0),
        provider_lists: AtomicUsize::new(0),
        native: Mutex::new(vec![]),
        metadata: Arc::new(MetadataGate {
            enabled: AtomicBool::new(false),
            started: Semaphore::new(0),
            release: Semaphore::new(0),
        }),
        events: Arc::new(Mutex::new(None)),
        agents_enabled: AtomicBool::new(false),
        mcp: Mutex::new(None),
        login: Mutex::new(None),
        setup: Mutex::new(None),
        not_ready: AtomicBool::new(false),
        held: Arc::new(Held {
            started: Semaphore::new(0),
            release: Semaphore::new(0),
            dropped: Semaphore::new(0),
        }),
        script: Mutex::new(json!({
            "models": ["mock-2"], "efforts": ["low", "high"], "steps": [
                {"calls": [{"id": "waiting", "name": "hold", "args": "{}"}]},
                {"text": "maintenance cancellation kept this turn running"}
            ]
        })),
    });
    let options = crate::Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    (dir, Server::new(factory.clone(), store, options), factory)
}

async fn http(server: &Arc<Server>, method: &str, message: Value) -> Result<Value, String> {
    match http_answer(server, method, message).await {
        (true, message) => Ok(message),
        (false, error) => Err(error["code"].as_str().unwrap().into()),
    }
}

/// Whether the call succeeded, and its response or error.
async fn http_answer(server: &Arc<Server>, method: &str, message: Value) -> (bool, Value) {
    let request = http::Request::builder()
        .method("POST")
        .uri(format!("/rpc/bruh.web.v1.BruhService/{method}"))
        .header("host", "127.0.0.1:7777")
        .header("origin", "http://127.0.0.1:7777")
        .header("cookie", format!("bruh-session={TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(message.to_string()))
        .unwrap();
    let response = server.router().oneshot(request).await.unwrap();
    let success = response.status().is_success();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (success, serde_json::from_slice(&body).unwrap())
}

async fn http_snapshot(server: &Arc<Server>, id: &str) -> Value {
    let message = json!({"conversationId": id}).to_string();
    let mut framed = vec![0u8];
    framed.extend((message.len() as u32).to_be_bytes());
    framed.extend(message.as_bytes());
    let request = http::Request::builder()
        .method("POST")
        .uri("/rpc/bruh.web.v1.BruhService/Watch")
        .header("host", "127.0.0.1:7777")
        .header("origin", "http://127.0.0.1:7777")
        .header("cookie", format!("bruh-session={TOKEN}"))
        .header("content-type", "application/connect+json")
        .body(Body::from(framed))
        .unwrap();
    let response = server.router().oneshot(request).await.unwrap();
    assert!(response.status().is_success());
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut body = response.into_body();
        let mut buffer = Vec::new();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.unwrap().into_data() {
                buffer.extend_from_slice(&data);
            }
            while buffer.len() >= 5 {
                let len = u32::from_be_bytes(buffer[1..5].try_into().unwrap()) as usize;
                if buffer.len() < 5 + len {
                    break;
                }
                let value: Value = serde_json::from_slice(&buffer[5..5 + len]).unwrap();
                buffer.drain(..5 + len);
                if value.get("snapshot").is_some() {
                    return value;
                }
            }
        }
        panic!("Watch ended before its snapshot")
    })
    .await
    .unwrap()
}

async fn create(server: &Arc<Server>) -> String {
    http(server, "CreateConversation", json!({})).await.unwrap()["id"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn http_rejects_local_construction_arguments_without_creating_anything() {
    let (_dir, server, factory) = fixture();
    for request in [
        json!({"path": "/tmp/session.jsonl"}),
        json!({"path": ""}),
        json!({"options": {}}),
        json!({"options": {"profile": "CONVERSATION_PROFILE_TERMINAL"}}),
    ] {
        assert_eq!(
            http(&server, "CreateConversation", request.clone()).await,
            Err("invalid_argument".into()),
            "{request}"
        );
    }
    assert_eq!(factory.builds.load(Ordering::SeqCst), 0);
    server.close().await;
}

#[tokio::test]
async fn http_cannot_replace_a_journal_change_directories_or_spoof_effort_metadata() {
    let (_dir, server, factory) = fixture();
    // Even a combined request must be rejected before applying human input,
    // effort observations or queued actions, or opening the conversation.
    for (extra, code) in [
        (
            json!({"action": {"resume": "/tmp/other.jsonl"}}),
            "failed_precondition",
        ),
        (
            json!({"action": {"changeDirectory": "/"}}),
            "invalid_argument",
        ),
        (
            json!({"observeEffortOptions": {
            "provider": {"type": "mock", "name": "default"},
            "model": "mock-2", "levels": ["invented"]
        }, "action": {"compact": true}}),
            "invalid_argument",
        ),
    ] {
        let mut request = extra;
        request["conversationId"] = json!("missing");
        request["humanInput"] = json!(true);
        assert_eq!(
            http(&server, "RunAction", request.clone()).await,
            Err(code.into()),
            "{request}"
        );
    }
    assert_eq!(factory.builds.load(Ordering::SeqCst), 0);
    server.close().await;
}

#[tokio::test]
async fn maintenance_only_stop_rejects_agent_or_turn_combinations() {
    let (_dir, server, factory) = fixture();
    for extra in [json!({"agent": "root"}), json!({"turn": "1"})] {
        let mut request = extra;
        request["conversationId"] = json!("missing");
        request["maintenanceOnly"] = json!(true);
        assert_eq!(
            http(&server, "Stop", request).await,
            Err("invalid_argument".into())
        );
    }
    assert_eq!(factory.builds.load(Ordering::SeqCst), 0);
    server.close().await;
}

#[tokio::test]
async fn action_select_and_configure_share_validation_and_do_not_queue_bad_choices() {
    let (_dir, server, factory) = fixture();
    let id = create(&server).await;
    http(
        &server,
        "Send",
        json!({"conversationId": id, "text": "hold the action FIFO"}),
    )
    .await
    .unwrap();
    factory.held.started().await;
    http(
        &server,
        "RunAction",
        json!({"conversationId": id, "action": {"inspectName": true}}),
    )
    .await
    .unwrap();
    let conversation = server.hub.live(&id).unwrap();
    let before = conversation.watch().0.inbox.unwrap();
    assert_eq!(
        before.actions.len(),
        1,
        "positive control must see an accepted queued action"
    );
    for (selection, code) in [
        (json!({}), "invalid_argument"),
        (
            json!({"provider": {"type": "mock", "name": "../bad"}, "model": "mock-2"}),
            "invalid_argument",
        ),
        (
            json!({"provider": {"type": "missing", "name": "default"}, "model": "mock-2"}),
            "invalid_argument",
        ),
        (
            json!({"provider": {"type": "unready", "name": "default"}, "model": "unready-model"}),
            "failed_precondition",
        ),
        (
            json!({"provider": {"type": "mock", "name": "default"}, "model": "missing"}),
            "invalid_argument",
        ),
        (
            json!({"provider": {"type": "mock", "name": "default"}, "model": "mock-2", "effort": "invented"}),
            "invalid_argument",
        ),
        (
            json!({"provider": {"type": "mock", "name": "default"}, "model": "x".repeat(257)}),
            "invalid_argument",
        ),
        (
            json!({"provider": {"type": "mock", "name": "default"}, "model": "mock-2", "effort": "x".repeat(65)}),
            "invalid_argument",
        ),
    ] {
        let mut configure = selection.clone();
        configure["conversationId"] = json!(id);
        assert_eq!(
            http(&server, "Configure", configure).await,
            Err(code.into()),
            "{selection}"
        );
        assert_eq!(
            http(
                &server,
                "RunAction",
                json!({
                    "conversationId": id, "action": {"select": selection}
                })
            )
            .await,
            Err(code.into()),
            "{selection}"
        );
    }
    let after = conversation.watch().0.inbox.unwrap();
    assert_eq!(
        after, before,
        "rejected selections must not change the authoritative held queue"
    );
    let result = http(
        &server,
        "RunAction",
        json!({
            "conversationId": id,
            "action": {"select": {"provider": {"type": "mock", "name": "default"},
                "model": "mock-2", "effort": "high"}}
        }),
    )
    .await
    .unwrap();
    let action_id = result["actionId"].as_str().unwrap().parse::<u64>().unwrap();
    assert!(
        conversation
            .watch()
            .0
            .inbox
            .actions
            .iter()
            .any(|action| action.id == action_id)
    );
    server.close().await;
}

async fn next_snapshot(stream: &mut crate::socket::WatchStream) -> pb::Snapshot {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            if let Some(Update::Snapshot(snapshot)) = message.update {
                return *snapshot;
            }
        }
    })
    .await
    .unwrap()
}

type Client = crate::connect::bruh::web::v1::BruhServiceClient<crate::socket::Transport>;

struct Hosted {
    client: Client,
    stop: tokio_util::sync::CancellationToken,
    serving: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Hosted {
    fn start(server: &Arc<Server>, path: &std::path::Path) -> Self {
        let listener = crate::socket::bind(path).unwrap();
        let service = connectrpc::ConnectRpcService::new(
            Arc::new(Api::socket(server.clone())).register(connectrpc::Router::new()),
        );
        let stop = tokio_util::sync::CancellationToken::new();
        let stopped = stop.clone();
        let serving = tokio::spawn(crate::socket::serve_unix(listener, service, async move {
            stopped.cancelled().await;
        }));
        Self {
            client: crate::socket::Channel::unix(path).client(),
            stop,
            serving,
        }
    }

    async fn finish(self, server: &Arc<Server>) {
        server.close().await;
        self.stop.cancel();
        tokio::time::timeout(crate::socket::SHUTDOWN_GRACE * 2, self.serving)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn opened(client: &Client) -> (String, crate::socket::WatchStream, pb::Snapshot) {
    let id = client
        .create_conversation(pb::CreateConversationRequest::default())
        .await
        .unwrap()
        .into_owned()
        .id;
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let snapshot = next_snapshot(&mut watch).await;
    (id, watch, snapshot)
}

async fn seen(
    stream: &mut crate::socket::WatchStream,
    done: impl Fn(&pb::WatchResponse) -> bool,
) -> Vec<pb::WatchResponse> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut out = vec![];
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            let finished = done(&message);
            out.push(message);
            if finished {
                return out;
            }
        }
    })
    .await
    .unwrap()
}

fn status(message: &pb::WatchResponse) -> Option<&pb::AgentStatus> {
    let Update::Agent(update) = message.update.as_ref()? else {
        return None;
    };
    let pb::__buffa::oneof::agent_update::Change::Status(status) = update.change.as_ref()? else {
        return None;
    };
    Some(status)
}

fn finished(message: &pb::WatchResponse) -> Option<&pb::ActionFinishedUpdate> {
    status(message)?.action_finished.as_option()
}

fn ended(message: &pb::WatchResponse) -> Option<&pb::TurnEnded> {
    let Update::Agent(update) = message.update.as_ref()? else {
        return None;
    };
    let pb::__buffa::oneof::agent_update::Change::TurnEnded(ended) = update.change.as_ref()? else {
        return None;
    };
    Some(ended)
}

async fn action(
    client: &Client,
    id: &str,
    generation: Option<u64>,
    action: bruh_core::action::Action,
) -> Option<u64> {
    client
        .run_action(pb::RunActionRequest {
            conversation_id: id.into(),
            generation,
            action: crate::proto_conv::action_to_proto(&action).into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .action_id
}

#[tokio::test]
async fn queue_updates_show_human_and_plugin_input_before_held_work_finishes_then_clear_on_consumption()
 {
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/queue.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "start held turn".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "queued human input".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: ":input".into(),
            command_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let updates = seen(&mut watch, |message| matches!(&message.update, Some(Update::Inbox(inbox)) if inbox.pending.iter().any(|entry| matches!(&entry.kind,
        Some(pb::__buffa::oneof::pending_input_item::Kind::Message(text)) if text == "plugin queued input")))).await;
    let inbox = updates
        .iter()
        .rev()
        .find_map(|message| match &message.update {
            Some(Update::Inbox(inbox)) => Some(inbox),
            _ => None,
        })
        .unwrap();
    let queued: Vec<_> = inbox
        .pending
        .iter()
        .filter_map(|entry| match &entry.kind {
            Some(pb::__buffa::oneof::pending_input_item::Kind::Message(text)) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(queued, ["queued human input", "plugin queued input"]);
    assert!(!inbox.empty);
    assert_eq!(factory.held.release.available_permits(), 0);
    factory.held.release.add_permits(1);
    let consumed = seen(&mut watch, |message| ended(message).is_some()).await;
    assert!(consumed.iter().any(|message| matches!(&message.update, Some(Update::Inbox(inbox)) if inbox.empty && inbox.pending.is_empty())));
    let snapshot = server.hub.live(&id).unwrap().watch().0;
    assert!(snapshot.inbox.pending.is_empty());
    assert!(snapshot.inbox.empty);
    hosted.finish(&server).await;
}

#[tokio::test]
async fn numbered_stop_cancels_the_current_turn_but_a_late_stop_cannot_cancel_its_successor() {
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([
        {"calls":[{"id":"first","name":"hold","args":"{}"}]},
        {"calls":[{"id":"second","name":"hold","args":"{}"}]},
        {"text":"second turn survived late stop"}
    ]);
    let hosted = Hosted::start(&server, &dir.path().join("run/stops.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "first".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let first = seen(&mut watch, |message| {
        status(message).is_some_and(|status| status.running_turn.is_some())
    })
    .await;
    let first_turn = first
        .iter()
        .find_map(|message| status(message).and_then(|status| status.running_turn))
        .unwrap();
    hosted
        .client
        .stop(pb::StopRequest {
            conversation_id: id.clone(),
            turn: Some(first_turn),
            ..Default::default()
        })
        .await
        .unwrap();
    let stopped = seen(&mut watch, |message| ended(message).is_some()).await;
    assert!(matches!(
        ended(stopped.last().unwrap()).unwrap().reason.as_known(),
        Some(pb::turn_ended::Reason::REASON_STOPPED)
    ));
    tokio::time::timeout(Duration::from_secs(3), factory.held.dropped.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "second".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let second = seen(&mut watch, |message| {
        status(message)
            .is_some_and(|status| status.running_turn.is_some_and(|turn| turn > first_turn))
    })
    .await;
    let second_turn = second
        .iter()
        .find_map(|message| {
            status(message)
                .and_then(|status| status.running_turn)
                .filter(|turn| *turn > first_turn)
        })
        .unwrap();
    hosted
        .client
        .stop(pb::StopRequest {
            conversation_id: id.clone(),
            turn: Some(first_turn),
            ..Default::default()
        })
        .await
        .unwrap();
    // This second RPC is an ordered observation barrier after the late stop.
    let mut observer = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        next_snapshot(&mut observer).await.running_turn,
        Some(second_turn)
    );
    factory.held.release.add_permits(1);
    let completed = seen(&mut watch, |message| ended(message).is_some()).await;
    assert_eq!(
        ended(completed.last().unwrap()).unwrap().reason,
        pb::turn_ended::Reason::REASON_COMPLETE
    );
    assert!(completed.iter().any(|message| {
        serde_json::to_string(message)
            .unwrap()
            .contains("second turn survived late stop")
    }));
    hosted.finish(&server).await;
}

#[tokio::test]
async fn numbered_child_stop_is_rejected_without_cancelling_actual_held_child_work() {
    let (dir, server, factory) = fixture();
    factory.agents_enabled.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/child-stop.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    let conversation = server.hub.live(&id).unwrap();
    conversation
        .agents()
        .unwrap()
        .create(
            bruh_agents::ROOT,
            bruh_agents::Create {
                name: "helper".into(),
                provider: None,
                model: None,
                effort: None,
                cwd: dir.path().into(),
                computer: None,
                tools: None,
            },
        )
        .await
        .unwrap();
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            agent: "helper".into(),
            text: "hold this child".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    seen(&mut watch, |message| {
        status(message).is_some_and(|status| {
            status.name == "helper"
                && status.state == pb::AgentState::AGENT_STATE_RUNNING
                && status
                    .activity
                    .as_option()
                    .is_some_and(|call| call.tool == "hold")
        })
    })
    .await;
    let error = hosted
        .client
        .stop(pb::StopRequest {
            conversation_id: id.clone(),
            agent: "helper".into(),
            turn: Some(0),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::InvalidArgument);
    let mut observer = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let snapshot = next_snapshot(&mut observer).await;
    let child = snapshot
        .agents
        .iter()
        .find(|agent| agent.status.name == "helper")
        .unwrap();
    assert_eq!(child.status.state, pb::AgentState::AGENT_STATE_RUNNING);
    assert_eq!(child.status.activity.tool, "hold");
    assert!(
        snapshot.running_turn.is_none(),
        "the root must stay idle too"
    );
    assert_eq!(factory.held.release.available_permits(), 0);
    factory.held.release.add_permits(1);
    let completed = seen(&mut watch, |message| {
        status(message).is_some_and(|status| {
            status.name == "helper"
                && status.state == pb::AgentState::AGENT_STATE_IDLE
                && status.last_reply.as_deref() == Some("child survived rejected guarded stop")
        })
    })
    .await;
    assert!(completed.iter().any(|message| {
        serde_json::to_string(message)
            .unwrap()
            .contains("child survived rejected guarded stop")
    }));
    hosted.finish(&server).await;
}

#[tokio::test]
async fn renaming_an_empty_hosted_session_materializes_its_own_writer_for_all_clients() {
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"the same writer continued"}]);
    let hosted = Hosted::start(&server, &dir.path().join("run/empty-name.sock"));
    for socket_first in [true, false] {
        let (id, mut watch, initial) = opened(&hosted.client).await;
        let path = server.path(&id).unwrap();
        assert!(!path.exists());
        assert!(server.store.metadata(&path).is_err());
        assert_eq!(initial.title_revision, 0);
        let title = if socket_first {
            "socket named empty"
        } else {
            "browser named empty"
        };
        let revision = if socket_first {
            hosted
                .client
                .rename_conversation(pb::RenameConversationRequest {
                    id: id.clone(),
                    title: title.into(),
                    revision: 0,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_owned()
                .revision
        } else {
            let response = http(
                &server,
                "RenameConversation",
                json!({
                    "id": id, "title": title, "revision": "0"
                }),
            )
            .await
            .unwrap();
            response["revision"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        assert_eq!(revision, 1);
        assert!(path.exists());
        seen(&mut watch, |message| {
            matches!(message.update.as_ref(),
            Some(Update::Title(title_update)) if title_update.title == title
                && title_update.revision == revision)
        })
        .await;
        let info = server.store.metadata(&path).unwrap();
        assert_eq!(info.name.as_deref(), Some(title));
        assert_eq!(info.revision, revision);
        let catalog = hosted
            .client
            .list_conversations(pb::ListConversationsRequest::default())
            .await
            .unwrap()
            .into_owned();
        let row = catalog
            .conversations
            .iter()
            .find(|row| row.id == id)
            .unwrap();
        assert_eq!(row.name.as_deref(), Some(title));
        assert_eq!(row.provider.as_option().unwrap().r#type, "mock");
        assert_eq!(row.model, "mock-1");
        assert_eq!(row.cwd, dir.path().display().to_string());
        let browser = http_snapshot(&server, &id).await;
        assert_eq!(browser["snapshot"]["title"], title);
        assert_eq!(browser["snapshot"]["titleRevision"], "1");
        assert_eq!(browser["snapshot"]["humanTurns"], "0");
        assert!(
            browser["snapshot"]["agents"][0]["transcript"]
                .as_array()
                .is_none_or(Vec::is_empty)
        );

        // Naming must use the deferred writer, not create a second owner:
        // its first conversational append must still succeed afterward.
        hosted
            .client
            .send(pb::SendRequest {
                conversation_id: id.clone(),
                text: "continue the named empty session".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let messages = seen(&mut watch, |message| ended(message).is_some()).await;
        let ended = messages.iter().find_map(ended).unwrap();
        assert!(ended.error.is_empty(), "{}", ended.error);
        let loaded = server.store.load(&path).unwrap();
        assert!(loaded.items.iter().any(|item| matches!(item,
            bruh_core::Item::Message { role: bruh_core::Role::Assistant, text, .. }
                if text == "the same writer continued")));
        assert_eq!(
            server.store.metadata(&path).unwrap().name.as_deref(),
            Some(title)
        );
        drop(watch);
    }
    hosted.finish(&server).await;
}

#[tokio::test]
async fn socket_names_share_the_unicode_validator_for_rename_and_actions_and_preserve_revisions() {
    use bruh_core::action::Action;
    use pb::__buffa::oneof::action_finished_update::Result as ResultKind;
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"materialize the journal"}]);
    let hosted = Hosted::start(&server, &dir.path().join("run/unicode-names.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "persist".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    let metadata = || server.store.metadata(&server.path(&id).unwrap()).unwrap();
    let mut revision = metadata().revision;
    for title in ["a".repeat(256), "界".repeat(256)] {
        let previous_revision = revision;
        let renamed = hosted
            .client
            .rename_conversation(pb::RenameConversationRequest {
                id: id.clone(),
                title: title.clone(),
                revision,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(renamed.title, title);
        assert!(renamed.revision > revision);
        revision = renamed.revision;
        seen(&mut watch, |message| matches!(&message.update, Some(Update::Title(update)) if update.revision == revision && update.title == title)).await;
        let stale = hosted
            .client
            .rename_conversation(pb::RenameConversationRequest {
                id: id.clone(),
                title: "stale rename".into(),
                revision: previous_revision,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(stale.code, connectrpc::ErrorCode::FailedPrecondition);
        assert_eq!(metadata().name.as_deref(), Some(title.as_str()));
        assert_eq!(metadata().revision, revision);
        let cleared = hosted
            .client
            .rename_conversation(pb::RenameConversationRequest {
                id: id.clone(),
                title: String::new(),
                revision,
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert!(cleared.revision > revision);
        assert!(cleared.title.is_empty());
        assert!(metadata().name.is_none());
        let named = action(&hosted.client, &id, None, Action::Name(Some(title.clone())))
            .await
            .unwrap();
        let updates = seen(&mut watch, |message| {
            finished(message).is_some_and(|finished| finished.action.id == named)
        })
        .await;
        assert!(
            matches!(&finished(updates.last().unwrap()).unwrap().result, Some(ResultKind::Name(actual)) if actual == &title)
        );
        assert_eq!(metadata().name.as_deref(), Some(title.as_str()));
        let clear = action(&hosted.client, &id, None, Action::Name(None))
            .await
            .unwrap();
        let updates = seen(&mut watch, |message| {
            finished(message).is_some_and(|finished| finished.action.id == clear)
        })
        .await;
        assert!(
            matches!(&finished(updates.last().unwrap()).unwrap().result, Some(ResultKind::Name(actual)) if actual.is_empty())
        );
        assert!(metadata().name.is_none());
        revision = metadata().revision;
    }
    for title in [
        "a".repeat(257),
        "界".repeat(257),
        "bad\nname".into(),
        "bad\u{7f}name".into(),
        "   ".into(),
    ] {
        let error = hosted
            .client
            .rename_conversation(pb::RenameConversationRequest {
                id: id.clone(),
                title: title.clone(),
                revision,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.code,
            connectrpc::ErrorCode::InvalidArgument,
            "{title:?}"
        );
        let error = hosted
            .client
            .run_action(pb::RunActionRequest {
                conversation_id: id.clone(),
                action: crate::proto_conv::action_to_proto(&Action::Name(Some(title.clone())))
                    .into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.code,
            connectrpc::ErrorCode::InvalidArgument,
            "{title:?}"
        );
        assert!(metadata().name.is_none());
        assert_eq!(metadata().revision, revision);
        assert!(
            server
                .hub
                .live(&id)
                .unwrap()
                .watch()
                .0
                .inbox
                .actions
                .is_empty()
        );
    }
    hosted.finish(&server).await;
}

#[tokio::test]
async fn observed_effort_catalog_changes_held_cycle_projection_not_just_publication() {
    use bruh_core::action::Action;
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/observed-effort.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "hold the picker projection".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let baseline = server.hub.live(&id).unwrap().watch().0.inbox.unwrap();
    let settings = baseline.settings.as_option().unwrap();
    let provider = settings.provider.as_option().unwrap().clone();
    let model = settings.model.clone();
    assert_eq!(provider.r#type, "mock");
    assert_eq!(settings.effort, None);
    hosted
        .client
        .run_action(pb::RunActionRequest {
            conversation_id: id.clone(),
            observe_effort_options: pb::ObservedEffortOptions {
                provider: provider.clone().into(),
                model: model.clone(),
                levels: vec!["observed-default".into(), "observed-next".into()],
                default_effort: Some("observed-default".into()),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let cycle = action(
        &hosted.client,
        &id,
        Some(initial.inbox.generation),
        Action::CycleEffort,
    )
    .await
    .unwrap();
    let updates = seen(&mut watch, |message| matches!(&message.update, Some(Update::Inbox(inbox)) if inbox.actions.iter().any(|action| action.id == cycle))).await;
    let inbox = updates
        .iter()
        .find_map(|message| match &message.update {
            Some(Update::Inbox(inbox)) if inbox.actions.iter().any(|action| action.id == cycle) => {
                Some(inbox)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        inbox.settings, baseline.settings,
        "observation and queued cycling must not apply authoritative settings early"
    );
    let desired = inbox.desired.as_option().unwrap();
    assert_eq!(desired.settings.provider.as_option(), Some(&provider));
    assert_eq!(desired.settings.model, model);
    assert_eq!(desired.settings.effort.as_deref(), Some("observed-next"));
    assert_eq!(desired.effort_label.as_deref(), Some("observed-next"));
    assert!(!desired.model_pending);
    assert!(desired.effort_pending);
    assert_eq!(inbox.actions.len(), 1);
    assert!(!inbox.actions[0].running);
    assert_eq!(factory.held.release.available_permits(), 0);
    // Restore the provider's real catalog before letting the queued command
    // execute; the assertion above intentionally used distinguishable metadata.
    hosted
        .client
        .run_action(pb::RunActionRequest {
            conversation_id: id.clone(),
            observe_effort_options: pb::ObservedEffortOptions {
                provider: provider.into(),
                model,
                levels: vec!["low".into(), "high".into()],
                default_effort: Some("low".into()),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.release.add_permits(1);
    seen(&mut watch, |message| {
        finished(message).is_some_and(|finished| finished.action.id == cycle)
    })
    .await;
    hosted.finish(&server).await;
}

#[tokio::test]
async fn generated_actions_keep_generation_identity_pending_lifecycle_and_typed_outcomes() {
    use bruh_core::action::Action;
    use pb::__buffa::oneof::action_finished_update::Result as ResultKind;
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/actions.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    let generation = initial.inbox.generation;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "hold actions".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    assert_eq!(
        action(
            &hosted.client,
            &id,
            Some(generation + 1),
            Action::Effort(Some("high".into()))
        )
        .await,
        None
    );
    let selected = action(
        &hosted.client,
        &id,
        Some(generation),
        Action::Select {
            provider: ProviderId::default_instance("mock"),
            model: "mock-2".into(),
            effort: Some("high".into()),
        },
    )
    .await
    .unwrap();
    let effort = action(
        &hosted.client,
        &id,
        Some(generation),
        Action::Effort(Some("low".into())),
    )
    .await
    .unwrap();
    let name = action(
        &hosted.client,
        &id,
        Some(generation),
        Action::Name(Some("A real queued name".into())),
    )
    .await
    .unwrap();
    let failed = action(
        &hosted.client,
        &id,
        Some(generation),
        Action::Effort(Some("missing".into())),
    )
    .await
    .unwrap();
    let compact = action(&hosted.client, &id, Some(generation), Action::Compact)
        .await
        .unwrap();
    let snapshot = server.hub.live(&id).unwrap().watch().0;
    assert_eq!(
        snapshot
            .inbox
            .actions
            .iter()
            .map(|action| action.id)
            .collect::<Vec<_>>(),
        [selected, effort, name, failed, compact]
    );
    assert!(
        snapshot
            .inbox
            .actions
            .iter()
            .all(|action| action.generation == generation && !action.running)
    );
    factory.metadata.enabled.store(true, Ordering::SeqCst);
    factory.held.release.add_permits(1);
    let mut updates = vec![];
    for id in [selected, effort, failed] {
        tokio::time::timeout(Duration::from_secs(3), factory.metadata.started.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        updates.extend(seen(&mut watch, |message| matches!(&message.update, Some(Update::Inbox(inbox)) if inbox.actions.iter().any(|action| action.id == id && action.running))).await);
        factory.metadata.release.add_permits(1);
    }
    updates.extend(
        seen(&mut watch, |message| {
            finished(message).is_some_and(|finished| finished.action.id == compact)
        })
        .await,
    );
    for id in [selected, effort, name, failed, compact] {
        let done = updates
            .iter()
            .find_map(|message| finished(message).filter(|finished| finished.action.id == id))
            .unwrap();
        assert_eq!(done.action.generation, generation);
        assert!(done.action.running);
    }
    let done = |id| {
        updates
            .iter()
            .find_map(|message| finished(message).filter(|finished| finished.action.id == id))
            .unwrap()
    };
    assert!(
        matches!(&done(selected).result, Some(ResultKind::Selection(result)) if result.settings.model == "mock-2" && result.settings.effort.as_deref() == Some("high"))
    );
    assert!(
        matches!(&done(effort).result, Some(ResultKind::Effort(result)) if result.changed && result.settings.effort.as_deref() == Some("low"))
    );
    assert!(
        matches!(&done(name).result, Some(ResultKind::Name(name)) if name == "A real queued name")
    );
    assert!(updates.iter().any(|message| matches!(&message.update, Some(Update::Title(title)) if title.title == "A real queued name" && title.revision > initial.title_revision)));
    let browser = http_snapshot(&server, &id).await;
    assert_eq!(browser["snapshot"]["title"], "A real queued name");
    let actual = hosted
        .client
        .list_conversations(pb::ListConversationsRequest::default())
        .await
        .unwrap()
        .into_owned();
    let summary = actual
        .conversations
        .iter()
        .find(|summary| summary.id == id)
        .unwrap();
    assert_eq!(
        browser["snapshot"]["titleRevision"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        summary.revision
    );
    assert!(
        matches!(&done(failed).result, Some(ResultKind::Error(error)) if error.contains("missing"))
    );
    assert!(
        matches!(&done(compact).result, Some(ResultKind::Compact(result)) if !result.compacted && result.introduced.is_empty())
    );
    assert!(
        server
            .hub
            .live(&id)
            .unwrap()
            .watch()
            .0
            .inbox
            .actions
            .is_empty()
    );
    hosted.finish(&server).await;
}

#[tokio::test]
async fn command_only_tables_catalog_status_controls_and_unknown_commands_use_the_real_service() {
    let (dir, server, _) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/commands.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    assert!(initial.commands.names.iter().any(|name| name == "table"));
    let reply = hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: ":table".into(),
            command_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    assert_eq!(reply.message.as_deref(), Some("caller-only reply"));
    assert_eq!(reply.table.title, "Probe table");
    assert_eq!(reply.table.subtitle, "Details");
    assert_eq!(reply.table.columns, ["State"]);
    assert_eq!(reply.table.rows[0].id, "row-1");
    assert_eq!(reply.table.rows[0].cells, ["ready"]);
    assert_eq!(reply.table.rows[0].details[0].key, "key");
    assert_eq!(reply.table.rows[0].details[0].value, "value");
    assert_eq!(reply.table.notice, "one row");
    let error = hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: ":does-not-exist".into(),
            command_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::FailedPrecondition);
    let inspected = action(
        &hosted.client,
        &id,
        None,
        bruh_core::action::Action::InspectName,
    )
    .await
    .unwrap();
    let updates = seen(&mut watch, |message| {
        finished(message).is_some_and(|finished| finished.action.id == inspected)
    })
    .await;
    assert!(!updates.iter().any(|message| {
        serde_json::to_string(message)
            .unwrap()
            .contains("caller-only reply")
    }));
    let snapshot = server.hub.live(&id).unwrap().watch().0;
    assert!(
        snapshot.agents[0].transcript.is_empty(),
        "neither a table reply nor unknown command may submit model input"
    );
    assert!(snapshot.inbox.empty);
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: ":control".into(),
            command_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let statuses = seen(&mut watch, |message| matches!(&message.update, Some(Update::Commands(commands)) if commands.statuses.iter().any(|status| status.label == "probe ready"))).await;
    let commands = statuses
        .iter()
        .find_map(|message| match &message.update {
            Some(Update::Commands(commands)) if !commands.statuses.is_empty() => Some(commands),
            _ => None,
        })
        .unwrap();
    assert_eq!(commands.statuses[0].description, "accepted command facts");
    assert_eq!(commands.statuses[0].state, pb::PluginStateKind::Completed);
    assert!(
        server.hub.live(&id).unwrap().watch().0.agents[0]
            .transcript
            .is_empty()
    );
    hosted.finish(&server).await;
}

#[tokio::test]
async fn provider_step_usage_precedes_real_tool_dispatch_on_watch() {
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"][0]["usage"] = json!({
        "input": 901, "cached_input": 202, "cache_write": 303, "output": 41, "reasoning": 19
    });
    let hosted = Hosted::start(&server, &dir.path().join("run/dispatch.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id,
            text: "dispatch a real tool".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.started().await;
    let updates = seen(&mut watch, |message| {
        status(message).is_some_and(|status| {
            status
                .activity
                .as_option()
                .is_some_and(|call| call.id.as_deref() == Some("waiting"))
        })
    })
    .await;
    let usage_at = updates
        .iter()
        .position(|message| {
            status(message).is_some_and(|status| {
                status
                    .last_step_usage
                    .as_option()
                    .is_some_and(|usage| usage.input == 901)
            })
        })
        .unwrap();
    let dispatch_at = updates
        .iter()
        .position(|message| {
            status(message).is_some_and(|status| {
                status
                    .activity
                    .as_option()
                    .is_some_and(|call| call.id.as_deref() == Some("waiting"))
            })
        })
        .unwrap();
    assert!(
        usage_at < dispatch_at,
        "canonical provider usage must precede the actual tool-start activity"
    );
    let usage = status(&updates[usage_at])
        .unwrap()
        .last_step_usage
        .as_option()
        .unwrap();
    assert_eq!(
        (
            usage.cached_input,
            usage.cache_write,
            usage.output,
            usage.reasoning
        ),
        (202, 303, 41, 19)
    );
    assert_eq!(usage.ttft_ms, Some(0));
    assert!(!usage.auxiliary);
    let call = status(&updates[dispatch_at])
        .unwrap()
        .activity
        .as_option()
        .unwrap();
    assert_eq!(call.tool, "hold");
    assert_eq!(call.of, Some(1));
    factory.held.release.add_permits(1);
    seen(&mut watch, |message| ended(message).is_some()).await;
    hosted.finish(&server).await;
}

#[tokio::test]
async fn live_deletions_publish_the_authoritative_historical_agent_catalog() {
    let (dir, server, factory) = fixture();
    factory.agents_enabled.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/deleted.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    assert!(initial.deleted_agents.is_empty());
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap();
    let create = |name: &str| bruh_agents::Create {
        name: name.into(),
        provider: None,
        model: None,
        effort: None,
        cwd: dir.path().into(),
        computer: None,
        tools: None,
    };
    let child = agents
        .create(bruh_agents::ROOT, create("helper"))
        .await
        .unwrap();
    seen(&mut watch, |message| {
        status(message).is_some_and(|status| status.name == "helper")
    })
    .await;
    let response = hosted
        .client
        .delete_agent(pb::DeleteAgentRequest {
            conversation_id: id.clone(),
            agent: "helper".into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    assert_eq!(response.deleted, ["helper"]);
    let updates = seen(&mut watch, |message| matches!(&message.update, Some(Update::DeletedAgents(deleted)) if deleted.agents.iter().any(|agent| agent.name == "helper"))).await;
    assert!(updates.iter().any(|message| matches!(&message.update, Some(Update::Removed(removed)) if removed.names == ["helper"])));
    let deleted = updates
        .iter()
        .find_map(|message| match &message.update {
            Some(Update::DeletedAgents(deleted)) if !deleted.agents.is_empty() => Some(deleted),
            _ => None,
        })
        .unwrap();
    assert_eq!(deleted.agents.len(), 1);
    assert_eq!(deleted.agents[0].name, "helper");
    assert_eq!(deleted.agents[0].parent, "root");
    assert_eq!(deleted.agents[0].cwd, child.cwd.display().to_string());
    assert_eq!(
        deleted.agents[0].journal,
        child.journal.unwrap().display().to_string()
    );
    assert_eq!(deleted.agents[0].model, child.model);
    agents
        .create(bruh_agents::ROOT, create("another"))
        .await
        .unwrap();
    let later = seen(&mut watch, |message| matches!(&message.update, Some(Update::DeletedAgents(deleted)) if deleted.agents.len() == 1)).await;
    assert!(later.iter().any(|message| matches!(&message.update, Some(Update::DeletedAgents(deleted)) if deleted.agents[0].name == "helper")), "live mutations must not erase historical deleted records");
    assert_eq!(conversation.watch().0.deleted_agents, deleted.agents);
    hosted.finish(&server).await;
}

async fn next_panel(watch: &mut crate::socket::WatchStream) -> pb::Panel {
    let updates = seen(watch, |message| {
        matches!(message.update, Some(Update::Panel(_)))
    })
    .await;
    let Some(Update::Panel(panel)) = updates.into_iter().last().unwrap().update else {
        unreachable!()
    };
    *panel
}

#[tokio::test]
async fn what_agents_publish_to_the_panel_reaches_watchers_and_snapshots() {
    use pb::{__buffa::oneof::panel_block::Kind, PanelTone, panel_step::State, panel_table::Align};

    let (dir, server, factory) = fixture();
    factory.agents_enabled.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/panel.sock"));
    let (id, mut watch, initial) = opened(&hosted.client).await;
    assert!(initial.panel.as_option().unwrap().sections.is_empty());
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap();
    let caller = agents.caller(bruh_agents::ROOT);
    let section: Value = serde_json::from_str(
        r#"{
        "id": "demo", "title": "Subagent-Demo", "badge": {"text": "running", "tone": "neutral"},
        "blocks": [
            {"type": "checklist", "items": [{"text": "Read", "state": "done"},
                {"text": "Count", "state": "doing", "note": "now"},
                {"text": "Check", "state": "todo"}, {"text": "Try", "state": "failed"},
                {"text": "Repeat", "state": "skipped"}]},
            {"type": "progress", "label": "Todos done", "value": 111.125, "max": 282,
                "note": "in files", "tone": "info"},
            {"type": "stats", "items": [{"label": "Markdown files", "value": "58"},
                {"label": "open todos", "value": "171", "tone": "warn"}]},
            {"type": "fields", "rows": [{"label": "File", "value": "TODO.md", "mono": true, "tone": "bad"}]},
            {"type": "list", "items": [{"text": "No errors", "tone": "good", "note": "today"}]},
            {"type": "text", "text": "**Ready** and `set`"},
            {"type": "table", "columns": ["Folder", "Count"], "rows": [["docs", "58"]],
                "align": ["left", "right"]},
            {"type": "widget", "id": "01234567-89ab-cdef-0123-456789abcdef", "title": "Breakdown",
                "data": {"results": [{"name": "first", "value": 3.125e-1, "ok": true}, null]}}
        ]
    }"#,
    )
    .unwrap();
    let receipt = caller.panel("set", section).unwrap();
    let published = next_panel(&mut watch).await;
    let [section] = published.sections.as_slice() else {
        panic!("expected one section")
    };
    assert_eq!(section.id, "demo");
    assert_eq!(section.agent, "root");
    assert_eq!(section.title, "Subagent-Demo");
    assert_eq!(section.updated_at, receipt["updated_at"].as_u64().unwrap());
    let badge = section.badge.as_option().unwrap();
    assert_eq!(badge.text, "running");
    assert_eq!(badge.tone, PanelTone::Neutral);
    let kinds: Vec<_> = section
        .blocks
        .iter()
        .filter_map(|block| block.kind.as_ref())
        .collect();
    let [
        Kind::Checklist(checklist),
        Kind::Progress(progress),
        Kind::Stats(stats),
        Kind::Fields(fields),
        Kind::List(list),
        Kind::Text(text),
        Kind::Table(table),
        Kind::Widget(widget),
    ] = kinds.as_slice()
    else {
        panic!("expected all eight typed blocks in order")
    };
    let states: Vec<_> = checklist
        .items
        .iter()
        .map(|item| item.state.as_known().unwrap())
        .collect();
    assert_eq!(
        states,
        [
            State::Done,
            State::Doing,
            State::Todo,
            State::Failed,
            State::Skipped
        ]
    );
    assert_eq!(checklist.items[0].note, None);
    assert_eq!(checklist.items[1].text, "Count");
    assert_eq!(checklist.items[1].note.as_deref(), Some("now"));
    assert_eq!(progress.label, "Todos done");
    assert_eq!(progress.value, 111.125);
    assert_eq!(progress.max, 282.0);
    assert_eq!(progress.note.as_deref(), Some("in files"));
    assert_eq!(progress.tone, PanelTone::Info);
    assert_eq!(stats.items[0].label, "Markdown files");
    assert_eq!(stats.items[0].value, "58");
    assert_eq!(stats.items[0].tone, PanelTone::Unspecified);
    assert_eq!(stats.items[1].tone, PanelTone::Warn);
    assert_eq!(fields.rows[0].label, "File");
    assert_eq!(fields.rows[0].value, "TODO.md");
    assert!(fields.rows[0].mono);
    assert_eq!(fields.rows[0].tone, PanelTone::Bad);
    assert_eq!(list.items[0].text, "No errors");
    assert_eq!(list.items[0].tone, PanelTone::Good);
    assert_eq!(list.items[0].note.as_deref(), Some("today"));
    assert_eq!(text.text, "**Ready** and `set`");
    assert_eq!(table.columns, ["Folder", "Count"]);
    assert_eq!(table.rows[0].cells, ["docs", "58"]);
    assert_eq!(table.align, [Align::Left, Align::Right]);
    assert_eq!(widget.id, "01234567-89ab-cdef-0123-456789abcdef");
    assert_eq!(widget.title.as_deref(), Some("Breakdown"));
    let results = widget
        .data
        .as_option()
        .unwrap()
        .get("results")
        .unwrap()
        .as_list()
        .unwrap();
    let first = results.values[0].as_struct().unwrap();
    assert_eq!(first.get("name").unwrap().as_str(), Some("first"));
    assert_eq!(first.get("value").unwrap().as_number(), Some(0.3125));
    assert_eq!(first.get("ok").unwrap().as_bool(), Some(true));
    assert!(results.values[1].is_null());

    // Each change resends the whole panel in first-published order.
    caller
        .panel(
            "set",
            json!({"id": "before-demo", "title": "Second", "blocks": []}),
        )
        .unwrap();
    let published = next_panel(&mut watch).await;
    assert_eq!(published.sections[0], *section);
    assert_eq!(published.sections[1].id, "before-demo");
    assert!(published.sections[1].badge.is_unset());
    let mut later = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        next_snapshot(&mut later).await.panel.as_option(),
        Some(&published)
    );
    hosted.finish(&server).await;
}

#[tokio::test]
async fn deep_panel_widget_data_cannot_break_binary_watch_or_snapshot() {
    use pb::__buffa::oneof::panel_block::Kind;

    let (dir, server, factory) = fixture();
    factory.agents_enabled.store(true, Ordering::SeqCst);
    let hosted = Hosted::start(&server, &dir.path().join("run/panel-depth.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap();
    let nested = |n| (0..n).fold(Value::Null, |value, _| json!({"next": value}));
    agents.caller(bruh_agents::ROOT).panel("set", json!({"id": "deep", "title": "Depth", "blocks": [
        {"type": "widget", "id": "01234567-89ab-cdef-0123-456789abcdef", "data": nested(31)},
        {"type": "widget", "id": "abcdef01-2345-6789-abcd-ef0123456789", "data": nested(32), "title": "Too deep"},
        {"type": "text", "text": "Still visible"}
    ]})).unwrap();
    let published = next_panel(&mut watch).await;
    let kinds: Vec<_> = published.sections[0]
        .blocks
        .iter()
        .filter_map(|block| block.kind.as_ref())
        .collect();
    let [
        Kind::Widget(fits),
        Kind::Widget(too_deep),
        Kind::Text(neighbor),
    ] = kinds.as_slice()
    else {
        panic!("expected both widgets and the following block")
    };
    let mut value = fits.data.as_option().unwrap().get("next").unwrap();
    for _ in 1..31 {
        value = value.as_struct().unwrap().get("next").unwrap();
    }
    assert!(value.is_null());
    assert_eq!(too_deep.id, "abcdef01-2345-6789-abcd-ef0123456789");
    assert_eq!(too_deep.title.as_deref(), Some("Too deep"));
    assert!(too_deep.data.is_unset());
    assert_eq!(neighbor.text, "Still visible");
    let mut later = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        next_snapshot(&mut later).await.panel.as_option(),
        Some(&published)
    );
    hosted.finish(&server).await;
}

#[tokio::test]
async fn runtime_event_details_and_failed_attempt_markers_survive_the_real_watch_producer() {
    use bruh_core::Event;
    use bruh_core::item::Usage;
    use bruh_core::stop::StopOutcome;
    use pb::__buffa::oneof::agent_update::Change;
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"committed successful reply"}]);
    let mut events = vec![
        Event::Usage {
            usage: Usage {
                input: 111,
                cached_input: 22,
                cache_write: 33,
                output: 44,
                reasoning: 17,
            },
            elapsed: Duration::from_millis(456),
            ttft: Some(Duration::from_millis(123)),
            thinking: Vec::new(),
        },
        Event::AuxiliaryUsage {
            usage: Usage {
                input: 211,
                cached_input: 32,
                cache_write: 43,
                output: 54,
                reasoning: 27,
            },
            elapsed: Duration::from_millis(654),
            ttft: Some(Duration::from_millis(321)),
        },
        Event::ReasoningDelta("failed thought".into()),
        Event::TextDelta("failed prose".into()),
        Event::Retry {
            attempt: 2,
            max_retries: 7,
            delay: Duration::from_millis(511),
            error: "retryable fixture error".into(),
            reset_output: true,
        },
        Event::Retry {
            attempt: 3,
            max_retries: 8,
            delay: Duration::from_millis(612),
            error: "auxiliary fixture error".into(),
            reset_output: false,
        },
        Event::Notice {
            source: "fixture-source".into(),
            message: "runtime notice".into(),
        },
        Event::Progress {
            purpose: "Preparing checkpoint".into(),
            completed: 3,
            total: 7,
        },
        Event::Repaired("repaired orphan call".into()),
    ];
    for outcome in [
        StopOutcome::Completed,
        StopOutcome::Continued,
        StopOutcome::Paused,
        StopOutcome::Failed,
    ] {
        events.push(Event::StopEvaluated {
            source: "stop-fixture".into(),
            outcome,
            message: format!("{outcome:?}"),
        });
    }
    *factory.events.lock().unwrap() = Some(events);
    let hosted = Hosted::start(&server, &dir.path().join("run/runtime.sock"));
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "exercise runtime event projection".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let updates = seen(&mut watch, |message| ended(message).is_some()).await;
    let usages: Vec<_> = updates
        .iter()
        .filter_map(|message| status(message)?.last_step_usage.as_option())
        .collect();
    let main = usages.iter().find(|usage| usage.input == 111).unwrap();
    assert_eq!(
        (
            main.cached_input,
            main.cache_write,
            main.output,
            main.reasoning
        ),
        (22, 33, 44, 17)
    );
    assert_eq!(
        (main.elapsed_ms, main.ttft_ms, main.auxiliary),
        (456, Some(123), false)
    );
    let auxiliary = usages.iter().find(|usage| usage.input == 211).unwrap();
    assert_eq!(
        (
            auxiliary.cached_input,
            auxiliary.cache_write,
            auxiliary.output,
            auxiliary.reasoning
        ),
        (32, 43, 54, 27)
    );
    assert_eq!(
        (auxiliary.elapsed_ms, auxiliary.ttft_ms, auxiliary.auxiliary),
        (654, Some(321), true)
    );
    let changes: Vec<_> = updates
        .iter()
        .filter_map(|message| match &message.update {
            Some(Update::Agent(update)) => update.change.as_ref(),
            _ => None,
        })
        .collect();
    let notices: Vec<_> = changes
        .iter()
        .filter_map(|change| match change {
            Change::Notice(notice) => Some(notice),
            _ => None,
        })
        .collect();
    for (attempt, retries, delay, error, reset) in [
        (2, 7, 511, "retryable fixture error", true),
        (3, 8, 612, "auxiliary fixture error", false),
    ] {
        let retry = notices
            .iter()
            .find_map(|notice| {
                notice
                    .retry
                    .as_option()
                    .filter(|retry| retry.attempt == attempt)
            })
            .unwrap();
        assert_eq!(
            (
                retry.max_retries,
                retry.delay_ms,
                retry.error.as_str(),
                retry.reset_output
            ),
            (retries, delay, error, reset)
        );
    }
    assert!(
        notices
            .iter()
            .any(|notice| notice.source.as_deref() == Some("fixture-source")
                && notice.text == "fixture-source: runtime notice")
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.repaired == Some(true) && notice.text == "repaired orphan call")
    );
    for outcome in [
        pb::StopOutcomeKind::Completed,
        pb::StopOutcomeKind::Continued,
        pb::StopOutcomeKind::Paused,
        pb::StopOutcomeKind::Failed,
    ] {
        assert!(
            notices.iter().any(
                |notice| notice
                    .stop_evaluated
                    .as_option()
                    .is_some_and(|stop| stop.source == "stop-fixture"
                        && stop.outcome == outcome
                        && !stop.message.is_empty())
            )
        );
    }
    assert!(changes.iter().any(|change| matches!(change, Change::Progress(progress) if progress.purpose == "Preparing checkpoint" && progress.completed == 3 && progress.total == 7)));
    let sealed: Vec<_> = changes
        .iter()
        .filter_map(|change| match change {
            Change::Entry(entry) if entry.failed_attempt == Some(true) => Some(entry),
            _ => None,
        })
        .collect();
    assert_eq!(
        sealed.len(),
        3,
        "reasoning, prose, and failure label are display-only sealed entries"
    );
    assert!(sealed.iter().any(|entry| matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Reasoning(reasoning)) if reasoning.text == "failed thought")));
    assert!(sealed.iter().any(|entry| matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Message(message)) if message.text == "failed prose")));
    assert!(changes.iter().any(|change| matches!(change, Change::Entry(entry) if entry.failed_attempt.is_none() && matches!(&entry.kind, Some(pb::__buffa::oneof::entry::Kind::Message(message)) if message.text == "committed successful reply"))));
    let snapshot = server.hub.live(&id).unwrap().watch().0;
    assert_eq!(
        snapshot.agents[0]
            .transcript
            .iter()
            .filter(|entry| entry.failed_attempt == Some(true))
            .count(),
        3
    );
    hosted.finish(&server).await;
}

fn server_again(directory: &std::path::Path, factory: Arc<Fixture>) -> Arc<Server> {
    let options = crate::Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        directory.into(),
        directory.join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    Server::new(
        factory,
        Arc::new(bruh_session_store::LocalStore::new(directory).unwrap()),
        options,
    )
}

#[tokio::test]
async fn native_options_survive_genuine_current_and_legacy_cold_reopens_and_restore_rich_results() {
    let (dir, server, factory) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/native.sock"));
    let options = pb::ConversationOptions {
        profile: pb::ConversationProfile::Terminal.into(),
        provider: crate::provider_identity::to_proto(&ProviderId::default_instance("mock")).into(),
        model: "mock-2".into(),
        effort: "high".into(),
        no_context_files: true,
        no_skills: true,
        project_skills: true,
        no_browser: true,
        browser_profile: "/profiles/saved".into(),
        no_desktop: true,
        ..Default::default()
    };
    let id = hosted
        .client
        .create_conversation(pb::CreateConversationRequest {
            options: options.clone().into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    assert_eq!(
        factory.native.lock().unwrap().as_slice(),
        std::slice::from_ref(&options)
    );
    let mut watch = hosted
        .client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let initial = next_snapshot(&mut watch).await;
    assert_eq!(initial.agents[0].status.model, "mock-2");
    assert_eq!(initial.agents[0].status.effort, "high");
    let journal = std::path::PathBuf::from(initial.session_path.unwrap());
    factory.held.release.add_permits(1);
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "persist a rich result".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    let summaries = hosted
        .client
        .list_conversations(pb::ListConversationsRequest::default())
        .await
        .unwrap()
        .into_owned();
    let summary = summaries
        .conversations
        .iter()
        .find(|summary| summary.id == id)
        .unwrap();
    assert!(summary.name.is_none());
    assert!(
        !summary.title.is_empty(),
        "browser fallback title remains independent of actual optional name"
    );
    let named = action(
        &hosted.client,
        &id,
        None,
        bruh_core::action::Action::Name(Some("Saved name".into())),
    )
    .await
    .unwrap();
    seen(&mut watch, |message| {
        finished(message).is_some_and(|finished| finished.action.id == named)
    })
    .await;
    let summaries = hosted
        .client
        .list_conversations(pb::ListConversationsRequest::default())
        .await
        .unwrap()
        .into_owned();
    assert_eq!(
        summaries
            .conversations
            .iter()
            .find(|summary| summary.id == id)
            .unwrap()
            .name
            .as_deref(),
        Some("Saved name")
    );
    hosted.finish(&server).await;
    let loaded = bruh_session_store::LocalStore::new(dir.path()).unwrap();
    let durable = bruh_core::session_store::SessionStore::load(&loaded, &journal).unwrap();
    assert!(
        durable.items.iter().any(|item| matches!(
            item,
            bruh_core::Item::ToolResult {
                presentation: None,
                ..
            }
        )),
        "rich presentation must actually be rebuilt, not supplied by a live handle"
    );

    let conflicting = pb::ConversationOptions {
        profile: pb::ConversationProfile::Browser.into(),
        model: "mock-1".into(),
        ..Default::default()
    };
    for legacy in [false, true] {
        if legacy {
            let sidecar = journal.with_extension("settings.json");
            let mut saved: Value =
                serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
            saved["native"] = json!({
                "profile":"terminal", "provider":"mock/default", "model":"mock-2", "effort":"high",
                "no_context_files":true, "no_skills":true, "project_skills":true, "no_browser":true,
                "browser_profile":"/profiles/saved", "no_desktop":true
            });
            std::fs::write(sidecar, serde_json::to_vec(&saved).unwrap()).unwrap();
        }
        let rebuilt = server_again(dir.path(), factory.clone());
        let reopened = Hosted::start(&rebuilt, &dir.path().join("run/native.sock"));
        let response = reopened
            .client
            .create_conversation(pb::CreateConversationRequest {
                path: Some(journal.display().to_string()),
                options: conflicting.clone().into(),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_owned();
        assert_eq!(response.id, id);
        assert_eq!(
            factory.native.lock().unwrap().last(),
            Some(&options),
            "cold constructor must receive saved options, not conflicting caller options"
        );
        let mut watch = reopened
            .client
            .watch(pb::WatchRequest {
                conversation_id: id.clone(),
                ..Default::default()
            })
            .await
            .unwrap();
        let snapshot = next_snapshot(&mut watch).await;
        assert_eq!(snapshot.agents[0].status.model, "mock-2");
        assert_eq!(snapshot.agents[0].status.effort, "high");
        let result = snapshot.agents[0]
            .transcript
            .iter()
            .find_map(|entry| match &entry.kind {
                Some(pb::__buffa::oneof::entry::Kind::ToolResult(result))
                    if result.id == "waiting" =>
                {
                    Some(result)
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(result.output, "barrier released");
        let presentation: ToolPresentation =
            serde_json::from_str(result.presentation_json.as_deref().unwrap()).unwrap();
        assert!(
            matches!(presentation, ToolPresentation::Diff(diff) if diff.path.as_deref() == Some("barrier.txt") && diff.lines[0].text == "restored rich result")
        );
        reopened.finish(&rebuilt).await;
    }
    assert_eq!(factory.builds.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn typed_service_round_trips_unary_watch_errors_and_resume_over_unix() {
    let (dir, server, factory) = fixture();
    let path = dir.path().join("run/daemon.sock");
    let listener = crate::socket::bind(&path).unwrap();
    let service = connectrpc::ConnectRpcService::new(
        Arc::new(Api::socket(server.clone())).register(connectrpc::Router::new()),
    );
    let stop = tokio_util::sync::CancellationToken::new();
    let stopped = stop.clone();
    let serving = tokio::spawn(crate::socket::serve_unix(listener, service, async move {
        stopped.cancelled().await;
    }));
    let channel = crate::socket::Channel::unix(&path);
    let client = channel.client();
    let account = client
        .get_account(pb::GetAccountRequest::default())
        .await
        .unwrap()
        .into_owned();
    assert_eq!(account.cwd, dir.path().display().to_string());

    let elsewhere = dir.path().join("unlisted-project");
    std::fs::create_dir(&elsewhere).unwrap();
    let created = client
        .create_conversation(pb::CreateConversationRequest {
            cwd: elsewhere.display().to_string(),
            options: pb::ConversationOptions {
                profile: pb::ConversationProfile::CONVERSATION_PROFILE_TERMINAL.into(),
                no_browser: true,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: created.id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let snapshot = next_snapshot(&mut watch).await;
    assert_eq!(
        snapshot.agents[0].status.cwd,
        elsewhere.display().to_string()
    );
    let journal = snapshot.session_path.unwrap();
    assert!(!journal.is_empty());
    assert!(snapshot.inbox.is_set());
    assert!(snapshot.commands.is_set());

    let reopened = client
        .create_conversation(pb::CreateConversationRequest {
            path: Some(journal.clone()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    assert_eq!(reopened.id, created.id);
    let error = client
        .create_conversation(pb::CreateConversationRequest {
            cwd: elsewhere.display().to_string(),
            path: Some(journal.clone()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::InvalidArgument);
    // A journal outside the session directory opens only if it is there.
    let error = client
        .create_conversation(pb::CreateConversationRequest {
            path: Some(dir.path().join("outside.jsonl").display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::InvalidArgument);

    let error = client
        .run_action(pb::RunActionRequest {
            conversation_id: created.id.clone(),
            action: crate::proto_conv::action_to_proto(&bruh_core::action::Action::Resume(
                journal.clone().into(),
            ))
            .into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::FailedPrecondition);
    let error = client
        .run_action(pb::RunActionRequest {
            conversation_id: created.id.clone(),
            action: crate::proto_conv::action_to_proto(&bruh_core::action::Action::Select {
                provider: ProviderId::default_instance("mock"),
                model: "missing".into(),
                effort: None,
            })
            .into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(error.code, connectrpc::ErrorCode::InvalidArgument);

    client
        .run_action(pb::RunActionRequest {
            conversation_id: created.id.clone(),
            action: crate::proto_conv::action_to_proto(
                &bruh_core::action::Action::ChangeDirectory(dir.path().into()),
            )
            .into(),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let message = watch.message().await.unwrap().unwrap().to_owned_message();
            if matches!(message.update, Some(Update::Agent(update)) if matches!(&update.change,
                Some(pb::__buffa::oneof::agent_update::Change::Status(status)) if
                    status.cwd == dir.path().display().to_string()))
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let browser = http_snapshot(&server, &created.id).await;
    assert_eq!(
        browser["snapshot"]["agents"][0]["status"]["cwd"],
        dir.path().display().to_string()
    );
    // The browser and local service share one hub and the same Watch feed:
    // an HTTP message appears on the socket watch, and a socket stop limited
    // to maintenance must not cancel that running conversation turn.
    http(
        &server,
        "Send",
        json!({
            "conversationId": created.id, "text": "hello from HTTP"
        }),
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let message = watch.message().await.unwrap().unwrap().to_owned_message();
            if matches!(message.update, Some(Update::Agent(update)) if matches!(&update.change,
                Some(pb::__buffa::oneof::agent_update::Change::Entry(entry)) if matches!(&entry.kind,
                    Some(pb::__buffa::oneof::entry::Kind::ToolCall(call)) if call.id == "waiting"))) {
                break;
            }
        }
    }).await.unwrap();
    client
        .stop(pb::StopRequest {
            conversation_id: created.id.clone(),
            maintenance_only: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    factory.held.release.add_permits(1);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let message = watch.message().await.unwrap().unwrap().to_owned_message();
            if matches!(message.update, Some(Update::Agent(update)) if matches!(&update.change,
                Some(pb::__buffa::oneof::agent_update::Change::Entry(entry)) if matches!(&entry.kind,
                    Some(pb::__buffa::oneof::entry::Kind::Message(message)) if
                        message.text == "maintenance cancellation kept this turn running"))) {
                break;
            }
        }
    }).await.unwrap();
    let browser = http_snapshot(&server, &created.id).await;
    assert_eq!(browser["snapshot"]["conversationId"], created.id);
    assert!(browser.to_string().contains("hello from HTTP"));
    assert!(
        browser
            .to_string()
            .contains("maintenance cancellation kept this turn running")
    );
    // A persistent Watch must not keep the h2c server alive after shutdown.
    server.close().await;
    stop.cancel();
    tokio::time::timeout(crate::socket::SHUTDOWN_GRACE * 2, serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

fn delta(agent: &str, kind: pb::delta::Kind, text: &str, seq: u64) -> pb::WatchResponse {
    use pb::__buffa::oneof::agent_update::Change;
    pb::WatchResponse {
        seq,
        update: Some(Update::Agent(Box::new(pb::AgentUpdate {
            agent: agent.into(),
            change: Some(Change::Delta(Box::new(pb::Delta {
                kind: kind.into(),
                text: text.into(),
                ..Default::default()
            }))),
            ..Default::default()
        }))),
        ..Default::default()
    }
}

#[test]
fn only_text_of_one_kind_from_one_agent_is_gathered() {
    use pb::delta::Kind;
    let mut gathered = delta("root", Kind::KIND_TEXT, "Hel", 1);
    assert!(is_delta(&gathered));
    assert!(append_delta(
        &mut gathered,
        &delta("root", Kind::KIND_TEXT, "lo", 2)
    ));
    assert_eq!(gathered, delta("root", Kind::KIND_TEXT, "Hello", 2));
    for other in [
        delta("root", Kind::KIND_REASONING, "think", 3),
        delta("helper", Kind::KIND_TEXT, "hi", 3),
        pb::WatchResponse {
            seq: 3,
            update: Some(Update::Heartbeat(Box::default())),
            ..Default::default()
        },
    ] {
        assert!(!append_delta(&mut gathered, &other));
        assert_eq!(gathered, delta("root", Kind::KIND_TEXT, "Hello", 2));
    }
    assert!(!is_delta(&pb::WatchResponse::default()));
}

type ListStream = connectrpc::client::ServerStream<
    <crate::socket::Transport as connectrpc::client::ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchConversationsResponseView<'static>,
>;

/// The next list message that is not a heartbeat.
async fn next_list(
    stream: &mut ListStream,
) -> pb::__buffa::oneof::watch_conversations_response::Update {
    use pb::__buffa::oneof::watch_conversations_response::Update as ListUpdate;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            match message.update.unwrap() {
                ListUpdate::Heartbeat(_) => continue,
                update => return update,
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_conversation_list_streams_changes_from_this_server_and_from_the_store() {
    use pb::__buffa::oneof::watch_conversations_response::Update as ListUpdate;
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"listed"}]);
    let hosted = Hosted::start(&server, &dir.path().join("run/list.sock"));
    let mut list = hosted
        .client
        .watch_conversations(pb::WatchConversationsRequest::default())
        .await
        .unwrap();
    let ListUpdate::Snapshot(first) = next_list(&mut list).await else {
        panic!("the list starts whole");
    };
    assert!(first.conversations.is_empty());

    // A conversation is listed once its journal has a record.
    let (id, mut watch, _) = opened(&hosted.client).await;
    hosted
        .client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "list me".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    let listed = loop {
        let ListUpdate::Changed(changed) = next_list(&mut list).await else {
            panic!("only changes follow the first list");
        };
        assert!(changed.removed.is_empty());
        if let Some(row) = changed.upserted.into_iter().find(|row| row.id == id) {
            break row;
        }
    };
    assert_eq!(listed.cwd, dir.path().display().to_string());

    // A rename through this server, then one written to the store by someone
    // else: each arrives as the whole changed row, and only that row.
    let renamed = hosted
        .client
        .rename_conversation(pb::RenameConversationRequest {
            id: id.clone(),
            title: "Streamed name".into(),
            revision: listed.revision,
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned();
    let ListUpdate::Changed(changed) = next_list(&mut list).await else {
        panic!("a rename is a change");
    };
    assert_eq!(changed.upserted.len(), 1);
    assert_eq!(changed.upserted[0].name.as_deref(), Some("Streamed name"));
    assert_eq!(changed.upserted[0].revision, renamed.revision);
    let path = server.path(&id).unwrap();
    server
        .store
        .rename(&path, renamed.revision, Some("Named elsewhere"))
        .unwrap();
    let ListUpdate::Changed(changed) = next_list(&mut list).await else {
        panic!("a store change is a change");
    };
    assert_eq!(changed.upserted.len(), 1);
    assert_eq!(changed.upserted[0].title, "Named elsewhere");

    // Nobody following: the poller stops.
    drop(list);
    tokio::time::timeout(crate::catalog::POLL * 5, async {
        while server
            .catalog
            .poller
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the poller stops once nobody follows the list");
    drop(watch);
    hosted.finish(&server).await;
}

#[test]
fn list_changes_name_new_changed_and_removed_conversations_once() {
    let row = |id: &str, activity: i64| pb::ConversationSummary {
        id: id.into(),
        title: format!("{id} title"),
        activity,
        ..Default::default()
    };
    let mut sent = std::collections::HashMap::new();
    let first = crate::catalog::changes(&mut sent, &[row("a", 2), row("b", 1)]).unwrap();
    assert_eq!(first.upserted, vec![row("a", 2), row("b", 1)]);
    assert!(crate::catalog::changes(&mut sent, &[row("a", 2), row("b", 1)]).is_none());
    let next = crate::catalog::changes(&mut sent, &[row("b", 3), row("c", 0)]).unwrap();
    assert_eq!(next.upserted, vec![row("b", 3), row("c", 0)]);
    assert_eq!(next.removed, vec!["a".to_string()]);
    assert!(crate::catalog::changes(&mut sent, &[row("b", 3), row("c", 0)]).is_none());
}

#[test]
fn task_output_messages_are_bounded_and_end_only_with_the_last_piece() {
    use bruh_core::task::output::{Chunk, Read, Stream};
    let piece = "x".repeat(100 * 1024);
    let chunks: Vec<_> = (0..4u64)
        .map(|i| Chunk {
            stream: if i % 2 == 0 {
                Stream::Stdout
            } else {
                Stream::Stderr
            },
            offset: i * piece.len() as u64,
            text: piece.clone(),
        })
        .collect();
    let read = Read {
        chunks: chunks.clone(),
        end: 4 * piece.len() as u64,
        ended: true,
    };
    // Two pieces fit; the rest follows from where they stopped.
    let (first, end, ended) = task_output_message(read);
    assert_eq!(first.chunks.len(), 2);
    assert_eq!(end, 2 * piece.len() as u64);
    assert!(!ended && !first.ended);
    assert_eq!(
        first.chunks[1].stream.as_known(),
        Some(pb::TaskOutputStream::TASK_OUTPUT_STREAM_STDERR)
    );
    let (last, end, ended) = task_output_message(Read {
        chunks: chunks[2..].to_vec(),
        end: 4 * piece.len() as u64,
        ended: true,
    });
    assert_eq!(last.chunks.len(), 2);
    assert_eq!(end, 4 * piece.len() as u64);
    assert!(ended && last.ended);
    // One piece larger than a message still goes, alone.
    let (one, _, _) = task_output_message(Read {
        chunks: vec![Chunk {
            stream: Stream::Stdout,
            offset: 0,
            text: "y".repeat(TASK_OUTPUT_MESSAGE + 1),
        }],
        end: TASK_OUTPUT_MESSAGE as u64 + 1,
        ended: false,
    });
    assert_eq!(one.chunks.len(), 1);
}

/// `CreateConversation.journal` writes a socket client's conversation where it
/// says, outside the session directory; `path` opens it again as the same
/// conversation; `SwitchSession` leaves the conversation's own journal to the
/// client (RFC 0037, stage 2).
#[tokio::test]
async fn socket_clients_write_and_open_journals_outside_the_session_directory() {
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"written elsewhere"}]);
    let hosted = Hosted::start(&server, &dir.path().join("run/journals.sock"));
    let client = &hosted.client;
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let journal = elsewhere.join("mine.jsonl");
    let create = pb::CreateConversationRequest {
        journal: Some(journal.display().to_string()),
        cwd: dir.path().display().to_string(),
        ..Default::default()
    };
    let id = client
        .create_conversation(create.clone())
        .await
        .unwrap()
        .into_owned()
        .id;
    assert!(id.starts_with("file-mine-"), "{id}");
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    next_snapshot(&mut watch).await;
    client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "write it".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    let written = std::fs::read_to_string(&journal).unwrap();
    assert!(written.contains("written elsewhere"), "{written}");

    // Named again, it is the same conversation; created again, refused.
    let again = client
        .create_conversation(pb::CreateConversationRequest {
            path: Some(journal.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    assert_eq!(again, id);
    let refused = client.create_conversation(create).await.unwrap_err();
    assert!(
        refused
            .message
            .as_deref()
            .unwrap_or_default()
            .contains("already exists"),
        "{refused:?}"
    );
    let own = client
        .switch_session(pb::SwitchSessionRequest {
            conversation_id: id.clone(),
            path: journal.display().to_string(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(
        own.code,
        crate::socket::ErrorCode::InvalidArgument,
        "{own:?}"
    );
    drop(watch);

    // In the session directory too, a daemon writes exactly where it was
    // asked, not `web-<name>.jsonl`.
    let notes = dir.path().join("sessions/notes.jsonl");
    let id = client
        .create_conversation(pb::CreateConversationRequest {
            journal: Some(notes.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    assert_eq!(id, "notes");
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    next_snapshot(&mut watch).await;
    client
        .send(pb::SendRequest {
            conversation_id: id,
            text: "write it".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    seen(&mut watch, |message| ended(message).is_some()).await;
    assert!(notes.is_file());
    assert!(!dir.path().join("sessions/web-notes.jsonl").exists());
    drop(watch);
    hosted.finish(&server).await;
}

/// What only a local socket client may do is refused to the browser, with
/// nothing written or linked.
#[tokio::test]
async fn the_browser_cannot_write_journals_switch_sessions_or_touch_browser_profiles() {
    let (dir, server, _factory) = fixture();
    let journal = dir.path().join("elsewhere.jsonl");
    for (method, message) in [
        (
            "CreateConversation",
            json!({"journal": journal.display().to_string()}),
        ),
        (
            "SwitchSession",
            json!({"conversationId": "any", "path": journal.display().to_string()}),
        ),
        ("ListBrowserProfiles", json!({"conversationId": "any"})),
        (
            "SetBrowserProfile",
            json!({"conversationId": "any", "unlink": true}),
        ),
    ] {
        assert_eq!(
            http(&server, method, message).await.unwrap_err(),
            "invalid_argument",
            "{method}"
        );
    }
    assert!(!journal.exists());
}

/// A copy (`journal` with `path`) replays the source's history and never
/// continues a turn the source was cut off in: that turn is the source's.
#[tokio::test]
async fn a_copied_journal_does_not_continue_the_sources_cut_off_turn() {
    use bruh_core::durable::{Durable, Fact};
    use bruh_core::session::SessionRecord;
    use bruh_core::session_store::SessionStore;
    let (dir, server, factory) = fixture();
    factory.script.lock().unwrap()["steps"] = json!([{"text":"continued the source's turn"}]);
    let hosted = Hosted::start(&server, &dir.path().join("run/copy.sock"));
    let client = &hosted.client;
    let store = bruh_session_store::LocalStore::new(dir.path()).unwrap();
    let source = dir.path().join("elsewhere/source.jsonl");
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    let mut writer = store
        .create(
            &source,
            &bruh_core::session::Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.path().display().to_string(),
            },
        )
        .unwrap();
    writer
        .append(&bruh_core::Item::user("cut off question"))
        .unwrap();
    writer
        .append_records(&[
            SessionRecord::Durable(Fact::TurnStarted),
            SessionRecord::Durable(Fact::RequestAccepted {
                from: "root".into(),
                id: "7".into(),
            }),
        ])
        .unwrap();
    drop(writer);
    let copy = dir.path().join("elsewhere/copy.jsonl");
    let id = client
        .create_conversation(pb::CreateConversationRequest {
            journal: Some(copy.display().to_string()),
            path: Some(source.display().to_string()),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    let mut watch = client
        .watch(pb::WatchRequest {
            conversation_id: id,
            ..Default::default()
        })
        .await
        .unwrap();
    let snapshot = next_snapshot(&mut watch).await;
    assert!(snapshot.running_turn.is_none(), "{snapshot:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let copied = std::fs::read_to_string(&copy).unwrap();
    assert!(copied.contains("cut off question"), "{copied}");
    assert!(!copied.contains("continued the source's turn"), "{copied}");
    let original = std::fs::read_to_string(&source).unwrap();
    assert!(!original.contains("continued"), "{original}");
    let source_records = store.load(&source).unwrap().records;
    assert!(Durable::fold(&source_records).owed.contains_key("7"));
    let copy_records = store.load(&copy).unwrap().records;
    assert_eq!(
        &copy_records[..source_records.len()],
        source_records.as_slice()
    );
    assert!(Durable::fold(&copy_records).owed.is_empty());
    drop(watch);
    hosted.finish(&server).await;
}
