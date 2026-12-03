//! Cache resume through the authenticated router and real agent lifecycle.
use super::*;

fn cursor(agent: &Value) -> Value {
    let start = agent["transcriptStart"]
        .as_str()
        .unwrap_or("0")
        .parse::<u64>()
        .unwrap();
    let count = agent["transcript"].as_array().map_or(0, Vec::len) as u64;
    json!({
        "agent":agent["status"]["name"], "epoch":agent["transcriptEpoch"],
        "revision":agent.get("transcriptRevision").cloned().unwrap_or(json!("0")),
        "start":start.to_string(), "end":(start + count).to_string()
    })
}

fn agent<'a>(snapshot: &'a Value, name: &str) -> &'a Value {
    snapshot["snapshot"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["status"]["name"] == name)
        .unwrap()
}

async fn snapshot(server: &Arc<Server>, id: &str, cursors: Vec<Value>) -> Value {
    let mut tab = watch_message(
        server,
        json!({"conversationId":id,"transcriptCache":cursors}),
    )
    .await;
    let snapshot = next(&mut tab).await;
    close_tab(tab).await;
    snapshot
}

async fn helper_completed(tab: &mut Tab) {
    let (mut replied, mut idle) = (false, false);
    while !replied || !idle {
        let event = next(tab).await;
        if event["agent"]["agent"] != "helper" {
            continue;
        }
        replied |= event["agent"]["entry"]["message"]["text"] == "helper answer";
        idle |= event["agent"]["status"]["state"] == "AGENT_STATE_IDLE"
            && event["agent"]["status"]["cost"]["steps"] == 1;
    }
}

#[tokio::test]
async fn mixed_agent_resume_and_same_name_recreation_are_independent() {
    let (dir, server, _) = fixture_with(
        json!([
            {"text":"root baseline"},
            {"agent":"helper","text":"helper answer"}
        ]),
        true,
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "root prompt").await;
    until(&mut tab, turn_ended("root")).await;
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap();
    let create_helper = || bruh_agents::Create {
        name: "helper".into(),
        provider: None,
        model: None,
        effort: None,
        cwd: dir.path().into(),
        computer: None,
        tools: None,
    };
    agents
        .create(bruh_agents::ROOT, create_helper())
        .await
        .unwrap();
    until(&mut tab, |event| {
        event["agent"]["status"]["name"] == "helper"
    })
    .await;
    ok(
        &server,
        "Send",
        json!({"conversationId":id,"agent":"helper","text":"old helper prompt"}),
    )
    .await;
    helper_completed(&mut tab).await;
    let baseline = snapshot(&server, &id, vec![]).await;
    let root_cache = cursor(agent(&baseline, "root"));
    let helper_cache = cursor(agent(&baseline, "helper"));

    let mut stale_helper = helper_cache.clone();
    stale_helper["revision"] = json!("1");
    let mixed = snapshot(&server, &id, vec![root_cache.clone(), stale_helper]).await;
    assert_eq!(agent(&mixed, "root")["transcriptResumed"], true);
    assert!(agent(&mixed, "root").get("transcript").is_none());
    assert_ne!(agent(&mixed, "helper")["transcriptResumed"], true);
    assert_eq!(
        agent(&mixed, "helper")["transcript"],
        agent(&baseline, "helper")["transcript"]
    );

    let mut stale_root = root_cache.clone();
    stale_root["epoch"] = json!("0");
    let mixed = snapshot(&server, &id, vec![stale_root, helper_cache.clone()]).await;
    assert_ne!(agent(&mixed, "root")["transcriptResumed"], true);
    assert_eq!(
        agent(&mixed, "root")["transcript"],
        agent(&baseline, "root")["transcript"]
    );
    assert_eq!(agent(&mixed, "helper")["transcriptResumed"], true);
    assert!(agent(&mixed, "helper").get("transcript").is_none());

    ok(
        &server,
        "DeleteAgent",
        json!({"conversationId":id,"agent":"helper"}),
    )
    .await;
    until(&mut tab, |event| {
        event["removed"]["names"] == json!(["helper"])
    })
    .await;
    let deleted = snapshot(&server, &id, vec![root_cache.clone(), helper_cache.clone()]).await;
    assert_eq!(deleted["snapshot"]["agents"].as_array().unwrap().len(), 1);
    assert_eq!(agent(&deleted, "root")["transcriptResumed"], true);

    agents
        .create(bruh_agents::ROOT, create_helper())
        .await
        .unwrap();
    until(&mut tab, |event| {
        event["agent"]["status"]["name"] == "helper"
    })
    .await;
    ok(
        &server,
        "Send",
        json!({"conversationId":id,"agent":"helper","text":"new helper prompt"}),
    )
    .await;
    helper_completed(&mut tab).await;
    let recreated = snapshot(&server, &id, vec![root_cache, helper_cache.clone()]).await;
    let helper = agent(&recreated, "helper");
    assert_eq!(agent(&recreated, "root")["transcriptResumed"], true);
    assert_ne!(helper["transcriptEpoch"], helper_cache["epoch"]);
    assert_ne!(helper["transcriptResumed"], true);
    assert_eq!(helper["transcript"].as_array().unwrap().len(), 2);
    assert_eq!(helper["lastPrompt"]["text"], "new helper prompt");
    assert!(
        !helper["transcript"]
            .to_string()
            .contains("old helper prompt")
    );
    close_tab(tab).await;
    server.close().await;
}

struct StreamingProvider {
    requests: AtomicUsize,
    finish: tokio::sync::Semaphore,
}

#[async_trait]
impl Provider for StreamingProvider {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        _: bruh_core::provider::Request<'_>,
        tx: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        use bruh_core::{Event, Item, Usage};
        if self.requests.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(bruh_core::provider::Response {
                items: vec![Item::assistant("baseline answer")],
                usage: Usage::default(),
                ttft: None,
            });
        }
        tx.send(Event::TextDelta("current text draft".into()))
            .unwrap();
        tx.send(Event::ReasoningDelta("current reasoning draft".into()))
            .unwrap();
        self.finish.acquire().await.unwrap().forget();
        // Deliberately overflow an unpolled Watch receiver's 2048-update backlog.
        for _ in 0..4096 {
            tx.send(Event::TextDelta("x".into())).unwrap();
        }
        Ok(bruh_core::provider::Response {
            items: vec![
                Item::Reasoning {
                    text: "completed reasoning".into(),
                    opaque: None,
                },
                Item::assistant("completed answer"),
            ],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

struct StreamingFactory(Arc<StreamingProvider>);
#[async_trait]
impl Factory for StreamingFactory {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        Ok(SessionAgent {
            agent: Agent::new(self.0.clone(), bruh_core::Registry::new(), ToolCtx { cwd }),
            agents: None,
            resources: None,
            browsers: None,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, _: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        Ok(self.0.clone())
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        vec![ProviderChoice {
            id: ProviderId::default_instance("mock"),
            available: true,
        }]
    }
}

struct UnpolledWatch {
    body: Body,
    buffer: Vec<u8>,
}
impl UnpolledWatch {
    async fn next(&mut self) -> Value {
        loop {
            if self.buffer.len() >= 5 {
                let len = u32::from_be_bytes(self.buffer[1..5].try_into().unwrap()) as usize;
                if self.buffer.len() >= 5 + len {
                    assert_eq!(
                        self.buffer[0], 0,
                        "unexpected Connect stream ending/compression"
                    );
                    let value = serde_json::from_slice(&self.buffer[5..5 + len]).unwrap();
                    self.buffer.drain(..5 + len);
                    return value;
                }
            }
            let frame = tokio::time::timeout(Duration::from_secs(5), self.body.frame())
                .await
                .expect("Watch frame timed out")
                .expect("Watch ended")
                .unwrap();
            if let Ok(data) = frame.into_data() {
                self.buffer.extend_from_slice(&data);
            }
        }
    }
}

#[tokio::test]
async fn resumed_watch_refreshes_live_drafts_and_missed_completion_and_lag_replaces_cache() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(StreamingProvider {
        requests: AtomicUsize::new(0),
        finish: tokio::sync::Semaphore::new(0),
    });
    let factory = Arc::new(StreamingFactory(provider.clone()));
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    let server = Server::new(factory, store, options);
    let id = create(&server).await;
    let mut observer = watch(&server, &id).await;
    next(&mut observer).await;
    send(&server, &id, "baseline prompt").await;
    until(&mut observer, turn_ended("root")).await;
    let baseline = snapshot(&server, &id, vec![]).await;
    let cache = cursor(agent(&baseline, "root"));
    assert_eq!(cache["end"], "2");
    send(&server, &id, "second prompt").await;
    until(&mut observer, |event| {
        event["agent"]["delta"]["text"] == "current reasoning draft"
    })
    .await;
    let live = snapshot(&server, &id, vec![cache.clone()]).await;
    let root = agent(&live, "root");
    assert_eq!(root["transcriptResumed"], true);
    assert_eq!(root["transcriptStart"], "2");
    assert_eq!(root["streamingText"], "current text draft");
    assert_eq!(root["streamingReasoning"], "current reasoning draft");
    assert_eq!(root["status"]["state"], "AGENT_STATE_RUNNING");
    assert_eq!(root["lastPrompt"]["text"], "second prompt");
    assert_eq!(root["transcript"].as_array().unwrap().len(), 1);
    assert!(
        root["delivery"]["waits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|wait| wait["kind"] == "KIND_PROVIDER")
    );

    let response = watch_response(
        &server,
        json!({"conversationId":id,"transcriptCache":[cache.clone()]}),
    )
    .await;
    let mut stalled = UnpolledWatch {
        body: response.into_body(),
        buffer: Vec::new(),
    };
    assert_eq!(
        agent(&stalled.next().await, "root")["transcriptResumed"],
        true
    );
    close_tab(observer).await;
    provider.finish.add_permits(1);
    let conversation = server.hub.live(&id).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (snapshot, _) = conversation.watch();
            let root = &snapshot.agents[0];
            if root.status.state.as_known()
                == Some(crate::proto::bruh::web::v1::AgentState::AGENT_STATE_IDLE)
                && root.transcript.last().is_some_and(|entry| {
                    serde_json::to_value(entry).unwrap()["message"]["text"] == "completed answer"
                })
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the disconnected turn did not settle");

    let completed = snapshot(&server, &id, vec![cache]).await;
    let root = agent(&completed, "root");
    assert_eq!(root["transcriptResumed"], true);
    assert_eq!(root["transcriptStart"], "2");
    assert_eq!(root["status"]["state"], "AGENT_STATE_IDLE");
    assert!(root.get("streamingText").is_none());
    assert!(root.get("streamingReasoning").is_none());
    assert!(
        root["delivery"]
            .get("waits")
            .is_none_or(|waits| waits.as_array().unwrap().is_empty())
    );
    let suffix = root["transcript"].as_array().unwrap();
    assert_eq!(suffix.len(), 3);
    assert_eq!(suffix[0]["message"]["text"], "second prompt");
    assert_eq!(suffix[1]["reasoning"]["text"], "completed reasoning");
    assert_eq!(suffix[2]["message"]["text"], "completed answer");

    let recovered = stalled.next().await;
    let root = agent(&recovered, "root");
    assert_ne!(root["transcriptResumed"], true);
    assert_eq!(
        root.get("transcriptStart")
            .and_then(Value::as_str)
            .unwrap_or("0"),
        "0"
    );
    let full = root["transcript"].as_array().unwrap();
    assert_eq!(full.len(), 5);
    assert_eq!(full[0]["message"]["text"], "baseline prompt");
    assert_eq!(&full[2..], suffix);
    assert!(root.get("streamingText").is_none());
    assert!(root.get("streamingReasoning").is_none());
    drop(stalled);
    server.close().await;
}
