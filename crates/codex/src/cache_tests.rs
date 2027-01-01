//! Capture real request construction without HTTP or credentials. Fixture usage
//! is not evidence of a server cache hit: these tests check our affinity contract.
use super::*;
use bruh_core::session::Meta;
use bruh_core::session_store::SessionStore;
use bruh_core::{Agent, Registry, ToolCtx};
use std::path::Path;
use std::sync::{Arc, Mutex};

struct Capture {
    codex: Codex,
    _home: tempfile::TempDir,
    requests: Mutex<Vec<reqwest::Request>>,
}

impl Capture {
    fn new() -> Arc<Self> {
        let home = tempfile::tempdir().unwrap();
        let mut codex = Codex::new().with_auth_path(home.path().join("missing-auth.json"));
        // No catalog capabilities are known in this transport-only capture.
        // Preseed the cache so even explicit-effort policy lookup stays offline.
        codex.models = tokio::sync::Mutex::new(Some(CatalogState {
            entries: Vec::new(),
            fetched_at: Instant::now(),
        }));
        Arc::new(Self {
            codex,
            _home: home,
            requests: Mutex::new(Vec::new()),
        })
    }

    fn request(&self, index: usize) -> (String, serde_json::Value) {
        let requests = self.requests.lock().unwrap();
        let request = &requests[index];
        // Accept the old spelling here so the restart assertion tests identity
        // loss independently of the separate header-contract regression.
        let id = request
            .headers()
            .get("session-id")
            .or_else(|| request.headers().get("session_id"))
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let body = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap()).unwrap();
        (id, body)
    }
}

#[async_trait]
impl Provider for Capture {
    fn name(&self) -> &str {
        NAME
    }
    fn default_model(&self) -> &str {
        DEFAULT_MODEL
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        assert!(
            req.effort.is_some(),
            "offline capture must supply an explicit effort"
        );
        let body = self.codex.request_body(&req).await?;
        let request = self
            .codex
            .http_request(
                &body,
                &Auth {
                    access_token: "fixture-token".into(),
                    account_id: "fixture-account".into(),
                    refresh_token: None,
                    expires_at: None,
                },
            )
            .build()?;
        self.requests.lock().unwrap().push(request);
        read_stream(
            wire::Accumulator::new(req.model),
            futures_util::stream::iter([Ok(bytes::Bytes::from_static(include_bytes!(
                "../tests/fixtures/text_reasoning.sse"
            )))]),
            tx,
        )
        .await
    }
}

fn agent(provider: Arc<Capture>, cwd: &Path) -> Agent {
    let mut agent = Agent::new(provider, Registry::new(), ToolCtx { cwd: cwd.into() })
        .with_system("fixed system instructions");
    // Capture's preseeded catalog keeps capability lookup offline.
    agent.set_effort(Some("xhigh".into())).unwrap();
    agent
}

fn store(home: &Path, sqlite: bool) -> Box<dyn SessionStore> {
    if sqlite {
        Box::new(bruh_session_store::LocalStore::new(home).unwrap())
    } else {
        Box::new(bruh_session_store::JsonlStore::new(home).unwrap())
    }
}

fn meta(cwd: &Path) -> Meta {
    Meta {
        provider: bruh_core::provider::ProviderId::default_instance(NAME),
        model: DEFAULT_MODEL.into(),
        cwd: cwd.display().to_string(),
    }
}

async fn restart(sqlite: bool, reopen_sqlite: bool) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("store");
    let path = dir.path().join("conversation.jsonl");
    let before = {
        let store = store(&home, sqlite);
        let provider = Capture::new();
        let writer = store.create(&path, &meta(dir.path())).unwrap();
        let mut agent = agent(provider.clone(), dir.path()).with_session(writer);
        let (tx, _) = bruh_core::event::channel();
        agent.run("first question", &tx).await.unwrap();
        agent.run("continue", &tx).await.unwrap();
        assert_eq!(
            provider.request(0).0,
            provider.request(1).0,
            "affinity must already be stable within one invocation"
        );
        provider.request(1)
        // Drop every agent, provider, writer and store before reopening.
    };
    let store = store(&home, reopen_sqlite);
    let writer = store
        .open(
            &path
                .parent()
                .unwrap()
                .join(".")
                .join(path.file_name().unwrap()),
        )
        .unwrap();
    let loaded = store.load(&path).unwrap();
    let provider = Capture::new();
    let mut agent = agent(provider.clone(), dir.path()).with_session(writer);
    agent.resume(loaded.records).unwrap();
    let (tx, _) = bruh_core::event::channel();
    agent.run("after restart", &tx).await.unwrap();
    let after = provider.request(0);
    for field in ["model", "instructions", "tools", "reasoning"] {
        assert_eq!(before.1[field], after.1[field], "changed {field}");
    }
    let prefix = before.1["input"].as_array().unwrap();
    assert_eq!(
        prefix,
        &after.1["input"].as_array().unwrap()[..prefix.len()],
        "the existing prompt prefix must survive disk replay unchanged"
    );
    assert_eq!(
        before.0, after.0,
        "reopening the same journal must preserve outgoing cache affinity"
    );
}

#[tokio::test]
async fn cache_affinity_survives_jsonl_restart() {
    restart(false, false).await;
}

#[tokio::test]
async fn cache_affinity_survives_sqlite_restart() {
    restart(true, true).await;
}

#[tokio::test]
async fn cache_affinity_survives_switching_storage_backends() {
    restart(false, true).await;
    restart(true, false).await;
}

#[tokio::test]
async fn cache_affinity_is_not_shared_by_independent_agents() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Capture::new();
    let (tx, _) = bruh_core::event::channel();
    let mut first = agent(provider.clone(), dir.path());
    let mut second = agent(provider.clone(), dir.path());
    first.run("same question", &tx).await.unwrap();
    second.run("same question", &tx).await.unwrap();
    first.run("continue", &tx).await.unwrap();
    assert_eq!(
        provider.request(0).0,
        provider.request(2).0,
        "an unsaved conversation keeps its identity across turns"
    );
    for field in ["model", "instructions", "tools", "reasoning", "input"] {
        assert_eq!(
            provider.request(0).1[field],
            provider.request(1).1[field],
            "identical prompts isolate the identity test from prompt changes"
        );
    }
    assert_ne!(
        provider.request(0).0,
        provider.request(1).0,
        "different conversations must not inherit a provider-global identity"
    );
}

#[tokio::test]
async fn cache_affinity_uses_the_codex_header_and_body_contract() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Capture::new();
    let (tx, _) = bruh_core::event::channel();
    agent(provider.clone(), dir.path())
        .run("hello", &tx)
        .await
        .unwrap();
    let (id, body) = provider.request(0);
    let requests = provider.requests.lock().unwrap();
    assert!(
        requests[0].headers().contains_key("session-id"),
        "Codex uses session-id, not session_id"
    );
    assert!(!requests[0].headers().contains_key("session_id"));
    assert_eq!(
        body["prompt_cache_key"], id,
        "the header and explicit prompt cache key must agree"
    );
}

#[tokio::test]
async fn cache_affinity_follows_session_switches_not_forked_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir.path().join("store"), true);
    let original = dir.path().join("original.jsonl");
    let fork = dir.path().join("fork.jsonl");
    let provider = Capture::new();
    let mut agent = agent(provider.clone(), dir.path())
        .with_session(store.create(&original, &meta(dir.path())).unwrap());
    let (tx, _) = bruh_core::event::channel();
    agent.run("hello", &tx).await.unwrap();
    let records = store.load(&original).unwrap().records;
    let mut writer = store.create(&fork, &meta(dir.path())).unwrap();
    writer.append_records(&records).unwrap();
    agent.switch_session(records, writer).unwrap();
    agent.run("continue fork", &tx).await.unwrap();
    assert_ne!(
        provider.request(0).0,
        provider.request(1).0,
        "a fork must not inherit the source conversation's routing identity"
    );

    let writer = store.open(&original).unwrap();
    agent
        .switch_session(store.load(&original).unwrap().records, writer)
        .unwrap();
    agent.run("back to original", &tx).await.unwrap();
    assert_eq!(
        provider.request(0).0,
        provider.request(2).0,
        "returning to an earlier session must restore its identity"
    );

    let info = store.metadata(&original).unwrap();
    store
        .rename(&original, info.revision, Some("new display name"))
        .unwrap();
    agent.run("after rename", &tx).await.unwrap();
    assert_eq!(provider.request(0).0, provider.request(3).0);
    assert!(
        !provider.request(0).0.contains(dir.path().to_str().unwrap()),
        "routing metadata must not expose the journal path"
    );
}

struct Auxiliary;

#[async_trait]
impl bruh_core::interceptor::ModelInterceptor for Auxiliary {
    async fn intercept(
        &mut self,
        call: bruh_core::interceptor::ModelCall,
        next: &mut dyn bruh_core::interceptor::ModelNext,
        cx: &mut dyn bruh_core::interceptor::InterceptorCx,
    ) -> Result<Response> {
        let mut request = cx.conversation().unwrap().clone();
        request.effort = call.effort.clone();
        request.purpose = "offline affinity regression".into();
        cx.complete(request).await?;
        next.run(call).await
    }
}

#[tokio::test]
async fn cache_affinity_is_inherited_by_auxiliary_requests() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Capture::new();
    let mut agent = agent(provider.clone(), dir.path())
        .with_plugin("auxiliary", |host| {
            host.model_interceptor(Auxiliary);
            Ok(())
        })
        .unwrap();
    let (tx, _) = bruh_core::event::channel();
    agent.run("hello", &tx).await.unwrap();
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    assert_eq!(
        provider.request(0),
        provider.request(1),
        "an auxiliary call with the same prefix must use the main request's affinity"
    );
}
