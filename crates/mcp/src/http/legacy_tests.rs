use super::*;
use crate::{ApplyState, Reconciler};
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bruh_config::{Config, ConfigHub, MemoryLoader};
use bruh_core::Registry;
use futures_util::stream;
use serde_json::json;
use std::{collections::BTreeMap, convert::Infallible, sync::Mutex as SyncMutex};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

const WAIT: Duration = Duration::from_secs(5);
type Sender = mpsc::UnboundedSender<String>;

struct Behavior {
    post_status: StatusCode,
    get_status: StatusCode,
    endpoint: Option<String>,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            post_status: StatusCode::METHOD_NOT_ALLOWED,
            get_status: StatusCode::OK,
            endpoint: None,
        }
    }
}

#[derive(Debug)]
struct Request {
    operation: String,
    authorization: Option<String>,
    marker: Option<String>,
}

#[derive(Default)]
struct Server {
    behavior: Behavior,
    requests: SyncMutex<Vec<Request>>,
    sessions: SyncMutex<Vec<Option<Sender>>>,
}

impl Server {
    fn record(&self, operation: &str, headers: &HeaderMap) {
        let header = |key| {
            headers
                .get(key)
                .map(|value| value.to_str().unwrap().to_string())
        };
        self.requests.lock().unwrap().push(Request {
            operation: operation.into(),
            authorization: header("authorization"),
            marker: header("x-fixture"),
        });
    }
    fn operations(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.operation.clone())
            .collect()
    }
    fn session(&self, index: usize) -> Sender {
        self.sessions.lock().unwrap()[index]
            .as_ref()
            .unwrap()
            .clone()
    }
}

struct Fixture {
    url: String,
    addr: std::net::SocketAddr,
    server: Arc<Server>,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn start(behavior: Behavior) -> Self {
        let server = Arc::new(Server {
            behavior,
            ..Server::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/sse", get(events).post(probe))
            .route("/messages", post(message))
            .with_state(server.clone());
        Self {
            url: format!("http://{addr}/sse"),
            addr,
            server,
            task: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn probe(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    assert_eq!(body["method"], "initialize");
    server.record("POST /sse", &headers);
    rejection(server.behavior.post_status)
}

fn rejection(status: StatusCode) -> Response {
    if status == StatusCode::UNAUTHORIZED {
        return (
            status,
            [(
                "www-authenticate",
                r#"Bearer resource_metadata="https://never-contact.test/metadata""#,
            )],
            "auth required",
        )
            .into_response();
    }
    (status, "not a Streamable HTTP endpoint").into_response()
}

async fn events(State(server): State<Arc<Server>>, headers: HeaderMap) -> Response {
    server.record("GET /sse", &headers);
    if server.behavior.get_status != StatusCode::OK {
        return rejection(server.behavior.get_status);
    }
    let (sender, receiver) = mpsc::unbounded_channel();
    {
        let mut sessions = server.sessions.lock().unwrap();
        let endpoint = server
            .behavior
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("messages?sessionId={}", sessions.len()));
        sender
            .send(format!(
                ": hello\r\n\r\nevent: endpoint\r\ndata: {endpoint}\r\n\r\n"
            ))
            .unwrap();
        sessions.push(Some(sender));
    }
    let body = Body::from_stream(stream::unfold(receiver, |mut receiver| async {
        receiver
            .recv()
            .await
            .map(|frame| (Ok::<_, Infallible>(frame), receiver))
    }));
    ([("content-type", "text/event-stream; charset=utf-8")], body).into_response()
}

async fn message(
    State(server): State<Arc<Server>>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> StatusCode {
    let session: usize = uri
        .query()
        .unwrap()
        .strip_prefix("sessionId=")
        .unwrap()
        .parse()
        .unwrap();
    let method = body["method"].as_str().unwrap();
    server.record(&format!("{session}:{method}"), &headers);
    let result = match method {
        "initialize" => json!({
            "protocolVersion":"2024-11-05",
            "capabilities":{"tools":{"listChanged":true}},
            "serverInfo":{"name":"legacy-fixture", "version":"1"},
        }),
        "notifications/initialized" | "notifications/cancelled" => return StatusCode::ACCEPTED,
        "tools/list" => {
            json!({"tools":[{"name":format!("ping{session}"),"inputSchema":{"type":"object"}}]})
        }
        "tools/call" if body["params"]["arguments"]["wait"] == true => return StatusCode::ACCEPTED,
        "tools/call" => json!({"content":[{"type":"text","text":format!("pong{session}")}]}),
        _ => panic!("unexpected method {method}"),
    };
    if let Some(sender) = server.sessions.lock().unwrap()[session].as_ref() {
        let reply = json!({"jsonrpc":"2.0", "id":body["id"], "result":result});
        let _ = sender.send(format!("event: message\ndata: {reply}\n\n"));
    }
    StatusCode::ACCEPTED
}

fn server_config(url: String, transport: HttpMcpTransport) -> McpServer {
    McpServer {
        enabled: true,
        catalog_ttl_seconds: None,
        stdio: None,
        http: Some(HttpMcpServer {
            url,
            headers: BTreeMap::new(),
            transport,
            allow_insecure_http: false,
        }),
    }
}

async fn run_tool(registry: &Registry, name: &str) -> Done {
    let tool = registry.get(name).unwrap();
    let ToolOut::Done(done) =
        tokio::time::timeout(WAIT, tool.run(json!({}), &ToolCtx { cwd: "/tmp".into() }))
            .await
            .unwrap()
    else {
        panic!()
    };
    done
}

async fn until(condition: impl Fn() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("condition not reached");
}

#[tokio::test]
async fn sse_discovers_calls_refreshes_and_reconnects_after_stream_closure_without_replay() {
    let fixture = Fixture::start(Behavior::default()).await;
    let temp = tempfile::tempdir().unwrap();
    let mut desired = Config::default();
    let mut config = server_config(fixture.url.clone(), HttpMcpTransport::Sse);
    config
        .http
        .as_mut()
        .unwrap()
        .headers
        .insert("X-Fixture".into(), "both requests".into());
    desired.mcp.servers.insert("legacy".into(), config);
    let loader = MemoryLoader::new(desired.clone());
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let registry = Registry::new();
    let reconciler = Reconciler::start(
        hub.handle(),
        registry.clone(),
        Arc::new(HttpConnector::new(temp.path().into()).unwrap()),
    )
    .await;
    tokio::time::timeout(WAIT, reconciler.settle())
        .await
        .unwrap();
    assert_eq!(registry.names(), ["legacy.ping0"]);
    assert_eq!(
        fixture.server.operations(),
        [
            "GET /sse",
            "0:initialize",
            "0:notifications/initialized",
            "0:tools/list"
        ]
    );
    let done = run_tool(&registry, "legacy.ping0").await;
    assert_eq!(done.text, "pong0");
    assert!(!done.is_error);
    assert!(
        fixture
            .server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.marker.as_deref() == Some("both requests"))
    );

    fixture
        .server
        .session(0)
        .send(
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n"
                .into(),
        )
        .unwrap();
    until(|| {
        fixture
            .server
            .operations()
            .iter()
            .filter(|op| *op == "0:tools/list")
            .count()
            == 2
    })
    .await;

    let pinned = registry.get("legacy.ping0").unwrap();
    let pending = tokio::spawn({
        let pinned = pinned.clone();
        async move {
            pinned
                .run(json!({"wait":true}), &ToolCtx { cwd: "/tmp".into() })
                .await
        }
    });
    until(|| {
        fixture
            .server
            .operations()
            .iter()
            .filter(|op| *op == "0:tools/call")
            .count()
            == 2
    })
    .await;
    fixture.server.sessions.lock().unwrap()[0].take();
    let ToolOut::Done(interrupted) = tokio::time::timeout(WAIT, pending).await.unwrap().unwrap()
    else {
        panic!()
    };
    assert!(interrupted.is_error);
    until(|| registry.names() == ["legacy.ping1"]).await;
    let ToolOut::Done(revoked) = pinned.run(json!({}), &ToolCtx { cwd: "/tmp".into() }).await
    else {
        panic!()
    };
    assert!(revoked.is_error);
    assert_eq!(
        fixture
            .server
            .operations()
            .iter()
            .filter(|op| *op == "0:tools/call")
            .count(),
        2
    );
    assert!(
        !fixture
            .server
            .operations()
            .contains(&"1:tools/call".to_string())
    );
    assert_eq!(run_tool(&registry, "legacy.ping1").await.text, "pong1");

    let active = fixture.server.session(1);
    desired.mcp.servers.clear();
    loader.publish(desired);
    until(|| registry.is_empty()).await;
    tokio::time::timeout(WAIT, active.closed())
        .await
        .expect("GET left open on removal");
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn auto_falls_back_only_for_initial_transport_rejection() {
    for (mode, status, fallback) in [
        (HttpMcpTransport::Auto, StatusCode::BAD_REQUEST, true),
        (HttpMcpTransport::Auto, StatusCode::NOT_FOUND, true),
        (HttpMcpTransport::Auto, StatusCode::METHOD_NOT_ALLOWED, true),
        (HttpMcpTransport::Auto, StatusCode::UNAUTHORIZED, false),
        (HttpMcpTransport::Auto, StatusCode::FORBIDDEN, false),
        (HttpMcpTransport::Auto, StatusCode::TOO_MANY_REQUESTS, false),
        (HttpMcpTransport::Auto, StatusCode::BAD_GATEWAY, false),
        (
            HttpMcpTransport::StreamableHttp,
            StatusCode::METHOD_NOT_ALLOWED,
            false,
        ),
    ] {
        let fixture = Fixture::start(Behavior {
            post_status: status,
            ..Behavior::default()
        })
        .await;
        let temp = tempfile::tempdir().unwrap();
        let connector = HttpConnector::new(temp.path().into()).unwrap();
        let result = tokio::time::timeout(
            WAIT,
            connector.connect(
                "legacy",
                &server_config(fixture.url.clone(), mode),
                1,
                Cancellation::pending(),
            ),
        )
        .await
        .unwrap();
        if fallback {
            let connected = result.unwrap();
            assert_eq!(
                fixture.server.operations(),
                [
                    "POST /sse",
                    "GET /sse",
                    "0:initialize",
                    "0:notifications/initialized",
                    "0:tools/list"
                ]
            );
            connected.connection.close().await;
        } else {
            assert!(result.is_err());
            assert_eq!(fixture.server.operations(), ["POST /sse"]);
        }
    }
}

#[tokio::test]
async fn off_origin_endpoint_cannot_receive_requests_or_headers() {
    let other_server = Fixture::start(Behavior::default()).await;
    let fixture = Fixture::start(Behavior {
        endpoint: Some(other_server.url.clone()),
        ..Behavior::default()
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let connector = HttpConnector::new(temp.path().into()).unwrap();
    let mut config = server_config(fixture.url.clone(), HttpMcpTransport::Sse);
    config
        .http
        .as_mut()
        .unwrap()
        .headers
        .insert("Authorization".into(), "Bearer sentinel".into());
    let result = tokio::time::timeout(
        WAIT,
        connector.connect("legacy", &config, 1, Cancellation::pending()),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(fixture.server.operations(), ["GET /sse"]);
    assert!(other_server.server.operations().is_empty());
}

struct UnusedOAuth;

impl OAuthHttpClient for UnusedOAuth {
    fn execute(
        &self,
        _: rmcp::transport::auth::OAuthHttpRequest,
    ) -> rmcp::transport::auth::OAuthHttpClientFuture<'_> {
        panic!("plain HTTP must not trigger OAuth traffic");
    }
}

#[tokio::test]
async fn plain_http_requires_opt_in_off_loopback_and_never_uses_stored_oauth() {
    let fixture = Fixture::start(Behavior {
        get_status: StatusCode::UNAUTHORIZED,
        ..Behavior::default()
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let saved = oauth::tests::authorized(temp.path(), Arc::new(oauth::tests::Recorded::default()))
        .await
        .load()
        .await
        .unwrap()
        .unwrap();
    let remote = format!("http://playwright-mcp.test:{}/sse", fixture.addr.port());
    // Resolve the synthetic remote host to our local fixture without DNS or proxies.
    let mut connector = HttpConnector::new(temp.path().into()).unwrap();
    connector.client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve("playwright-mcp.test", fixture.addr)
        .build()
        .unwrap();
    connector.oauth = Arc::new(UnusedOAuth);
    let config = server_config(remote.clone(), HttpMcpTransport::Sse);
    let refusal = connector
        .connect("legacy", &config, 1, Cancellation::pending())
        .await
        .err()
        .unwrap();
    assert!(refusal.to_string().contains("allow_insecure_http"));
    assert!(fixture.server.operations().is_empty());

    for (url, opt_in) in [(remote, true), (fixture.url.clone(), false)] {
        Store::new(temp.path(), &url)
            .save(saved.clone())
            .await
            .unwrap();
        for mode in [
            HttpMcpTransport::Sse,
            HttpMcpTransport::Auto,
            HttpMcpTransport::StreamableHttp,
        ] {
            let mut config = server_config(url.clone(), mode);
            config.http.as_mut().unwrap().allow_insecure_http = opt_in;
            assert!(connector.authorization_change(&config).await.is_none());
            let (tx, _) = oneshot::channel();
            let error = connector
                .authorize("legacy", &config, 1, Cancellation::pending(), tx)
                .await
                .err()
                .unwrap();
            assert!(error.to_string().contains("requires HTTPS"));
            let error = tokio::time::timeout(
                WAIT,
                connector.connect("legacy", &config, 1, Cancellation::pending()),
            )
            .await
            .unwrap()
            .err()
            .unwrap();
            if mode != HttpMcpTransport::StreamableHttp {
                assert!(error.to_string().contains("requires HTTPS"));
            }
        }
    }
    assert_eq!(
        fixture.server.operations(),
        ["GET /sse", "POST /sse", "GET /sse", "POST /sse"].repeat(2)
    );
    assert!(
        fixture
            .server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.authorization.is_none())
    );
}

#[tokio::test]
async fn unauthorized_plain_http_stays_degraded() {
    let fixture = Fixture::start(Behavior {
        get_status: StatusCode::UNAUTHORIZED,
        ..Behavior::default()
    })
    .await;
    let temp = tempfile::tempdir().unwrap();
    let mut desired = Config::default();
    desired.mcp.servers.insert(
        "legacy".into(),
        server_config(fixture.url.clone(), HttpMcpTransport::Sse),
    );
    let hub = ConfigHub::start(MemoryLoader::new(desired)).await.unwrap();
    let registry = Registry::new();
    let reconciler = Reconciler::start(
        hub.handle(),
        registry,
        Arc::new(HttpConnector::new(temp.path().into()).unwrap()),
    )
    .await;
    reconciler.settle().await;
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Degraded { .. }
    ));
    reconciler.close().await;
    hub.close().await;
}
