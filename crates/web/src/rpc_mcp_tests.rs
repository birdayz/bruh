//! A conversation's MCP servers reach an attached terminal on Watch, and its
//! Ctrl-M actions reach the application. The host's reach the browser's home
//! page on WatchHost, where a browser also acts on and configures them.

use super::*;

struct Servers {
    servers: tokio::sync::watch::Sender<Arc<[pb::McpServer]>>,
    actions: Mutex<Vec<(String, u64, pb::McpAction)>>,
    settings: tokio::sync::watch::Sender<pb::McpSettings>,
    saves: Mutex<Vec<Save>>,
}

/// A server saved: its name, the generation named, and its configuration.
type Save = (String, Option<u64>, Option<pb::McpServerConfig>);

impl Servers {
    fn new(servers: tokio::sync::watch::Sender<Arc<[pb::McpServer]>>) -> Self {
        Self {
            servers,
            actions: Mutex::new(vec![]),
            settings: tokio::sync::watch::channel(pb::McpSettings::default()).0,
            saves: Mutex::new(vec![]),
        }
    }
}

impl crate::McpServers for Servers {
    fn subscribe(&self) -> tokio::sync::watch::Receiver<Arc<[pb::McpServer]>> {
        self.servers.subscribe()
    }

    fn action(
        &self,
        id: String,
        generation: u64,
        action: pb::McpAction,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
        let current = self
            .servers
            .borrow()
            .iter()
            .any(|server| server.id == id && server.generation == generation);
        self.actions.lock().unwrap().push((id, generation, action));
        Box::pin(async move {
            anyhow::ensure!(current, "MCP selection changed; select it again");
            Ok(())
        })
    }

    fn settings(&self) -> Option<tokio::sync::watch::Receiver<pb::McpSettings>> {
        Some(self.settings.subscribe())
    }

    fn save(
        &self,
        id: String,
        generation: Option<u64>,
        config: Option<pb::McpServerConfig>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
        self.saves.lock().unwrap().push((id, generation, config));
        Box::pin(async { Ok(()) })
    }

    fn save_settings(
        &self,
        settings: pb::McpSettings,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>> {
        self.settings.send_replace(settings);
        Box::pin(async { Ok(()) })
    }
}

fn mcp_server(id: &str, generation: u64, state: pb::McpServerState) -> pb::McpServer {
    pb::McpServer {
        id: id.into(),
        generation,
        state: state.into(),
        transport: "stdio".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_conversations_mcp_servers_are_watched_and_acted_on() {
    let (dir, server, factory) = fixture();
    let (servers, _) = tokio::sync::watch::channel::<Arc<[pb::McpServer]>>(Arc::new([mcp_server(
        "files",
        1,
        pb::McpServerState::MCP_SERVER_STATE_APPLYING,
    )]));
    let mcp = Arc::new(Servers::new(servers));
    *factory.mcp.lock().unwrap() = Some(mcp.clone());
    let hosted = Hosted::start(&server, &dir.path().join("run/mcp.sock"));
    let (id, mut watch, snapshot) = opened(&hosted.client).await;

    let shown = snapshot
        .mcp
        .as_option()
        .expect("the snapshot has MCP servers");
    assert_eq!(shown.servers.len(), 1);
    assert_eq!(shown.servers[0].id, "files");

    mcp.servers.send_replace(Arc::new([mcp_server(
        "files",
        2,
        pb::McpServerState::MCP_SERVER_STATE_READY,
    )]));
    seen(&mut watch, |message| {
        matches!(message.update.as_ref(), Some(Update::Mcp(list))
            if list.servers.len() == 1
                && list.servers[0].generation == 2
                && list.servers[0].state.as_known() == Some(pb::McpServerState::MCP_SERVER_STATE_READY))
    })
    .await;

    let act = |generation, action: pb::McpAction| {
        hosted.client.run_mcp_action(pb::RunMcpActionRequest {
            conversation_id: id.clone(),
            server_id: "files".into(),
            generation,
            action: action.into(),
            ..Default::default()
        })
    };
    act(2, pb::McpAction::MCP_ACTION_RECONNECT).await.unwrap();
    // A selection the server has moved on from fails as data for the panel.
    let stale = act(1, pb::McpAction::MCP_ACTION_DISABLE).await.unwrap_err();
    assert!(
        stale
            .message
            .unwrap_or_default()
            .contains("select it again"),
        "a stale generation is refused"
    );
    let unknown = act(2, pb::McpAction::MCP_ACTION_UNSPECIFIED)
        .await
        .unwrap_err();
    assert_eq!(unknown.code, connectrpc::ErrorCode::InvalidArgument);
    assert_eq!(
        *mcp.actions.lock().unwrap(),
        vec![
            ("files".to_string(), 2, pb::McpAction::MCP_ACTION_RECONNECT),
            ("files".to_string(), 1, pb::McpAction::MCP_ACTION_DISABLE),
        ]
    );

    // A browser may act on them too.
    http(
        &server,
        "RunMcpAction",
        json!({"conversationId": id, "serverId": "files", "generation": 2, "action": "MCP_ACTION_DISABLE"}),
    )
    .await
    .unwrap();
    assert_eq!(mcp.actions.lock().unwrap().len(), 3);
    hosted.finish(&server).await;
}

#[tokio::test]
async fn a_browser_acts_on_and_configures_the_hosts_servers_without_a_conversation() {
    let (dir, server, factory) = fixture();
    let (servers, _) = tokio::sync::watch::channel::<Arc<[pb::McpServer]>>(Arc::new([mcp_server(
        "files",
        3,
        pb::McpServerState::MCP_SERVER_STATE_READY,
    )]));
    let mcp = Arc::new(Servers::new(servers));
    *factory.mcp.lock().unwrap() = Some(mcp.clone());
    let hosted = Hosted::start(&server, &dir.path().join("run/host-edit.sock"));

    http(
        &server,
        "RunMcpAction",
        json!({"serverId": "files", "generation": 3, "action": "MCP_ACTION_RECONNECT"}),
    )
    .await
    .unwrap();
    assert_eq!(
        *mcp.actions.lock().unwrap(),
        vec![("files".to_string(), 3, pb::McpAction::MCP_ACTION_RECONNECT)]
    );

    http(
        &server,
        "SaveMcpServer",
        json!({"serverId": "files", "generation": 3, "config": {
            "enabled": true,
            "catalogTtl": {"never": true},
            "stdio": {"command": "files-mcp", "args": ["--root", "/srv"],
                      "env": [{"name": "TOKEN"}, {"name": "LEVEL", "value": "debug"}]}
        }}),
    )
    .await
    .unwrap();
    http(
        &server,
        "SaveMcpServer",
        json!({"serverId": "web", "config": {"http": {"url": "https://web.example/mcp"}}}),
    )
    .await
    .unwrap();
    http(
        &server,
        "RemoveMcpServer",
        json!({"serverId": "files", "generation": 3}),
    )
    .await
    .unwrap();
    let missing = http(&server, "SaveMcpServer", json!({"serverId": "files"}))
        .await
        .unwrap_err();
    assert_eq!(missing, "invalid_argument");
    {
        use pb::__buffa::oneof::mcp_server_config::Transport;
        let saves = mcp.saves.lock().unwrap();
        assert_eq!(saves.len(), 3);
        let (id, generation, config) = &saves[0];
        assert_eq!((id.as_str(), *generation), ("files", Some(3)));
        let config = config.as_ref().unwrap();
        assert!(config.catalog_ttl.as_option().unwrap().never);
        let Some(Transport::Stdio(stdio)) = &config.transport else {
            panic!("stdio")
        };
        assert_eq!(stdio.args, ["--root", "/srv"]);
        assert_eq!(stdio.env[0].value, None, "a value left out stays unsaid");
        assert_eq!(stdio.env[1].value.as_deref(), Some("debug"));
        assert_eq!((saves[1].0.as_str(), saves[1].1), ("web", None));
        assert!(matches!(
            saves[1].2.as_ref().unwrap().transport,
            Some(Transport::Http(_))
        ));
        assert_eq!(saves[2], ("files".to_string(), Some(3), None));
    }

    // Settings reach the home page, and so does a change to them.
    let mut host = hosted
        .client
        .watch_host(pb::WatchHostRequest::default())
        .await
        .unwrap();
    let first = next_list(&mut host).await;
    assert_eq!(first.settings.as_option().unwrap().max_output_bytes, 0);
    http(
        &server,
        "SaveMcpSettings",
        json!({"settings": {"maxOutputBytes": 4096, "toolsMcpOnly": true}}),
    )
    .await
    .unwrap();
    let next = next_list(&mut host).await;
    let settings = next.settings.as_option().unwrap();
    assert_eq!(settings.max_output_bytes, 4096);
    assert!(settings.tools_mcp_only);
    assert_eq!(next.servers.len(), 1);
    drop(host);
    hosted.finish(&server).await;
}

type HostStream = connectrpc::client::ServerStream<
    <crate::socket::Transport as connectrpc::client::ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchHostResponseView<'static>,
>;

/// The next host list, skipping heartbeats.
async fn next_list(stream: &mut HostStream) -> pb::McpServerList {
    use pb::__buffa::oneof::watch_host_response::Update as HostUpdate;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            match message.update.unwrap() {
                HostUpdate::Heartbeat(_) => continue,
                HostUpdate::Mcp(list) => return *list,
            }
        }
    })
    .await
    .unwrap()
}

/// The servers of the next host list.
async fn next_servers(stream: &mut HostStream) -> Vec<pb::McpServer> {
    next_list(stream).await.servers
}

#[tokio::test]
async fn the_home_page_watches_the_hosts_mcp_servers_without_a_conversation() {
    let (dir, server, factory) = fixture();
    let (servers, _) = tokio::sync::watch::channel::<Arc<[pb::McpServer]>>(Arc::new([mcp_server(
        "files",
        1,
        pb::McpServerState::MCP_SERVER_STATE_APPLYING,
    )]));
    let mcp = Arc::new(Servers::new(servers));
    *factory.mcp.lock().unwrap() = Some(mcp.clone());
    let hosted = Hosted::start(&server, &dir.path().join("run/host.sock"));
    let mut host = hosted
        .client
        .watch_host(pb::WatchHostRequest::default())
        .await
        .unwrap();
    let first = next_servers(&mut host).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, "files");
    mcp.servers.send_replace(Arc::new([
        mcp_server("files", 2, pb::McpServerState::MCP_SERVER_STATE_READY),
        mcp_server("web", 1, pb::McpServerState::MCP_SERVER_STATE_DEGRADED),
    ]));
    let next = next_servers(&mut host).await;
    assert_eq!(
        next.iter()
            .map(|s| (s.id.as_str(), s.generation))
            .collect::<Vec<_>>(),
        [("files", 2), ("web", 1)]
    );
    assert_eq!(
        factory.builds.load(Ordering::SeqCst),
        0,
        "no conversation was built"
    );
    drop(host);
    hosted.finish(&server).await;
}

#[tokio::test]
async fn a_host_without_mcp_shows_none() {
    let (dir, server, _) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/host-none.sock"));
    let mut host = hosted
        .client
        .watch_host(pb::WatchHostRequest::default())
        .await
        .unwrap();
    assert!(next_servers(&mut host).await.is_empty());
    drop(host);
    hosted.finish(&server).await;
}

#[tokio::test]
async fn a_conversation_without_an_mcp_runtime_says_so() {
    let (dir, server, _) = fixture();
    let hosted = Hosted::start(&server, &dir.path().join("run/no-mcp.sock"));
    let (id, _watch, snapshot) = opened(&hosted.client).await;
    assert!(!snapshot.mcp.is_set());
    let refused = hosted
        .client
        .run_mcp_action(pb::RunMcpActionRequest {
            conversation_id: id,
            server_id: "files".into(),
            generation: 1,
            action: pb::McpAction::MCP_ACTION_RECONNECT.into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        refused
            .message
            .unwrap_or_default()
            .contains("no MCP runtime")
    );
    hosted.finish(&server).await;
}
