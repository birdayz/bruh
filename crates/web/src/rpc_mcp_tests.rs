//! A conversation's MCP servers reach an attached terminal on Watch, and its
//! Ctrl-M actions reach the application, over the local socket only. The
//! host's reach the browser's home page on WatchHost.

use super::*;

struct Servers {
    servers: tokio::sync::watch::Sender<Arc<[pb::McpServer]>>,
    actions: Mutex<Vec<(String, u64, pb::McpAction)>>,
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
async fn mcp_servers_are_watched_and_acted_on_through_the_socket_only() {
    let (dir, server, factory) = fixture();
    let (servers, _) = tokio::sync::watch::channel::<Arc<[pb::McpServer]>>(Arc::new([mcp_server(
        "files",
        1,
        pb::McpServerState::MCP_SERVER_STATE_APPLYING,
    )]));
    let mcp = Arc::new(Servers {
        servers,
        actions: Mutex::new(vec![]),
    });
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

    // A browser cannot edit the daemon's MCP configuration.
    let refused = http(
        &server,
        "RunMcpAction",
        json!({"conversationId": id, "serverId": "files", "generation": 2, "action": "MCP_ACTION_DISABLE"}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused, "permission_denied");
    assert_eq!(mcp.actions.lock().unwrap().len(), 2);
    hosted.finish(&server).await;
}

type HostStream = connectrpc::client::ServerStream<
    <crate::socket::Transport as connectrpc::client::ClientTransport>::ResponseBody,
    pb::__buffa::view::WatchHostResponseView<'static>,
>;

/// The next host list, skipping heartbeats.
async fn next_servers(stream: &mut HostStream) -> Vec<pb::McpServer> {
    use pb::__buffa::oneof::watch_host_response::Update as HostUpdate;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let message = stream.message().await.unwrap().unwrap().to_owned_message();
            match message.update.unwrap() {
                HostUpdate::Heartbeat(_) => continue,
                HostUpdate::Mcp(list) => return list.servers,
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn the_home_page_watches_the_hosts_mcp_servers_without_a_conversation() {
    let (dir, server, factory) = fixture();
    let (servers, _) = tokio::sync::watch::channel::<Arc<[pb::McpServer]>>(Arc::new([mcp_server(
        "files",
        1,
        pb::McpServerState::MCP_SERVER_STATE_APPLYING,
    )]));
    let mcp = Arc::new(Servers {
        servers,
        actions: Mutex::new(vec![]),
    });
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
