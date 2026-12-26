use super::*;
use crate::proto::bruh::web::v1 as pb;
use bruh_core::provider::ProviderId;
use bruh_core::session::Meta;
use bruh_core::session_store::SessionStore;
use pb::__buffa::oneof::watch_response::Update;
use std::path::PathBuf;
use std::sync::Mutex;

pub(super) struct SwitchFactory {
    providers: bruh_core::provider::Providers,
    scripts: Mutex<Vec<String>>,
}

impl SwitchFactory {
    pub(super) fn new(scripts: Vec<String>) -> Self {
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(Arc::new(Mock::new(
            serde_json::from_str(r#"{"steps":[{"text":"default"}]}"#).unwrap(),
        )));
        Self {
            providers,
            scripts: Mutex::new(scripts),
        }
    }
}

#[async_trait::async_trait]
impl Factory for SwitchFactory {
    async fn create(&self, cwd: PathBuf) -> Result<SessionAgent> {
        let script = {
            let mut list = self.scripts.lock().unwrap();
            if list.is_empty() {
                r#"{"steps":[{"text":"fallback"}]}"#.to_string()
            } else {
                list.remove(0)
            }
        };
        let provider = Arc::new(Mock::new(serde_json::from_str(&script).unwrap()));
        let reg = bruh_core::Registry::new();
        let ts = Arc::new(bruh_script::TypeScriptTool::new(
            bruh_script::Limits::default(),
        ));
        reg.register(ts.clone(), ts.definition()).unwrap();
        let mut agent = Agent::new(provider, reg, ToolCtx { cwd });
        agent.set_providers(self.providers.clone());
        Ok(SessionAgent {
            agent,
            resources: None,
            agents: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn bruh_core::Provider>> {
        let default = ProviderId::default_instance("mock");
        self.providers
            .get(id.unwrap_or(&default))
            .ok_or_else(|| anyhow::anyhow!("missing provider"))
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        vec![ProviderChoice {
            id: ProviderId::default_instance("mock"),
            available: true,
        }]
    }
    fn execution_host(
        &self,
        inbox: bruh_core::inbox::Inbox,
        store: Arc<dyn SessionStore>,
        messenger: Option<Arc<dyn bruh_core::messaging::SessionMessenger>>,
        switcher: Option<Arc<dyn bruh_core::switching::SessionSwitcher>>,
    ) -> Option<Arc<dyn bruh_core::execution::Host>> {
        let mut host = bruh_script::HarnessHost::new(self.providers.clone(), inbox, Some(store));
        if let Some(m) = messenger {
            host = host.with_messenger(m);
        }
        if let Some(s) = switcher {
            host = host.with_switcher(s);
        }
        Some(Arc::new(host))
    }
}

#[tokio::test]
async fn socket_catalog_lists_hosted_deferred_journals_and_fences_join() {
    use crate::connect::bruh::web::v1::BruhServiceExt as _;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.to_path_buf(),
        dir.join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let store = bruh_session_store::LocalStore::new(dir).unwrap();
    let server = Server::new(
        Arc::new(SwitchFactory::new(vec![])),
        Arc::new(store),
        options,
    );
    let source = server.hub.create(&server, None).await.unwrap();
    let socket = connectrpc::ConnectRpcService::new(
        Arc::new(crate::rpc::Api::socket(server.clone())).register(connectrpc::Router::new()),
    );
    let socket_rpc = |method: &str, message: Value| {
        let socket = socket.clone();
        let mut req = rpc_request(method, message);
        *req.uri_mut() = format!("/bruh.web.v1.BruhService/{method}")
            .parse()
            .unwrap();
        async move { rpc_reply(socket.oneshot(req).await.unwrap().map(Body::new)).await }
    };
    let outside = dir.join("outside.jsonl");
    let opened = socket_rpc("CreateConversation", json!({"journal": outside}))
        .await
        .unwrap();
    let target = opened["id"].as_str().unwrap();
    let catalog = socket_rpc("ListConversations", json!({})).await.unwrap();
    let rows = catalog["conversations"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let path = rows.iter().find(|row| row["id"] == target).unwrap()["path"]
        .as_str()
        .unwrap();
    assert!(!PathBuf::from(path).exists());
    let browser = ok(&server, "ListConversations", json!({})).await;
    assert!(
        browser["conversations"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    for (generation, expected) in [
        (source.generation() + 1, "failed_precondition"),
        (source.generation(), "already_exists"),
    ] {
        assert_eq!(
            socket_rpc(
                "SwitchSession",
                json!({
                    "conversationId": source.id,
                    "generation": generation.to_string(),
                    "path": path,
                })
            )
            .await
            .unwrap_err(),
            expected
        );
    }
    let joined = socket_rpc("CreateConversation", json!({"path": path}))
        .await
        .unwrap();
    assert_eq!(joined["id"], target);
    assert!(!outside.exists());

    let saved = dir.join("saved-external.jsonl");
    let mut writer = server
        .store
        .create(
            &saved,
            &Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.display().to_string(),
            },
        )
        .unwrap();
    writer.append(&bruh_core::Item::user("saved")).unwrap();
    writer.sync().unwrap();
    drop(writer);
    let saved_entry = socket_rpc("CreateConversation", json!({"path": saved}))
        .await
        .unwrap();
    server.hub.close_all().await;
    let catalog = socket_rpc("ListConversations", json!({})).await.unwrap();
    let rows = catalog["conversations"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], saved_entry["id"]);
    assert_eq!(rows[0]["path"], saved.to_str().unwrap());
    server.close().await;
}

#[tokio::test]
async fn daemon_session_switch_redirects_watchers_delivers_handoff_and_closes_source() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = tmp.path().join("project");
    let sessions = tmp.path().join("sessions");
    std::fs::create_dir_all(&workdir).unwrap();
    std::fs::create_dir_all(&sessions).unwrap();

    let target_path = sessions.join("web-target-session.jsonl");
    let store = bruh_session_store::LocalStore::new(tmp.path()).unwrap();
    let meta = Meta {
        provider: ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        cwd: workdir.display().to_string(),
    };
    let mut w = store.create(&target_path, &meta).unwrap();
    w.append(&bruh_core::Item::user("earlier question"))
        .unwrap();
    w.append(&bruh_core::Item::assistant("earlier answer"))
        .unwrap();
    w.sync().unwrap();
    drop(w);
    store
        .rename(&target_path, 0, Some("Auth refactor"))
        .unwrap();

    // Script A searches for Auth refactor and switches with a handoff; target B answers the handoff.
    let source_script = serde_json::json!({
        "steps": [
            {
                "calls": [{
                    "id": "call-switch",
                    "name": "script",
                    "args": serde_json::json!({
                        "source": "const { sessions: list } = await sessions.search({ query: 'Auth refactor' }); const target = list.find(s => !s.current); if (!target) throw new Error('missing target'); return await sessions.switch({ id: target.id, handoff: 'Check token refresh middleware.' });"
                    }).to_string()
                }]
            },
            {"text": "Switching to Auth refactor now."}
        ]
    }).to_string();
    let target_script = serde_json::json!({
        "steps": [
            {"text": "Checked token refresh middleware."}
        ]
    })
    .to_string();

    let factory = Arc::new(SwitchFactory::new(vec![source_script, target_script]));
    let options = Options::new(
        "127.0.0.1:0".parse().unwrap(),
        workdir.clone(),
        sessions.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(factory, Arc::new(store), options);

    let source = server
        .hub
        .create(&server, Some(workdir.clone()))
        .await
        .unwrap();
    let source_id = source.id.clone();
    let (_snap, mut updates) = source.watch();

    source
        .send("", "Find Auth refactor and switch into it".into(), false)
        .await
        .unwrap();

    // Observe Preparing -> Closing -> Switched on source watch stream.
    let mut states = Vec::new();
    let mut switched_to = String::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(msg) = updates.recv().await {
            if let Some(Update::SessionSwitch(sw)) = &msg.update
                && let Some(st) = sw.state.as_known()
            {
                states.push(st);
                if st == pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED {
                    switched_to = sw.target_conversation_id.clone();
                    break;
                }
            }
        }
    })
    .await
    .expect("timed out waiting for SessionSwitch::SWITCHED");

    assert_eq!(switched_to, "target-session");
    assert!(
        states.contains(&pb::SessionSwitchState::SESSION_SWITCH_STATE_PREPARING),
        "{states:?}"
    );
    assert!(
        states.contains(&pb::SessionSwitchState::SESSION_SWITCH_STATE_CLOSING),
        "{states:?}"
    );
    assert_eq!(
        states.last().copied(),
        Some(pb::SessionSwitchState::SESSION_SWITCH_STATE_SWITCHED)
    );

    // Source closes and releases hub slot + tombstone redirects Watch(source_id).
    tokio::time::timeout(Duration::from_secs(5), async {
        while server.hub.live_any(&source_id).is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("source conversation did not close");
    let redirect = server
        .hub
        .redirect(&source_id)
        .expect("redirect tombstone recorded");
    assert_eq!(redirect.0, "target-session");

    // Target conversation received provenance-wrapped handoff (agent origin, human_turns unchanged) and replied.
    let target = server.hub.get(&server, "target-session").await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (snap, _) = target.watch();
            let has_reply = snap.agents[0].transcript.iter().any(|e| {
                matches!(&e.kind, Some(pb::__buffa::oneof::entry::Kind::Message(m)) if m.text.contains("Checked token refresh middleware."))
            });
            if has_reply {
                assert_eq!(snap.human_turns, Some(1), "handoff must not increment human_turns");
                let has_handoff = snap.agents[0].transcript.iter().any(|e| {
                    matches!(&e.kind, Some(pb::__buffa::oneof::entry::Kind::Message(m))
                        if m.sender.as_option().is_some_and(|s| s.header.starts_with("[session handoff from ")
                            && s.kind.as_known() == Some(pb::agent_sender::Kind::KIND_HANDOFF))
                            && m.text.contains("Check token refresh middleware."))
                });
                assert!(has_handoff, "handoff provenance header missing");
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("target did not process handoff");

    server.close().await;
}
