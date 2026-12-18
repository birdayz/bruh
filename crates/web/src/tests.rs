use super::*;
use axum::{body::Body, http::Request};
use bruh_core::{
    Agent,
    mock::Mock,
    tool::{Tool, ToolCtx, ToolOut},
    tools,
};
use http_body_util::BodyExt;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::mpsc;
use tower::ServiceExt;

mod adoption;
mod browser;
mod cache;
mod cache_lifecycle;
mod compress;
mod delivery;
mod forks;
mod lifecycle;
mod live_fake;
mod names;
mod project_schedules;
mod provider_resume;
mod providers;
mod quota;
mod scheduling;
mod secrets;
mod session_messaging;
mod speech;
mod switching;
mod watch_open;
mod widgets;
mod widgets_live;

const TOKEN: &str = "web_test_token_012345678901234567890123456789";
#[derive(Clone)]
struct Fixture {
    script: Value,
    retry: bruh_core::retry::RetryPolicy,
    closed: Arc<AtomicUsize>,
    agents: bool,
    child_inboxes: Arc<Mutex<std::collections::HashMap<String, bruh_core::inbox::Inbox>>>,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
    /// A Firefox binary for a watchable browser tool (one with a catalog), as
    /// `bruh web` registers.
    browser: Option<std::path::PathBuf>,
    /// Instead, one browser every session shares, with the catalog it was
    /// made with: running, or busy, whenever the test made it so.
    shared_browser: Option<(Arc<bruh_browser::Browser>, bruh_browser::BrowserCatalog)>,
}

/// Agents built the way the CLI builds them, from the same scripted provider.
struct AgentFactory {
    fixture: Fixture,
}

#[async_trait]
impl bruh_agents::Factory for AgentFactory {
    async fn build(&self, build: bruh_agents::Build) -> Result<Agent> {
        let mut agent = Agent::new(
            self.fixture.provider(Some(&build.spec.provider))?,
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        )
        .with_system(format!("base\n\n{}", build.preamble));
        if !build.spec.model.is_empty() {
            agent.switch_model(build.spec.model)?;
        }
        agent.set_effort(build.spec.effort)?;
        let mut providers = bruh_core::provider::Providers::new();
        for choice in self.fixture.providers() {
            providers.register(self.fixture.provider(Some(&choice.id))?);
        }
        agent.set_providers(providers);
        self.fixture
            .child_inboxes
            .lock()
            .unwrap()
            .insert(build.spec.name, agent.inbox());
        Ok(agent)
    }
    fn create_journal(
        &self,
        path: &std::path::Path,
        meta: &bruh_core::session::Meta,
    ) -> Result<Box<dyn bruh_core::session::SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(
        &self,
        path: &std::path::Path,
    ) -> Result<(
        Box<dyn bruh_core::session::SessionWriter>,
        Vec<bruh_core::session::SessionRecord>,
    )> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
}
struct Cleanup(Arc<AtomicUsize>);
#[async_trait]
impl Resources for Cleanup {
    async fn close(self: Box<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
struct TestCoordinator;
#[async_trait]
impl bruh_core::execution::Coordinator for TestCoordinator {
    async fn execute(
        &self,
        args: serde_json::Value,
        host: Arc<dyn bruh_core::execution::Host>,
    ) -> Result<serde_json::Value, String> {
        let op = args["op"].as_str().unwrap_or("agents.spawn");
        let op_args = args.get("args").cloned().unwrap_or(serde_json::json!({}));
        host.call(op, op_args).await
    }
}
#[async_trait]
impl Tool for TestCoordinator {
    fn coordinator(&self) -> Option<&dyn bruh_core::execution::Coordinator> {
        Some(self)
    }
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        ToolOut::err("coordinator")
    }
}

#[async_trait]
impl Factory for Fixture {
    async fn create(&self, cwd: std::path::PathBuf) -> Result<SessionAgent> {
        let tools = bruh_core::mock::tools();
        if let Some((tool, definition)) = &self.extra_tool {
            tools.register(tool.clone(), definition.clone())?;
        }
        let browsers = match (&self.browser, &self.shared_browser) {
            (_, Some((browser, catalog))) => {
                tools.register(browser.clone(), browser.definition())?;
                Some(catalog.clone())
            }
            (Some(binary), None) => {
                let catalog = bruh_browser::BrowserCatalog::new();
                let browser = Arc::new(
                    bruh_browser::Browser::at(binary.clone())
                        .with_profile(cwd.join("browser-profile"))
                        .with_shots_in(cwd.join("browser-shots"))
                        .with_headless(true)
                        .with_catalog(catalog.clone()),
                );
                catalog.register(bruh_agents::ROOT, &browser);
                tools.register(browser.clone(), browser.definition())?;
                Some(catalog)
            }
            (None, None) => None,
        };
        let agents = self.agents.then(|| {
            bruh_agents::Agents::new(
                Arc::new(AgentFactory {
                    fixture: self.clone(),
                }),
                tools.clone(),
                vec!["tasks".into()],
                bruh_agents::Limits::default(),
            )
        });
        if let Some(agents) = &agents {
            tools.register(
                Arc::new(TestCoordinator),
                bruh_core::ToolDef {
                    name: "script".into(),
                    description: "script".into(),
                    parameters: json!({"type":"object"}),
                    asyncness: Default::default(),
                    concurrency: Default::default(),
                },
            )?;
            agents.register_tools(&tools, bruh_agents::ROOT)?;
        }
        let mut agent = Agent::new(
            Arc::new(Mock::new(serde_json::from_value(self.script.clone())?)),
            tools,
            ToolCtx { cwd },
        )
        .with_system("base")
        .with_retry_policy(self.retry)?;
        if browsers.is_some() {
            // A colon command, so browser activity can be shown to stay out
            // of one.
            agent = agent.with_plugin("probe", |host| {
                host.command(
                    "ping",
                    |_: &str, _: &[bruh_core::session::SessionRecord]| {
                        Ok(bruh_core::plugin::CommandOutput {
                            message: "pong".into(),
                            ..Default::default()
                        })
                    },
                )
            })?;
        }
        let mut providers = bruh_core::provider::Providers::new();
        for choice in self.providers() {
            providers.register(self.provider(Some(&choice.id))?);
        }
        agent.set_providers(providers);
        Ok(SessionAgent {
            agent,
            resources: Some(Box::new(Cleanup(self.closed.clone()))),
            agents,
            browsers,
            secrets: None,
            mcp: None,
            computers: None,
        })
    }
    fn provider(&self, id: Option<&ProviderId>) -> Result<Arc<dyn Provider>> {
        let id = id
            .cloned()
            .unwrap_or_else(|| ProviderId::default_instance("mock"));
        match (id.kind.as_str(), id.name.as_str()) {
            ("mock", "default" | "work") => {
                let mut script = self.script.clone();
                if id.name == "work" {
                    script["window"] = json!(256000);
                    // Account-specific inference, not just identity/window
                    // metadata: selecting the default leaf cannot emit this.
                    for step in script["steps"].as_array_mut().unwrap() {
                        if let Some(text) = step["text"].as_str() {
                            step["text"] = json!(format!("mock/work: {text}"));
                        }
                    }
                }
                Ok(Arc::new(bruh_core::provider::Instance::new(
                    id.name,
                    Arc::new(Mock::new(serde_json::from_value(script)?)),
                )))
            }
            ("alternate", "default") => Ok(Arc::new(bruh_core::provider::Instance::new(
                id.name,
                Arc::new(Alternate(true)),
            ))),
            ("unconfigured", "default") => Ok(Arc::new(Alternate(false))),
            _ => anyhow::bail!("Unknown provider"),
        }
    }
    fn providers(&self) -> Vec<ProviderChoice> {
        vec![
            ProviderChoice {
                id: ProviderId::default_instance("mock"),
                available: true,
            },
            ProviderChoice {
                id: ProviderId::default_instance("alternate"),
                available: true,
            },
            ProviderChoice {
                id: ProviderId::new("mock", "work"),
                available: true,
            },
            ProviderChoice {
                id: ProviderId::default_instance("unconfigured"),
                available: false,
            },
        ]
    }
}
struct Alternate(bool);
#[async_trait]
impl Provider for Alternate {
    fn name(&self) -> &str {
        if self.0 { "alternate" } else { "unconfigured" }
    }
    fn default_model(&self) -> &str {
        "alternate-fast"
    }
    fn ready(&self) -> Result<()> {
        anyhow::ensure!(self.0, "Sign in on the host first");
        Ok(())
    }
    async fn models(&self) -> Vec<String> {
        vec!["alternate-fast".into(), "alternate-reasoning".into()]
    }
    async fn effort_options(&self, model: &str) -> bruh_core::provider::EffortOptions {
        bruh_core::provider::EffortOptions {
            levels: if model == "alternate-reasoning" {
                vec!["low".into(), "high".into()]
            } else {
                vec![]
            },
            default: None,
        }
    }
    async fn stream(
        &self,
        request: bruh_core::provider::Request<'_>,
        tx: &bruh_core::event::EventTx,
    ) -> Result<bruh_core::provider::Response> {
        anyhow::ensure!(
            request.model == "alternate-reasoning" && request.effort == Some("low"),
            "Wrong model settings reached provider"
        );
        Mock::new(serde_json::from_value(
            json!({"steps":[{"text":"alternate reply"}]}),
        )?)
        .stream(request, tx)
        .await
    }
}
fn fixture(steps: Value) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    fixture_with(steps, false)
}

fn fixture_with(steps: Value, agents: bool) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    fixture_using(steps, agents, None)
}

fn fixture_using(
    steps: Value,
    agents: bool,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    let (dir, server, closed, _) = fixture_with_factory(steps, agents, extra_tool);
    (dir, server, closed)
}

fn fixture_with_factory(
    steps: Value,
    agents: bool,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
) -> (
    tempfile::TempDir,
    Arc<Server>,
    Arc<AtomicUsize>,
    Arc<Fixture>,
) {
    fixture_with_browser_factory(steps, agents, extra_tool, None, None)
}

fn fixture_browsing(
    steps: Value,
    agents: bool,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
    browser: Option<std::path::PathBuf>,
) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    fixture_of(steps, agents, extra_tool, browser, None)
}

/// Every session's root browsing with `browser`, made with `catalog`.
fn fixture_sharing(
    steps: Value,
    browser: Arc<bruh_browser::Browser>,
    catalog: bruh_browser::BrowserCatalog,
) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    fixture_of(steps, false, None, None, Some((browser, catalog)))
}

fn fixture_of(
    steps: Value,
    agents: bool,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
    browser: Option<std::path::PathBuf>,
    shared_browser: Option<(Arc<bruh_browser::Browser>, bruh_browser::BrowserCatalog)>,
) -> (tempfile::TempDir, Arc<Server>, Arc<AtomicUsize>) {
    let (dir, server, closed, _) =
        fixture_with_browser_factory(steps, agents, extra_tool, browser, shared_browser);
    (dir, server, closed)
}

fn fixture_with_browser_factory(
    steps: Value,
    agents: bool,
    extra_tool: Option<(Arc<dyn Tool>, bruh_core::tool::ToolDef)>,
    browser: Option<std::path::PathBuf>,
    shared_browser: Option<(Arc<bruh_browser::Browser>, bruh_browser::BrowserCatalog)>,
) -> (
    tempfile::TempDir,
    Arc<Server>,
    Arc<AtomicUsize>,
    Arc<Fixture>,
) {
    let retry = bruh_core::retry::RetryPolicy {
        initial_backoff_ms: 10,
        max_backoff_ms: 40,
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let closed = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(Fixture {
        script: json!({"models":["mock-2"], "efforts":["high"], "window":128000, "steps":steps}),
        retry,
        closed: closed.clone(),
        agents,
        child_inboxes: Default::default(),
        extra_tool,
        browser,
        shared_browser,
    });
    let store = Arc::new(bruh_session_store::LocalStore::new(dir.path()).unwrap());
    let options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    (
        dir,
        Server::new(factory.clone(), store, options),
        closed,
        factory,
    )
}
fn request(method: &str, path: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:7777")
        .header("origin", "http://127.0.0.1:7777")
        .header("cookie", format!("bruh-session={TOKEN}"))
        .body(Body::empty())
        .unwrap()
}
async fn call(server: &Arc<Server>, request: Request<Body>) -> Response {
    server.router().oneshot(request).await.unwrap()
}
async fn body(response: Response) -> Value {
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

const SERVICE: &str = "/rpc/bruh.web.v1.BruhService";

/// A unary Connect call in JSON: the response message, or the error's code.
async fn rpc(server: &Arc<Server>, method: &str, message: Value) -> Result<Value, String> {
    rpc_reply(call(server, rpc_request(method, message)).await).await
}

/// A unary Connect call in JSON as it is sent, for a test to add to.
fn rpc_request(method: &str, message: Value) -> Request<Body> {
    let mut req = request("POST", &format!("{SERVICE}/{method}"));
    req.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    *req.body_mut() = Body::from(message.to_string());
    req
}

/// A unary Connect call's reply in JSON: the message, or the error's code.
async fn rpc_reply(response: Response) -> Result<Value, String> {
    let ok = response.status().is_success();
    let value = body(response).await;
    if ok {
        Ok(value)
    } else {
        Err(value["code"].as_str().unwrap_or("unknown").to_string())
    }
}

async fn ok(server: &Arc<Server>, method: &str, message: Value) -> Value {
    rpc(server, method, message)
        .await
        .unwrap_or_else(|code| panic!("{method} failed: {code}"))
}

/// A `Watch` stream, its messages decoded from Connect's envelopes as they
/// arrive. Dropping the receiver ends the stream, as closing a tab does.
/// A `Watch` stream. Dropping it closes the connection, as closing a tab does.
struct Tab {
    rx: mpsc::Receiver<Value>,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for Tab {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

async fn close_tab(mut tab: Tab) {
    tab.reader.abort();
    let _ = (&mut tab.reader).await;
}

async fn watch(server: &Arc<Server>, id: &str) -> Tab {
    watch_message(server, json!({"conversationId": id})).await
}

async fn watch_response(server: &Arc<Server>, message: Value) -> Response {
    let mut req = request("POST", &format!("{SERVICE}/Watch"));
    req.headers_mut()
        .insert("content-type", "application/connect+json".parse().unwrap());
    let message = message.to_string().into_bytes();
    let mut framed = vec![0u8];
    framed.extend((message.len() as u32).to_be_bytes());
    framed.extend(message);
    *req.body_mut() = Body::from(framed);
    let response = call(server, req).await;
    assert!(response.status().is_success(), "{}", response.status());
    response
}

async fn watch_message(server: &Arc<Server>, message: Value) -> Tab {
    let response = watch_response(server, message).await;
    let (tx, rx) = mpsc::channel(4096);
    let reader = tokio::spawn(async move {
        let mut body = response.into_body();
        let mut buffer = Vec::new();
        while let Some(Ok(frame)) = body.frame().await {
            let Ok(data) = frame.into_data() else {
                continue;
            };
            buffer.extend_from_slice(&data);
            while buffer.len() >= 5 {
                let len = u32::from_be_bytes(buffer[1..5].try_into().unwrap()) as usize;
                if buffer.len() < 5 + len {
                    break;
                }
                let flags = buffer[0];
                let value: Value = serde_json::from_slice(&buffer[5..5 + len]).unwrap();
                buffer.drain(..5 + len);
                if flags & 2 != 0 {
                    // End of stream; an error, if any, is the last word.
                    if value.get("error").is_some() {
                        let _ = tx.send(json!({"streamError": value["error"]})).await;
                    }
                    return;
                }
                if tx.send(value).await.is_err() {
                    return;
                }
            }
        }
    });
    Tab { rx, reader }
}

async fn next(tab: &mut Tab) -> Value {
    loop {
        let value = tokio::time::timeout(Duration::from_secs(10), tab.rx.recv())
            .await
            .expect("nothing arrived")
            .expect("stream closed");
        if value.get("heartbeat").is_none() {
            return value;
        }
    }
}

/// Messages up to and including the first that satisfies `done`.
/// Context windows are looked up after a conversation opens, so each agent's
/// `(name, window)` arrives in `snapshot` or in a status change after it.
async fn context_windows(tab: &mut Tab, snapshot: &Value, expected: &[(&str, &str)]) {
    let has = |status: &Value, (name, window): &(&str, &str)| {
        status["name"] == *name && status["contextWindow"] == *window
    };
    let rows = snapshot["snapshot"]["agents"].as_array().unwrap();
    let mut missing: Vec<_> = expected
        .iter()
        .filter(|want| !rows.iter().any(|row| has(&row["status"], want)))
        .collect();
    while !missing.is_empty() {
        let event = next(tab).await;
        missing.retain(|want| !has(&event["agent"]["status"], want));
    }
}

async fn until(tab: &mut Tab, done: impl Fn(&Value) -> bool) -> Vec<Value> {
    let mut seen = vec![];
    loop {
        let value = next(tab).await;
        let stop = done(&value);
        seen.push(value);
        if stop {
            return seen;
        }
    }
}

fn turn_ended(agent: &str) -> impl Fn(&Value) -> bool + '_ {
    move |v| v["agent"]["agent"] == agent && v["agent"].get("turnEnded").is_some()
}

fn status_of<'a>(seen: &'a [Value], agent: &str) -> Vec<&'a Value> {
    seen.iter()
        .filter(|v| v["agent"]["agent"] == agent)
        .filter_map(|v| v["agent"].get("status"))
        .collect()
}

fn entries<'a>(seen: &'a [Value], agent: &str) -> Vec<&'a Value> {
    seen.iter()
        .filter(|v| v["agent"]["agent"] == agent)
        .filter_map(|v| v["agent"].get("entry"))
        .collect()
}

async fn create(server: &Arc<Server>) -> String {
    ok(server, "CreateConversation", json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn send(server: &Arc<Server>, id: &str, text: &str) {
    ok(server, "Send", json!({"conversationId": id, "text": text})).await;
}

async fn assert_root_reply(server: &Arc<Server>, id: &str, tab: &mut Tab, expected: &str) {
    send(server, id, "Identify the account handling this request").await;
    let mut seen = Vec::new();
    let mut replies = Vec::new();
    loop {
        let event = next(tab).await;
        if event["agent"]["agent"] == "root" {
            let message = &event["agent"]["entry"]["message"];
            if message["role"] == "ROLE_ASSISTANT" {
                replies.push(message["text"].as_str().unwrap().to_string());
            }
            if let Some(ended) = event["agent"].get("turnEnded") {
                assert_eq!(ended["reason"], "REASON_COMPLETE", "{event:#?}");
                if !replies.is_empty() {
                    break;
                }
            }
        }
        seen.push(event);
    }
    assert_eq!(replies, [expected], "{seen:#?}");
}

/// A request naming conversation `id`, with `extra` fields.
fn about(id: &str, extra: Value) -> Value {
    let mut message = json!({ "conversationId": id });
    message
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    message
}

/// A live browser pane's frame, as bytes or a status.
async fn frame(server: &Arc<Server>, query: &str) -> Response {
    call(
        server,
        request("GET", &format!("/api/browser/frame?{query}")),
    )
    .await
}

/// A binary Connect call, as the pane sends input: the decoded answer, or
/// the error's code.
async fn binary_input(
    server: &Arc<Server>,
    request: crate::proto::bruh::web::v1::BrowserInputRequest,
) -> Result<crate::proto::bruh::web::v1::BrowserInputResponse, String> {
    use buffa::Message as _;
    let mut req = self::request("POST", &format!("{SERVICE}/BrowserInput"));
    req.headers_mut()
        .insert("content-type", "application/proto".parse().unwrap());
    *req.body_mut() = Body::from(request.encode_to_vec());
    let response = call(server, req).await;
    if !response.status().is_success() {
        return Err(body(response).await["code"]
            .as_str()
            .unwrap_or("unknown")
            .to_string());
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Ok(crate::proto::bruh::web::v1::BrowserInputResponse::decode(&mut &bytes[..]).unwrap())
}

/// A binary Connect call of `method`, as a client whose requests carry
/// numbers sends one: the decoded answer, or the error's code.
async fn binary<Q: buffa::Message, A: buffa::Message>(
    server: &Arc<Server>,
    method: &str,
    request: Q,
) -> Result<A, String> {
    let mut req = self::request("POST", &format!("{SERVICE}/{method}"));
    req.headers_mut()
        .insert("content-type", "application/proto".parse().unwrap());
    *req.body_mut() = Body::from(request.encode_to_vec());
    let response = call(server, req).await;
    if !response.status().is_success() {
        return Err(body(response).await["code"]
            .as_str()
            .unwrap_or("unknown")
            .to_string());
    }
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Ok(A::decode_from_slice(&bytes).unwrap())
}

/// A frame over `GetBrowserFrame`, as the attached terminal asks for one.
async fn rpc_frame(
    server: &Arc<Server>,
    request: crate::proto::bruh::web::v1::GetBrowserFrameRequest,
) -> Result<crate::proto::bruh::web::v1::GetBrowserFrameResponse, String> {
    binary(server, "GetBrowserFrame", request).await
}

/// One viewer input event, as the pane builds it.
fn event(
    kind: crate::proto::bruh::web::v1::__buffa::oneof::browser_input_event::Kind,
) -> crate::proto::bruh::web::v1::BrowserInputEvent {
    crate::proto::bruh::web::v1::BrowserInputEvent {
        kind: Some(kind),
        ..Default::default()
    }
}

/// A press and release at `(x, y)` in conversation `id`'s browser: a click,
/// in binary, as the pane sends one.
fn click(id: &str, x: f64, y: f64) -> crate::proto::bruh::web::v1::BrowserInputRequest {
    use crate::proto::bruh::web::v1 as pb;
    let pointer = |r#type: pb::browser_pointer::Type| {
        event(pb::__buffa::oneof::browser_input_event::Kind::Pointer(
            Box::new(pb::BrowserPointer {
                r#type: r#type.into(),
                x,
                y,
                ..Default::default()
            }),
        ))
    };
    pb::BrowserInputRequest {
        conversation_id: id.to_string(),
        events: vec![
            pointer(pb::browser_pointer::Type::TYPE_DOWN),
            pointer(pb::browser_pointer::Type::TYPE_UP),
        ],
        ..Default::default()
    }
}

/// Every session journal the fixture wrote: what the model was given.
fn journal(dir: &tempfile::TempDir) -> String {
    std::fs::read_dir(dir.path().join("sessions"))
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
        .collect()
}

#[tokio::test]
async fn embedded_shell_auth_origin_cookie_and_limits() {
    let (_dir, server, _) = fixture(json!([]));
    let response = call(&server, request("GET", "/")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    assert!(
        String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
            .contains("<div id=\"root\"")
    );
    // Every RPC needs the cookie and a same-origin Origin.
    let rpc_request = |cookie: bool, origin: Option<&str>| {
        let mut req = request("POST", &format!("{SERVICE}/GetAccount"));
        req.headers_mut()
            .insert("content-type", "application/json".parse().unwrap());
        if !cookie {
            req.headers_mut().remove("cookie");
        }
        match origin {
            Some(origin) => {
                req.headers_mut().insert("origin", origin.parse().unwrap());
            }
            None => {
                req.headers_mut().remove("origin");
            }
        }
        *req.body_mut() = Body::from("{}");
        req
    };
    let response = call(&server, rpc_request(true, Some("http://127.0.0.1:7777"))).await;
    assert_eq!(response.status(), StatusCode::OK);
    let account = body(response).await;
    assert_eq!(account["maxUploadBytes"], uploads::MAX_UPLOAD.to_string());
    assert_eq!(
        call(&server, rpc_request(false, Some("http://127.0.0.1:7777")))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&server, rpc_request(true, None)).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &server,
            rpc_request(true, Some("https://untrusted.example"))
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let mut req = request("GET", "/");
    req.headers_mut()
        .insert("host", "untrusted.example".parse().unwrap());
    assert_eq!(call(&server, req).await.status(), StatusCode::FORBIDDEN);
    let mut req = request("POST", "/api/login");
    req.headers_mut()
        .insert("origin", "https://untrusted.example".parse().unwrap());
    assert_eq!(call(&server, req).await.status(), StatusCode::FORBIDDEN);
    let mut req = request("POST", "/api/login");
    req.headers_mut().remove("cookie");
    req.headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    let response = call(&server, req).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    let mut req = request("POST", "/api/uploads?name=large.txt");
    *req.body_mut() = Body::from(vec![0; uploads::MAX_UPLOAD + 1]);
    assert_eq!(
        call(&server, req).await.status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        call(&server, request("GET", "/missing.js")).await.status(),
        StatusCode::NOT_FOUND
    );
    // A conversation's link is the shell, signed in or not; nothing else under /c/.
    for link in [
        "/c/0b9f6d1e-4c1a-4f3e-9a51-2f7c8d9e0a1b",
        "/c/web-old.session_1",
    ] {
        let mut req = request("GET", link);
        req.headers_mut().remove("cookie");
        let response = call(&server, req).await;
        assert_eq!(response.status(), StatusCode::OK, "{link}");
        assert_eq!(
            response.headers()["content-type"],
            "text/html; charset=utf-8"
        );
        assert!(
            String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
                .contains("<div id=\"root\"")
        );
    }
    // A phone's home screen reads the manifest and PNG icons, signed in or not.
    let mut req = request("GET", "/manifest.webmanifest");
    req.headers_mut().remove("cookie");
    let response = call(&server, req).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["content-type"],
        "application/manifest+json"
    );
    let manifest: Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let icons = manifest["icons"].as_array().unwrap();
    assert!(icons.iter().any(|icon| icon["purpose"] == "maskable"));
    let paths = icons
        .iter()
        .map(|icon| icon["src"].as_str().unwrap())
        .chain(["/apple-touch-icon.png"]);
    for path in paths {
        let mut req = request("GET", path);
        req.headers_mut().remove("cookie");
        let response = call(&server, req).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-type"], "image/png", "{path}");
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(body.starts_with(b"\x89PNG"), "{path}");
    }
    for invalid in ["/c/", "/c/..", "/c/a/b", "/c/a%2Fb", "/c/a%20b", "/c"] {
        assert_eq!(
            call(&server, request("GET", invalid)).await.status(),
            StatusCode::NOT_FOUND,
            "{invalid}"
        );
    }
    // The old protocol is gone.
    assert_eq!(
        call(&server, request("GET", "/api/ws")).await.status(),
        StatusCode::NOT_FOUND
    );
    let mut bad = watch(&server, "../etc").await;
    assert_eq!(
        next(&mut bad).await["streamError"]["code"],
        "invalid_argument"
    );
    let mut missing = watch(&server, "never-created").await;
    assert_eq!(next(&mut missing).await["streamError"]["code"], "not_found");
    server.close().await;
}

#[tokio::test]
async fn a_turn_streams_to_every_watcher_and_a_reopened_conversation_replays_once() {
    let (dir, server, closed) = fixture(json!([
        {"reasoning":"checking", "calls":[{"id":"read-note","name":"read","args":"{\"path\":\"note.txt\"}"}]},
        {"text":"A streamed answer.","chunk":2,"delta_delay_ms":1,"usage":{"input":456,"output":30,"cached_input":120}}
    ]));
    std::fs::write(dir.path().join("note.txt"), "fixture text").unwrap();
    let id = create(&server).await;
    let mut first = watch(&server, &id).await;
    let snapshot = next(&mut first).await;
    assert_eq!(snapshot["snapshot"]["conversationId"], id);
    let root = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(root["name"], "root");
    assert_eq!(root["contextWindow"], "128000");
    // A second tab is a second watcher of the same conversation.
    let mut second = watch(&server, &id).await;
    next(&mut second).await;

    send(&server, &id, "Read the note").await;
    let seen = until(&mut first, turn_ended("root")).await;
    let streamed: String = seen
        .iter()
        .filter_map(|v| v["agent"]["delta"]["text"].as_str())
        .collect();
    assert!(streamed.contains("A streamed answer."), "{streamed}");
    let settled = entries(&seen, "root");
    assert_eq!(settled[0]["message"]["role"], "ROLE_USER");
    assert_eq!(settled[0]["message"]["text"], "Read the note");
    assert!(settled.iter().any(|e| {
        e["toolResult"]["output"]
            .as_str()
            .is_some_and(|s| s.contains("fixture text"))
    }));
    assert_eq!(
        settled
            .iter()
            .filter(|e| e.get("toolCall").is_some())
            .count(),
        1,
        "a call is one entry, however it was announced"
    );
    let states: Vec<_> = status_of(&seen, "root")
        .iter()
        .map(|s| s["state"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(states.first().unwrap(), "AGENT_STATE_RUNNING");
    assert_eq!(states.last().unwrap(), "AGENT_STATE_IDLE");
    assert_eq!(
        status_of(&seen, "root").last().unwrap()["contextTokens"],
        "456"
    );
    let ended = seen.last().unwrap();
    assert_eq!(ended["agent"]["turnEnded"]["reason"], "REASON_COMPLETE");
    let mirrored = until(&mut second, turn_ended("root")).await;
    assert_eq!(mirrored, seen, "both tabs see the same changes in order");
    assert!(
        !seen.iter().any(|v| v.get("title").is_some()),
        "first input must not persist a manual name"
    );

    let listed = ok(&server, "ListConversations", json!({})).await;
    let chat = &listed["conversations"][0];
    assert_ne!(chat["title"], "Read the note");
    assert!(
        server
            .store
            .metadata(&server.path(&id).unwrap())
            .unwrap()
            .name
            .is_none()
    );
    let renamed = ok(
        &server,
        "RenameConversation",
        json!({"id": id, "title": "Saved note", "revision": chat["revision"]}),
    )
    .await;
    assert_eq!(renamed["title"], "Saved note");
    assert_eq!(next(&mut first).await["title"]["title"], "Saved note");

    // Closing it releases its resources; watching it again resumes it.
    drop(first);
    drop(second);
    tokio::time::sleep(Duration::from_millis(20)).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let mut again = watch(&server, &id).await;
    let replay = next(&mut again).await;
    let agent = &replay["snapshot"]["agents"][0];
    let transcript = agent["transcript"].as_array().unwrap();
    assert_eq!(
        transcript
            .iter()
            .filter(|e| e["message"]["role"] == "ROLE_ASSISTANT")
            .count(),
        1
    );
    assert_eq!(replay["snapshot"]["title"], "Saved note");
    assert_eq!(agent["status"]["contextTokens"], "456");
    assert!(!replay.to_string().contains("opaque"));
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn conversations_name_their_project_and_start_only_in_known_ones() {
    let (dir, server, _) = fixture(json!([]));
    let project = dir.path().join("demo-db");
    std::fs::create_dir(&project).unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    // A conversation from the terminal, started in the project, followed by
    // more than 500 newer conversations in another directory.
    let meta = json!({"format":"bruh-session","version":3,
        "meta":{"provider":{"type":"mock","name":"default"},"model":"mock-1","cwd":project.display().to_string()}});
    let item = json!({"kind":"item","data":{"type":"message","role":"user","text":"hi"}});
    std::fs::write(
        sessions.join("1789376988-000000.jsonl"),
        format!("{meta}\n{item}\n"),
    )
    .unwrap();
    let noisy = dir.path().join("noisy");
    std::fs::create_dir(&noisy).unwrap();
    let noisy_meta = json!({"format":"bruh-session","version":3,
        "meta":{"provider":{"type":"mock","name":"default"},"model":"mock-1","cwd":noisy.display().to_string()}});
    for i in 1..=505 {
        std::fs::write(
            sessions.join(format!("1789376988-{i:06}.jsonl")),
            format!("{noisy_meta}\n{item}\n"),
        )
        .unwrap();
    }
    server.store.reconcile().unwrap();

    let listed = ok(&server, "ListConversations", json!({})).await;
    let conversations = listed["conversations"].as_array().unwrap();
    assert_eq!(conversations.len(), 506);
    assert!(
        conversations
            .iter()
            .any(|c| c["cwd"] == project.display().to_string())
    );

    // In the server's own directory, by default or by name.
    for request in [json!({}), json!({"cwd": dir.path().display().to_string()})] {
        let id = ok(&server, "CreateConversation", request).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut tab = watch(&server, &id).await;
        let snapshot = next(&mut tab).await;
        assert_eq!(
            snapshot["snapshot"]["agents"][0]["status"]["cwd"],
            dir.path().display().to_string()
        );
    }

    // In a project the store knows.
    let id = ok(
        &server,
        "CreateConversation",
        json!({"cwd": project.display().to_string()}),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    assert_eq!(
        snapshot["snapshot"]["agents"][0]["status"]["cwd"],
        project.display().to_string()
    );

    // Anywhere else is refused, even an existing directory.
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    for cwd in [
        elsewhere.display().to_string(),
        "/".into(),
        "relative".into(),
    ] {
        assert_eq!(
            rpc(&server, "CreateConversation", json!({"cwd": cwd})).await,
            Err("invalid_argument".into()),
            "{cwd}"
        );
    }
    // A known project that is gone is not a place to work.
    std::fs::remove_dir(&project).unwrap();
    assert_eq!(
        rpc(
            &server,
            "CreateConversation",
            json!({"cwd": project.display().to_string()})
        )
        .await,
        Err("failed_precondition".into())
    );
    drop(tab);
    server.close().await;
}

#[tokio::test]
async fn closing_every_tab_stops_nothing_and_input_queues_into_a_running_turn() {
    let (_dir, server, closed) = fixture(json!([
        {"calls":[{"id":"nap","name":"sleep","args":"{\"ms\":300}"}]},
        {"text":"woke up"}
    ]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "take a nap").await;
    until(&mut tab, |v| v["agent"]["entry"].get("toolCall").is_some()).await;
    drop(tab);
    // Sent while it runs: queued, not refused.
    send(&server, &id, "and then this").await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(
        closed.load(Ordering::SeqCst),
        0,
        "a running turn is not reaped"
    );
    let mut tab = watch(&server, &id).await;
    let mut seen = vec![next(&mut tab).await];
    if !seen[0].to_string().contains("woke up") {
        seen.extend(
            until(&mut tab, |v| {
                v["agent"]["entry"]["message"]["text"] == "woke up"
            })
            .await,
        );
    }
    // It joined the running turn at its next boundary, before the answer.
    let text = serde_json::to_string(&seen).unwrap();
    let (joined, answered) = (text.find("and then this"), text.find("woke up"));
    assert!(joined.is_some() && joined < answered, "{text}");
    server.close().await;
}

#[tokio::test]
async fn a_conversation_open_elsewhere_is_in_use_until_it_is_let_go() {
    let (dir, server, closed) = fixture(json!([]));
    // A terminal has this session open and is writing to it.
    let id = "1791757344-3124841";
    let path = dir.path().join("sessions").join(format!("{id}.jsonl"));
    let meta = bruh_core::session::Meta {
        provider: ProviderId::default_instance("mock"),
        model: "mock-2".into(),
        cwd: dir.path().display().to_string(),
    };
    let mut terminal = server.store.create(&path, &meta).unwrap();
    terminal
        .append(&bruh_core::Item::user("typed in the terminal"))
        .unwrap();

    let mut tab = watch(&server, id).await;
    let refused = next(&mut tab).await;
    assert_eq!(refused["streamError"]["code"], "aborted", "{refused}");
    let message = refused["streamError"]["message"].as_str().unwrap();
    assert!(
        message.contains("open in another bruh session"),
        "{message}"
    );
    assert_eq!(
        rpc(&server, "Send", json!({"conversationId": id, "text": "hi"})).await,
        Err("aborted".into()),
        "nothing is queued for a conversation it cannot write"
    );
    assert_eq!(closed.load(Ordering::SeqCst), 0, "nothing was set up");
    assert!(server.hub.live(id).is_none());

    // Once the terminal lets go, the same call opens it here.
    drop(terminal);
    let mut tab = watch(&server, id).await;
    let opened = next(&mut tab).await;
    assert!(
        opened["snapshot"]
            .to_string()
            .contains("typed in the terminal"),
        "{opened}"
    );
    server.close().await;
}

#[tokio::test]
async fn stop_answers_the_interrupted_call_and_the_conversation_carries_on() {
    let (_dir, server, _) = fixture(json!([
        {"calls":[{"id":"waiting","name":"sleep","args":"{\"ms\":60000}"}]},
        {"text":"still here"}
    ]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "wait").await;
    until(&mut tab, |v| v["agent"]["entry"].get("toolCall").is_some()).await;
    ok(&server, "Stop", json!({"conversationId": id})).await;
    let seen = until(&mut tab, turn_ended("root")).await;
    assert_eq!(
        seen.last().unwrap()["agent"]["turnEnded"]["reason"],
        "REASON_STOPPED"
    );
    assert!(
        entries(&seen, "root")
            .iter()
            .any(|e| { e["toolResult"]["id"] == "waiting" && e["toolResult"]["isError"] == true })
    );
    send(&server, &id, "you there?").await;
    let seen = until(&mut tab, turn_ended("root")).await;
    assert!(serde_json::to_string(&seen).unwrap().contains("still here"));
    server.close().await;
}

#[tokio::test]
async fn retries_are_notices_not_transcript() {
    let (_dir, server, _) = fixture(json!([
        {"error":"503 upstream connection refused", "retryable":true},
        {"text":"recovered", "usage":{"input":5200,"output":40}}
    ]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "hello").await;
    let seen = until(&mut tab, turn_ended("root")).await;
    let retries: Vec<_> = seen
        .iter()
        .filter(|v| v["agent"]["notice"]["level"] == "LEVEL_RETRY")
        .collect();
    assert_eq!(retries.len(), 1, "{seen:?}");
    assert!(
        retries[0]["agent"]["notice"]["text"]
            .as_str()
            .unwrap()
            .contains("Retry 1/")
    );
    let users = entries(&seen, "root")
        .iter()
        .filter(|e| e["message"]["role"] == "ROLE_USER")
        .count();
    assert_eq!(users, 1);
    server.close().await;
}

#[tokio::test]
async fn a_model_choice_is_checked_queued_applied_and_remembered() {
    let (_dir, server, closed) = fixture(json!([]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    for (selection, code) in [
        (
            json!({"provider":{"type":"unconfigured","name":"default"},"model":"alternate-fast"}),
            "failed_precondition",
        ),
        (
            json!({"provider":{"type":"alternate","name":"default"},"model":"missing"}),
            "invalid_argument",
        ),
        (
            json!({"provider":{"type":"alternate","name":"default"},"model":"alternate-fast","effort":"high"}),
            "invalid_argument",
        ),
    ] {
        let mut request = selection.clone();
        request["conversationId"] = json!(id);
        assert_eq!(
            rpc(&server, "Configure", request).await.unwrap_err(),
            code,
            "{selection}"
        );
    }
    ok(
        &server,
        "Configure",
        json!({"conversationId": id, "provider":{"type":"alternate","name":"default"},"model":"alternate-reasoning","effort":"low"}),
    )
    .await;
    let seen = until(&mut tab, |v| {
        v["agent"]["status"]["model"] == "alternate-reasoning"
            && v["agent"]["status"].get("pendingActions").is_none()
    })
    .await;
    let last = (*status_of(&seen, "root").last().unwrap()).clone();
    assert_eq!(
        last["provider"],
        json!({"type":"alternate","name":"default"})
    );
    assert_eq!(last["effort"], "low");
    // The provider asserts it got exactly this selection.
    send(&server, &id, "hello").await;
    until(&mut tab, |v| {
        v["agent"]["entry"]["message"]["text"] == "alternate reply"
    })
    .await;
    drop(tab);
    tokio::time::sleep(Duration::from_millis(20)).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let status = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(status["model"], "alternate-reasoning");
    assert_eq!(status["effort"], "low");
    server.close().await;
}

#[tokio::test]
async fn agents_appear_on_the_stream_take_the_humans_input_and_come_back() {
    let (_dir, server, closed) = fixture_with(
        json!([
            {"calls":[{"id":"c1","name":"script","args":"{\"op\":\"agents.spawn\",\"args\":{\"name\":\"helper\",\"task\":\"say hi\"}}"}]},
            {"agent":"helper","text":"hi from helper"},
            {"text":"helper said hi"},
            {"agent":"helper","text":"hello, human"}
        ]),
        true,
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "get a helper").await;
    let mut seen = until(&mut tab, turn_ended("root")).await;
    // Root results and child display events use independent streams. The root
    // can finish before the child's watcher catches up; wait for both sources.
    while status_of(&seen, "helper")
        .last()
        .is_none_or(|status| status["cost"]["steps"] != 1)
        || !entries(&seen, "helper")
            .iter()
            .any(|entry| entry["message"]["text"] == "hi from helper")
    {
        seen.push(next(&mut tab).await);
    }
    let helper = status_of(&seen, "helper");
    assert!(!helper.is_empty(), "the new agent appeared");
    assert_eq!(helper.last().unwrap()["cost"]["steps"], 1, "{seen:#?}");
    assert_eq!(helper.last().unwrap()["parent"], "root");
    let said: Vec<_> = entries(&seen, "helper")
        .iter()
        .filter_map(|e| e["message"]["text"].as_str().map(str::to_string))
        .collect();
    assert!(
        said.iter().any(|t| t.starts_with("[request #1 from root]")),
        "{said:?}"
    );
    assert!(said.iter().any(|t| t == "hi from helper"), "{said:?}");
    assert_eq!(
        entries(&seen, "helper")
            .iter()
            .find(|e| e["message"]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("[request")))
            .unwrap()["message"]["origin"],
        "ORIGIN_AGENT"
    );

    // The human types to the helper directly.
    ok(
        &server,
        "Send",
        json!({"conversationId": id, "agent": "helper", "text": "hello helper"}),
    )
    .await;
    until(&mut tab, |v| {
        v["agent"]["agent"] == "helper" && v["agent"]["entry"]["message"]["text"] == "hello, human"
    })
    .await;
    assert_eq!(
        rpc(
            &server,
            "DeleteAgent",
            json!({"conversationId": id, "agent": "root"})
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );

    // Reopened, the helper is back with its conversation.
    drop(tab);
    tokio::time::sleep(Duration::from_millis(50)).await;
    server.hub.reap(Duration::ZERO).await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let agents = snapshot["snapshot"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2, "{snapshot}");
    assert_eq!(agents[1]["status"]["name"], "helper");
    assert!(agents[1]["transcript"].to_string().contains("hello, human"));
    // Two round trips, each counted once however its usage reached us.
    assert_eq!(
        agents[1]["status"]["cost"]["steps"], 2,
        "{}",
        agents[1]["status"]
    );

    let deleted = ok(
        &server,
        "DeleteAgent",
        json!({"conversationId": id, "agent": "helper"}),
    )
    .await;
    assert_eq!(deleted["deleted"], json!(["helper"]));
    until(&mut tab, |v| v["removed"]["names"] == json!(["helper"])).await;
    server.close().await;
}

#[tokio::test]
async fn context_is_the_last_main_request_never_an_auxiliary_one() {
    use bruh_core::session::{Meta, SessionRecord};
    use bruh_core::{Item, Usage};

    let (dir, server, _) = fixture(json!([]));
    for main_input in [None, Some(0), Some(5200)] {
        let id = uuid::Uuid::new_v4().to_string();
        let path = server.path(&id).unwrap();
        let mut writer = server
            .store
            .create(
                &path,
                &Meta {
                    provider: ProviderId::default_instance("mock"),
                    model: "mock-1".into(),
                    cwd: dir.path().display().to_string(),
                },
            )
            .unwrap();
        writer.append(&Item::user("retained prompt")).unwrap();
        if let Some(input) = main_input {
            for input in [1000, input] {
                writer
                    .append_usage(&Usage {
                        input,
                        output: 40,
                        ..Usage::default()
                    })
                    .unwrap();
            }
        }
        // A compaction can be the last measured work in a journal, but is
        // never the conversation's level.
        for input in [900, 3500] {
            writer
                .append_records(&[SessionRecord::AuxiliaryUsage(
                    Usage {
                        input,
                        output: 60,
                        ..Usage::default()
                    }
                    .into(),
                )])
                .unwrap();
        }
        drop(writer);
        let mut tab = watch(&server, &id).await;
        let snapshot = next(&mut tab).await;
        let status = &snapshot["snapshot"]["agents"][0]["status"];
        assert_eq!(
            status.get("contextTokens"),
            main_input.map(|i| json!(i.to_string())).as_ref(),
            "{main_input:?}: {status}"
        );
    }
    server.close().await;
}

#[tokio::test]
async fn a_reopened_conversation_shows_each_reasoning_items_journaled_thinking_time() {
    use bruh_core::session::{Meta, SessionRecord, UsageSample};
    use bruh_core::{Item, Usage};
    use std::time::Duration;

    let (dir, server, _) = fixture(json!([]));
    let id = uuid::Uuid::new_v4().to_string();
    let path = server.path(&id).unwrap();
    let mut writer = server
        .store
        .create(
            &path,
            &Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.path().display().to_string(),
            },
        )
        .unwrap();
    let reasoning = |text: &str| {
        SessionRecord::Item(Item::Reasoning {
            text: text.into(),
            opaque: None,
        })
    };
    writer
        .append_records(&[
            SessionRecord::Item(Item::user("think")),
            reasoning("[Reasoning redacted]"),
            reasoning("Plan."),
            SessionRecord::Item(Item::assistant("Done.")),
            SessionRecord::Usage(
                UsageSample::timed(Usage::default(), Duration::from_secs(2), None)
                    .thinking(vec![None, Some(Duration::from_millis(1500))]),
            ),
        ])
        .unwrap();
    drop(writer);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let times: Vec<_> = snapshot["snapshot"]["agents"][0]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry.get("reasoning"))
        .map(|reasoning| reasoning.get("thinkingMs").cloned())
        .collect();
    assert_eq!(times, [None, Some(json!("1500"))]);
    server.close().await;
}

/// Reopened, each exchange is its own: a call ID reused in a later turn after
/// a refusal shows the load only on the second exchange, and a background
/// script's final audit (journaled on its own, right after its receipt)
/// shows nowhere: the collection shows the audit journaled with it.
#[tokio::test]
async fn reopened_exchanges_keep_only_their_own_cards() {
    use bruh_core::Item;
    use bruh_core::session::{ExecutionTrace, Meta, SessionRecord};
    use bruh_core::tool::{SkillLoad, SkillsPresentation, ToolPresentation};

    let (dir, server, _) = fixture(json!([]));
    let id = uuid::Uuid::new_v4().to_string();
    let mut writer = server
        .store
        .create(
            &server.path(&id).unwrap(),
            &Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.path().display().to_string(),
            },
        )
        .unwrap();
    let shown = ToolPresentation::Skills(SkillsPresentation {
        loads: vec![SkillLoad {
            id: "/skills/one/SKILL.md".into(),
            name: "one".into(),
            description: String::new(),
            directory: "/skills/one".into(),
            revision: "0".repeat(64),
            bytes: 3,
            instructions: "abc".into(),
        }],
    });
    let call = |id: &str, name: &str| {
        SessionRecord::Item(Item::ToolCall {
            id: id.into(),
            name: name.into(),
            args: "{}".into(),
            opaque: None,
        })
    };
    let result = |id: &str, output: &str, is_error: bool| {
        SessionRecord::Item(Item::ToolResult {
            id: id.into(),
            output: output.into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        })
    };
    let audit = |id: &str, standalone: bool| {
        SessionRecord::Execution(ExecutionTrace {
            call_id: id.into(),
            calls: Vec::new(),
            omitted: Default::default(),
            presentation: Some(shown.clone()),
            standalone: Some(standalone),
        })
    };
    writer
        .append_records(&[
            SessionRecord::Item(Item::user("load one")),
            call("c", "skills"),
            result("c", "plugin load rejected: context exceeds", true),
            SessionRecord::Item(Item::assistant("too big")),
            SessionRecord::Item(Item::user("try again")),
            call("c", "skills"),
            result("c", "Skill one is loaded for this chat.", false),
            audit("c", false),
            SessionRecord::Item(Item::assistant("loaded")),
            SessionRecord::Item(Item::user("in the background")),
            call("bg", "script"),
            result("bg", "receipt", false),
            audit("bg", true),
            SessionRecord::Item(Item::assistant("started")),
            SessionRecord::Item(Item::user("collect it")),
            call("collect", "tasks"),
            result("collect", "collected", false),
            audit("collect", false),
            SessionRecord::Item(Item::assistant("done")),
        ])
        .unwrap();
    drop(writer);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let exchanges: Vec<(String, String, usize)> = snapshot["snapshot"]["agents"][0]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| {
            if let Some(call) = entry.get("toolCall") {
                return Some(("call".into(), call["id"].as_str()?.into(), 0));
            }
            let result = entry.get("toolResult")?;
            Some((
                result["id"].as_str()?.into(),
                result["output"].as_str()?.into(),
                result["effects"].as_array().map_or(0, Vec::len),
            ))
        })
        .collect();
    let expected: Vec<(String, String, usize)> = [
        ("call", "c", 0),
        ("c", "plugin load rejected: context exceeds", 0),
        ("call", "c#2", 0),
        ("c#2", "Skill one is loaded for this chat.", 1),
        ("call", "bg", 0),
        ("bg", "receipt", 0),
        ("call", "collect", 0),
        ("collect", "collected", 1),
    ]
    .into_iter()
    .map(|(a, b, n)| (a.into(), b.into(), n))
    .collect();
    assert_eq!(exchanges, expected);
    server.close().await;
}

/// A result compaction has taken out of the agent's history still shows the
/// presentation journaled with it (a skill it loaded) when reopened.
#[tokio::test]
async fn a_compacted_results_card_returns_on_reopen() {
    use bruh_core::Item;
    use bruh_core::session::{ExecutionTrace, Meta, SessionRecord};
    use bruh_core::tool::{SkillLoad, SkillsPresentation, ToolPresentation};

    let (dir, server, _) = fixture(json!([]));
    let id = uuid::Uuid::new_v4().to_string();
    let mut writer = server
        .store
        .create(
            &server.path(&id).unwrap(),
            &Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.path().display().to_string(),
            },
        )
        .unwrap();
    let load = SkillLoad {
        id: "/skills/one/SKILL.md".into(),
        name: "one".into(),
        description: String::new(),
        directory: "/skills/one".into(),
        revision: "0".repeat(64),
        bytes: 3,
        instructions: "abc".into(),
    };
    writer
        .append_records(&[
            SessionRecord::Item(Item::user("use one")),
            SessionRecord::Item(Item::ToolCall {
                id: "load".into(),
                name: "skills".into(),
                args: json!({"action": "load", "skill": "one"}).to_string(),
                opaque: None,
            }),
            SessionRecord::Item(Item::ToolResult {
                id: "load".into(),
                output: "Skill one is loaded for this chat.".into(),
                output_kind: Default::default(),
                metadata: Default::default(),
                elapsed: None,
                is_error: false,
                presentation: None,
                synthetic: None,
                images: Vec::new(),
            }),
            SessionRecord::Execution(ExecutionTrace {
                call_id: "load".into(),
                calls: Vec::new(),
                omitted: Default::default(),
                presentation: Some(ToolPresentation::Skills(SkillsPresentation {
                    loads: vec![load],
                })),
                standalone: Some(false),
            }),
            SessionRecord::Item(Item::assistant("loaded")),
            SessionRecord::Compacted(vec![Item::user("summary")]),
        ])
        .unwrap();
    drop(writer);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let result = snapshot["snapshot"]["agents"][0]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|entry| entry.get("toolResult"))
        .expect("the compacted result is still in the transcript");
    assert_eq!(
        result["effects"][0]["@type"], "type.googleapis.com/bruh.web.v1.SkillLoad",
        "{result}"
    );
    assert_eq!(result["effects"][0]["name"], "one");
    server.close().await;
}

/// A browser reads Watch as proto3 JSON: an effect arrives as an `Any` named
/// by type with its fields inline, not as bytes it could not decode.
#[tokio::test]
async fn a_json_watch_carries_a_results_effects_inline_and_named_by_type() {
    use bruh_core::Item;
    use bruh_core::session::Meta;

    let (dir, server, _) = fixture(json!([]));
    let id = uuid::Uuid::new_v4().to_string();
    let mut writer = server
        .store
        .create(
            &server.path(&id).unwrap(),
            &Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: dir.path().display().to_string(),
            },
        )
        .unwrap();
    let presentation: bruh_core::tool::ToolPresentation = serde_json::from_str(include_str!(
        "../../core/src/fixtures/commit-presentation.json"
    ))
    .unwrap();
    // As core journals a command's commits: an execution record beside its result.
    let trace = bruh_core::session::SessionRecord::Execution(bruh_core::session::ExecutionTrace {
        call_id: "git".into(),
        calls: Vec::new(),
        omitted: Default::default(),
        presentation: Some(presentation),
        standalone: Some(false),
    });
    for item in [
        Item::user("commit it"),
        Item::ToolCall {
            id: "git".into(),
            name: "bash".into(),
            args: json!({"command": "git commit -am 'Add the parser'"}).to_string(),
            opaque: None,
        },
        Item::ToolResult {
            id: "git".into(),
            output: "[main 1a2b3c4] Add the parser".into(),
            output_kind: Default::default(),
            metadata: Default::default(),
            elapsed: None,
            is_error: false,
            presentation: None,
            synthetic: None,
            images: Vec::new(),
        },
    ] {
        writer.append(&item).unwrap();
    }
    writer.append_records(&[trace]).unwrap();
    drop(writer);
    let mut tab = watch(&server, &id).await;
    let snapshot = next(&mut tab).await;
    let result = snapshot["snapshot"]["agents"][0]["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|entry| entry.get("toolResult"))
        .expect("the tool result");
    let effects = result["effects"].as_array().expect("effects");
    assert_eq!(effects.len(), 3, "{result}");
    assert_eq!(
        effects[0]["@type"],
        "type.googleapis.com/bruh.web.v1.Commit"
    );
    assert_eq!(effects[0]["subject"], "Add the parser");
    assert_eq!(effects[0]["files"][0]["status"], "STATUS_MODIFIED");
    assert!(effects[0].get("value").is_none(), "{}", effects[0]);
    assert_eq!(effects[2]["@type"], "type.googleapis.com/bruh.web.v1.Push");
    server.close().await;
}

#[tokio::test]
async fn model_catalogue_and_providers_are_validated() {
    let (_dir, server, _) = fixture(json!([]));
    let providers = ok(&server, "ListProviders", json!({})).await;
    assert!(
        providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |p| p["id"] == json!({"type":"unconfigured","name":"default"})
                    && p.get("available").is_none()
            )
    );
    let info = ok(
        &server,
        "GetModelInfo",
        json!({"provider": {"type":"alternate","name":"default"}}),
    )
    .await;
    assert_eq!(info["defaultModel"], "alternate-fast");
    assert!(info.get("efforts").is_none());
    let info = ok(
        &server,
        "GetModelInfo",
        json!({"provider": {"type":"alternate","name":"default"}, "model": "alternate-reasoning"}),
    )
    .await;
    assert_eq!(info["efforts"], json!(["low", "high"]));
    for request in [
        json!({"provider": {"type":"missing","name":"default"}}),
        json!({"provider": {"type":"unconfigured","name":"default"}}),
        json!({"provider": {"type":"alternate","name":"default"}, "model": "mock-2"}),
    ] {
        assert_eq!(
            rpc(&server, "GetModelInfo", request.clone())
                .await
                .unwrap_err(),
            "invalid_argument",
            "{request}"
        );
    }
    server.close().await;
}

#[tokio::test]
async fn image_and_file_uploads_are_persistent_bounded_and_model_readable() {
    let (_dir, server, _) = fixture(json!([]));
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(40, 30)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let mut req = request("POST", "/api/uploads?name=photo.png");
    *req.body_mut() = Body::from(png.into_inner());
    let response = call(&server, req).await;
    assert_eq!(response.status(), StatusCode::OK);
    let file: uploads::Attachment = serde_json::from_value(body(response).await).unwrap();
    assert_eq!(file.media_type, "image/jpeg");
    let (saved, path) = server.uploads.get(&file.id).unwrap();
    assert_eq!(saved.name, "photo.png");
    let flattened = image::load_from_memory(&std::fs::read(&path).unwrap())
        .unwrap()
        .to_rgb8();
    assert_eq!(
        flattened.dimensions(),
        (40, 30),
        "small upload was enlarged"
    );
    assert!(
        flattened
            .get_pixel(0, 0)
            .0
            .iter()
            .all(|channel| *channel > 245)
    );
    let ToolOut::Done(result) = tools::Read
        .run(
            json!({"path":path}),
            &ToolCtx {
                cwd: server.options.cwd.clone(),
            },
        )
        .await
    else {
        panic!("read did not finish")
    };
    assert!(!result.is_error);
    assert_eq!(result.images.len(), 1);
    assert_eq!(result.images[0].media_type, "image/jpeg");
    let response = call(
        &server,
        request("GET", &format!("/api/uploads/{}", file.id)),
    )
    .await;
    assert_eq!(response.headers()["content-type"], "image/jpeg");
    assert!(
        response.headers()["content-disposition"]
            .to_str()
            .unwrap()
            .starts_with("attachment;")
    );
    let mut req = request("POST", "/api/uploads?name=notes.txt");
    *req.body_mut() = Body::from("Uploaded text fixture");
    let text: uploads::Attachment =
        serde_json::from_value(body(call(&server, req).await).await).unwrap();
    let prompt = server
        .uploads
        .prompt(
            "Please review".into(),
            "",
            vec![file.id.clone(), text.id.clone()],
        )
        .unwrap();
    let (display, attachments) = uploads::display_prompt(&prompt);
    assert_eq!(display, "Please review");
    assert_eq!(attachments.len(), 2);
    assert!(prompt.contains("use read") || prompt.contains("use read for"));
    assert!(server.uploads.get("../secrets").is_err());
    assert!(server.path("../secrets").is_err());
    assert!(
        server
            .uploads
            .prompt("".into(), "", vec!["not-an-id".into()])
            .is_err()
    );
    let (_, path) = server.uploads.get(&text.id).unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "Uploaded text fixture"
    );
    server.close().await;
}

#[tokio::test]
async fn slow_making_progress_uploads_exceeding_60s_succeed_while_stalled_uploads_time_out() {
    tokio::time::pause();
    let (_dir, server, _) = fixture(json!([]));

    // A slow upload that sends chunks every 25 s for 100 s (> 60 s total) succeeds.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut req = request("POST", "/api/uploads?name=slow.txt");
    *req.body_mut() = Body::from_stream(stream);
    let server_call = server.clone();
    let slow_start = tokio::time::Instant::now();
    let handle = tokio::spawn(async move { call(&server_call, req).await });
    tx.send(Ok(Bytes::from_static(b"part1-"))).await.unwrap();
    tokio::task::yield_now().await;
    for part in [b"part2-".as_slice(), b"part3-", b"part4-", b"part5"] {
        tokio::time::advance(Duration::from_secs(25)).await;
        tokio::task::yield_now().await;
        tx.send(Ok(Bytes::copy_from_slice(part))).await.unwrap();
    }
    drop(tx);
    let response = handle.await.unwrap();
    assert!(slow_start.elapsed() >= Duration::from_secs(100));
    assert_eq!(response.status(), StatusCode::OK);
    let saved: uploads::Attachment = serde_json::from_value(body(response).await).unwrap();
    let (_, path) = server.uploads.get(&saved.id).unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "part1-part2-part3-part4-part5"
    );

    // A stalled upload that stops sending for > 30 s times out after ~30 s and frees the permit.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
    let mut req = request("POST", "/api/uploads?name=stalled.txt");
    *req.body_mut() = Body::from_stream(stream);
    let server_call = server.clone();
    let stall_start = tokio::time::Instant::now();
    let handle = tokio::spawn(async move { call(&server_call, req).await });
    tx.send(Ok(Bytes::from_static(b"partial"))).await.unwrap();
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_secs(29)).await;
    tokio::task::yield_now().await;
    assert!(
        !handle.is_finished(),
        "upload should not time out before 30 s"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let response = handle.await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let elapsed = stall_start.elapsed();
    assert!(
        elapsed >= Duration::from_secs(30) && elapsed < Duration::from_secs(40),
        "expected ~30 s idle timeout, got {elapsed:?}"
    );
    drop(tx);

    // The upload permit was released, so another upload works immediately.
    let mut req = request("POST", "/api/uploads?name=after.txt");
    *req.body_mut() = Body::from("ok");
    assert_eq!(call(&server, req).await.status(), StatusCode::OK);
    server.close().await;
}

#[tokio::test]
async fn image_uploads_only_downscale_when_the_dimension_limit_is_exceeded() {
    let (_dir, server, _) = fixture(json!([]));
    for (width, height, expected) in [
        (1, 1, (1, 1)),
        (2048, 40, (2048, 40)),
        (4096, 1024, (2048, 512)),
        (1024, 4096, (512, 2048)),
    ] {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(width, height)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let attachment = server
            .uploads
            .save("test.png".into(), png.get_ref())
            .unwrap();
        let (_, path) = server.uploads.get(&attachment.id).unwrap();
        let image = image::load_from_memory(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), expected);
    }
    server.close().await;
}

#[test]
fn private_bind_and_token_permissions() {
    let dir = tempfile::tempdir().unwrap();
    for address in ["0.0.0.0:7777", "[::]:7777", "8.8.8.8:7777"] {
        assert!(
            Options::new(
                address.parse().unwrap(),
                dir.path().into(),
                dir.path().join("sessions"),
                TOKEN.into()
            )
            .is_err()
        );
    }
    let path = dir.path().join("token");
    let token = token_from_file(&path).unwrap();
    assert_eq!(token, token_from_file(&path).unwrap());
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "atomic token creation should leave no temporary files"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let concurrent_dir = dir.path().join("concurrent");
    std::fs::create_dir(&concurrent_dir).unwrap();
    let concurrent_path = concurrent_dir.join("token");
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let path = concurrent_path.clone();
            std::thread::spawn(move || token_from_file(&path).unwrap())
        })
        .collect();
    let tokens: Vec<String> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    for other in &tokens[1..] {
        assert_eq!(other, &tokens[0]);
    }
    assert_eq!(std::fs::read_dir(&concurrent_dir).unwrap().count(), 1);
    let empty_path = dir.path().join("empty-token");
    std::fs::write(&empty_path, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&empty_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(token_from_file(&empty_path).is_err());
    let mut options = Options::new(
        "127.0.0.1:7777".parse().unwrap(),
        dir.path().into(),
        dir.path().join("sessions"),
        TOKEN.into(),
    )
    .unwrap();
    options.allowed_hosts.push("workstation".into());
    assert!(options.host_matches("workstation"));
    assert!(options.host_matches("workstation:7777"));
    assert!(options.host_matches("WORKSTATION:7777"));
    assert!(!options.host_matches("workstation:8888"));
    assert!(!options.host_matches("other:7777"));
}

#[tokio::test]
async fn a_snapshot_carries_the_latest_turns_and_earlier_ones_page_in_by_epoch() {
    // Four turns of 48 KiB answers: more than the root's 128 KiB window.
    let answer = |n: usize| json!({"text": format!("answer {n} {}", "x".repeat(48 * 1024))});
    let (_dir, server, _) = fixture(json!([answer(1), answer(2), answer(3), answer(4)]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    let mut settled = vec![];
    for n in 1..=4 {
        send(&server, &id, &format!("question {n}")).await;
        let seen = until(&mut tab, turn_ended("root")).await;
        settled.extend(entries(&seen, "root").into_iter().cloned());
    }
    assert_eq!(settled.len(), 8);

    let mut fresh = watch(&server, &id).await;
    let snapshot = next(&mut fresh).await;
    let root = &snapshot["snapshot"]["agents"][0];
    // Whole turns, latest first, within the budget: the last two.
    assert_eq!(root["transcriptStart"], "4");
    let mut transcript: Vec<Value> = root["transcript"].as_array().unwrap().clone();
    assert_eq!(transcript, settled[4..]);
    assert_eq!(transcript[0]["message"]["text"], "question 3");
    // The prompt to send again comes whatever the window holds.
    assert_eq!(root["lastPrompt"]["text"], "question 4");
    let epoch = root["transcriptEpoch"].as_str().unwrap().to_string();

    // Earlier entries page in, oldest first, until the start.
    let mut before = "4".to_string();
    while before != "0" {
        let page = ok(
            &server,
            "GetTranscript",
            json!({"conversationId": id, "before": before, "epoch": epoch}),
        )
        .await;
        let mut entries = page["entries"].as_array().unwrap().clone();
        assert!(!entries.is_empty());
        entries.append(&mut transcript);
        transcript = entries;
        before = page["start"].as_str().unwrap_or("0").to_string();
    }
    assert_eq!(transcript, settled);

    // Another epoch's indices are not this transcript's.
    assert_eq!(
        rpc(
            &server,
            "GetTranscript",
            json!({"conversationId": id, "before": "4", "epoch": "1"}),
        )
        .await,
        Err("failed_precondition".into())
    );
    // Nor are indices past its end.
    assert_eq!(
        rpc(
            &server,
            "GetTranscript",
            json!({"conversationId": id, "before": "9", "epoch": epoch}),
        )
        .await,
        Err("failed_precondition".into())
    );
}

#[tokio::test]
async fn empty_post_tool_completion_retries_and_surfaces_failure_when_exhausted() {
    let (dir, server, _closed) = fixture(json!([
        {"calls":[{"id":"rm","name":"read","args":"{\"path\":\"note.txt\"}"}]},
        {"reasoning":"","usage":{"input":400,"output":10}},
        {"text":"Recovered after empty post-tool step."},
        {"calls":[{"id":"rm-2","name":"read","args":"{\"path\":\"note.txt\"}"}]},
        {"usage":{"input":410,"output":10}},
        {"usage":{"input":410,"output":10}},
        {"usage":{"input":410,"output":10}}
    ]));
    std::fs::write(dir.path().join("note.txt"), "ok").unwrap();
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;

    send(&server, &id, "first task").await;
    let recovered = until(&mut tab, turn_ended("root")).await;
    assert_eq!(
        recovered.last().unwrap()["agent"]["turnEnded"]["reason"],
        "REASON_COMPLETE"
    );
    assert!(recovered.iter().any(|v| {
        v["agent"]["notice"]["level"] == "LEVEL_RETRY"
            && v["agent"]["notice"]["retry"]["attempt"] == 1
    }));
    let settled = entries(&recovered, "root");
    assert!(settled.iter().any(|e| {
        e["message"]["text"]
            .as_str()
            .is_some_and(|s| s == "Recovered after empty post-tool step.")
    }));

    send(&server, &id, "second task").await;
    let failed = until(&mut tab, turn_ended("root")).await;
    let ended = &failed.last().unwrap()["agent"]["turnEnded"];
    assert_eq!(ended["reason"], "REASON_FAILED", "{ended:#?}");
    assert!(
        ended["error"]
            .as_str()
            .is_some_and(|s| s.contains("model returned an empty response after 2 retries")),
        "{ended:#?}"
    );
    assert!(
        status_of(&failed, "root").last().unwrap()["lastError"]
            .as_str()
            .is_some_and(|s| s.contains("without usable output"))
    );
    server.close().await;
}

#[tokio::test]
async fn a_browser_gets_streamed_text_gathered_into_fewer_updates_in_order() {
    // One character per delta, no delay: far more deltas than frames.
    let text = "Streamed text arrives in many small deltas and leaves in few. ".repeat(8);
    let (_dir, server, _) = fixture(json!([{ "text": text, "chunk": 1 }]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "Say it").await;
    let seen = until(&mut tab, turn_ended("root")).await;
    let deltas: Vec<&str> = seen
        .iter()
        .filter_map(|v| v["agent"]["delta"]["text"].as_str())
        .collect();
    assert_eq!(deltas.concat(), text, "nothing lost, reordered or repeated");
    assert!(
        deltas.len() < text.chars().count() / 4,
        "{} updates for {} deltas",
        deltas.len(),
        text.chars().count()
    );
    // Gathered text never overtakes the entry that settles it.
    let settled = seen
        .iter()
        .position(|v| v["agent"]["entry"]["message"]["role"] == "ROLE_ASSISTANT")
        .unwrap();
    assert!(
        seen[settled..]
            .iter()
            .all(|v| v["agent"].get("delta").is_none())
    );
}
