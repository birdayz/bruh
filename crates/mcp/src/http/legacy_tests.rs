use super::*;
use crate::{ApplyState, Reconciler};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
};
use bruh_config::{Config, ConfigHub, MemoryLoader};
use bruh_core::Registry;
use futures_util::{StreamExt, stream};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::{
        common::client_side_sse::BoxedSseResponse,
        streamable_http_client::{
            AuthRequiredError, StreamableHttpError as Error, StreamableHttpPostResponse as Post,
        },
    },
};
use serde_json::json;
use sse_stream::Sse;
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    io,
    path::Path,
    sync::Mutex as SyncMutex,
};
use tokio::{net::TcpListener, sync::mpsc};

const WAIT: Duration = Duration::from_secs(5);
const LOOPBACK: &str = "http://localhost:3080/sse";
const CHALLENGE: &str = r#"Bearer resource_metadata="https://never-contact.test/metadata""#;
type Sender = mpsc::UnboundedSender<Sse>;

struct Behavior {
    post_status: StatusCode,
    get_status: StatusCode,
    get_hangs: bool,
    call_ack_hangs: bool,
    endpoint: Option<String>,
}

impl Default for Behavior {
    fn default() -> Self {
        Self {
            post_status: StatusCode::METHOD_NOT_ALLOWED,
            get_status: StatusCode::OK,
            get_hangs: false,
            call_ack_hangs: false,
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
    fn record(&self, operation: &str, headers: &HeaderMap, token: Option<String>) {
        let header = |key| {
            headers
                .get(key)
                .map(|value| value.to_str().unwrap().to_string())
        };
        self.requests.lock().unwrap().push(Request {
            operation: operation.into(),
            authorization: header("authorization").or(token),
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

    fn events(&self) -> impl futures_util::Stream<Item = Sse> + use<> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut sessions = self.sessions.lock().unwrap();
        let endpoint = self
            .behavior
            .endpoint
            .clone()
            .unwrap_or_else(|| format!("messages?sessionId={}", sessions.len()));
        sender
            .send(Sse::default().event("endpoint").data(endpoint))
            .unwrap();
        sessions.push(Some(sender));
        stream::unfold(receiver, |mut receiver| async {
            receiver.recv().await.map(|frame| (frame, receiver))
        })
    }

    fn message(&self, query: &str, headers: &HeaderMap, token: Option<String>, body: Value) {
        let session: usize = query.strip_prefix("sessionId=").unwrap().parse().unwrap();
        let method = body["method"].as_str().unwrap();
        self.record(&format!("{session}:{method}"), headers, token);
        let result = match method {
            "initialize" => json!({
                "protocolVersion":"2024-11-05",
                "capabilities":{"tools":{"listChanged":true}},
                "serverInfo":{"name":"legacy-fixture", "version":"1"},
            }),
            "notifications/initialized" | "notifications/cancelled" => return,
            "tools/list" => {
                json!({"tools":[{"name":format!("ping{session}"),"inputSchema":{"type":"object"}}]})
            }
            "tools/call" if body["params"]["arguments"]["wait"] == true => return,
            "tools/call" => json!({"content":[{"type":"text","text":format!("pong{session}")}]}),
            _ => panic!("unexpected method {method}"),
        };
        if let Some(sender) = self.sessions.lock().unwrap()[session].as_ref() {
            let reply = json!({"jsonrpc":"2.0", "id":body["id"], "result":result});
            let _ = sender.send(Sse::default().event("message").data(reply.to_string()));
        }
    }
}

#[derive(Clone)]
struct Recorded {
    server: Arc<Server>,
}

impl Recorded {
    fn new(behavior: Behavior) -> Self {
        Self {
            server: Arc::new(Server {
                behavior,
                ..Server::default()
            }),
        }
    }

    fn connector(&self, auth_directory: &Path) -> HttpConnector<Self> {
        HttpConnector {
            client: self.clone(),
            oauth: Arc::new(UnusedOAuth),
            auth_directory: auth_directory.into(),
            diagnostics: None,
            elicitation: None,
        }
    }
}

impl Wire for Recorded {}
impl StreamableHttpClient for Recorded {
    type Error = io::Error;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<Post, Error<Self::Error>> {
        let uri = url::Url::parse(&uri).unwrap();
        let headers = headers.into_iter().collect();
        let body = serde_json::to_value(message).unwrap();
        assert!(session.is_none());
        match uri.path() {
            "/sse" => {
                assert_eq!(body["method"], "initialize");
                self.server.record("POST /sse", &headers, token);
                Err(rejection(
                    self.server.behavior.post_status,
                    "recorded initialize rejection",
                ))
            }
            "/messages" => {
                let is_call = body["method"] == "tools/call";
                self.server
                    .message(uri.query().unwrap(), &headers, token, body);
                if is_call && self.server.behavior.call_ack_hangs {
                    return std::future::pending().await;
                }
                Ok(Post::Accepted)
            }
            _ => panic!("unexpected path: {uri}"),
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session: Option<Arc<str>>,
        last: Option<String>,
        token: Option<String>,
        headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxedSseResponse, Error<Self::Error>> {
        assert_eq!(url::Url::parse(&uri).unwrap().path(), "/sse");
        assert!(session.is_none() && last.is_none());
        self.server
            .record("GET /sse", &headers.into_iter().collect(), token);
        if self.server.behavior.get_hangs {
            return std::future::pending().await;
        }
        let status = self.server.behavior.get_status;
        if status != StatusCode::OK {
            return Err(rejection(status, "recorded SSE rejection"));
        }
        Ok(self.server.events().map(Ok).boxed())
    }

    async fn delete_session(
        &self,
        _: Arc<str>,
        _: Arc<str>,
        _: Option<String>,
        _: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Error<Self::Error>> {
        panic!("legacy SSE does not have a DELETE operation");
    }
}

fn rejection(status: StatusCode, detail: &str) -> Error<io::Error> {
    if status == StatusCode::UNAUTHORIZED {
        return Error::AuthRequired(AuthRequiredError::new(CHALLENGE.into()));
    }
    Error::UnexpectedServerResponse(format!("HTTP {status}: {detail}").into())
}

#[tokio::test]
async fn sse_discovers_calls_refreshes_and_reconnects_after_stream_closure_without_replay() {
    let fixture = Recorded::new(Behavior::default());
    let temp = tempfile::tempdir().unwrap();
    verify_lifecycle(
        fixture.server.clone(),
        LOOPBACK.into(),
        fixture.connector(temp.path()),
    )
    .await;
}

#[tokio::test]
#[ignore = "explicit wire check: uses an in-process server on loopback TCP"]
async fn loopback_sse_accepts_empty_200_and_reconnects() {
    let server = Arc::new(Server::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/sse",
            get(
                |State(server): State<Arc<Server>>, headers: HeaderMap| async move {
                    server.record("GET /sse", &headers, None);
                    let comment = stream::once(async {
                        Ok::<_, Infallible>(Bytes::from_static(b": keep-alive\r\n\r\n"))
                    });
                    let events = server
                        .events()
                        .map(|frame| Ok::<Bytes, Infallible>(frame.into()));
                    (
                        [("content-type", "text/event-stream; charset=utf-8")],
                        Body::from_stream(comment.chain(events)),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/messages",
            post(
                |State(server): State<Arc<Server>>,
                 uri: Uri,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let initialize = body["method"] == "initialize";
                    server.message(uri.query().unwrap(), &headers, None, body);
                    // Legacy acknowledgments need no Content-Type or JSON-RPC body.
                    if initialize {
                        StatusCode::OK
                    } else {
                        StatusCode::ACCEPTED
                    }
                },
            ),
        )
        .with_state(server.clone());
    let fixture = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let temp = tempfile::tempdir().unwrap();
    let connector = HttpConnector::new(temp.path().into()).unwrap();
    verify_lifecycle(server, format!("http://{addr}/sse"), connector).await;
    fixture.abort();
    let _ = fixture.await;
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

async fn verify_lifecycle<C: Wire>(server: Arc<Server>, url: String, connector: HttpConnector<C>) {
    let mut desired = Config::default();
    let mut config = server_config(url, HttpMcpTransport::Sse);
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
    let reconciler = Reconciler::start(hub.handle(), registry.clone(), Arc::new(connector)).await;
    tokio::time::timeout(WAIT, reconciler.settle())
        .await
        .unwrap();
    assert_eq!(registry.names(), ["legacy.ping0"]);
    assert_eq!(
        server.operations(),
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
        server
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.marker.as_deref() == Some("both requests"))
    );

    server
        .session(0)
        .send(
            Sse::default().data(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#),
        )
        .unwrap();
    until(|| {
        server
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
        server
            .operations()
            .iter()
            .filter(|op| *op == "0:tools/call")
            .count()
            == 2
    })
    .await;
    server.sessions.lock().unwrap()[0].take();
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
        server
            .operations()
            .iter()
            .filter(|op| *op == "0:tools/call")
            .count(),
        2
    );
    assert!(!server.operations().contains(&"1:tools/call".to_string()));
    assert_eq!(run_tool(&registry, "legacy.ping1").await.text, "pong1");

    let active = server.session(1);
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
        (
            HttpMcpTransport::Auto,
            StatusCode::PROXY_AUTHENTICATION_REQUIRED,
            false,
        ),
        (HttpMcpTransport::Auto, StatusCode::TOO_MANY_REQUESTS, false),
        (HttpMcpTransport::Auto, StatusCode::BAD_GATEWAY, false),
        (
            HttpMcpTransport::StreamableHttp,
            StatusCode::METHOD_NOT_ALLOWED,
            false,
        ),
    ] {
        let fixture = Recorded::new(Behavior {
            post_status: status,
            ..Behavior::default()
        });
        let temp = tempfile::tempdir().unwrap();
        let connector = fixture.connector(temp.path());
        let result = tokio::time::timeout(
            WAIT,
            connector.connect(
                "legacy",
                &server_config(LOOPBACK.into(), mode),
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

#[tokio::test(start_paused = true)]
async fn sse_result_does_not_leave_an_unacknowledged_post_running() {
    let fixture = Recorded::new(Behavior {
        call_ack_hangs: true,
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let (reports, mut received) = mpsc::unbounded_channel();
    let connector = fixture
        .connector(temp.path())
        .with_diagnostics(move |report| {
            let _ = reports.send(report);
        });
    let mut connected = connector
        .connect(
            "legacy",
            &server_config(LOOPBACK.into(), HttpMcpTransport::Sse),
            1,
            Cancellation::pending(),
        )
        .await
        .unwrap();
    let mut health = connected.health.take().unwrap();
    let registry = Registry::new();
    let _source = registry.register_set(connected.tools).unwrap();
    let pinned = registry.get("legacy.ping0").unwrap();
    let stream = fixture.server.session(0);
    assert_eq!(run_tool(&registry, "legacy.ping0").await.text, "pong0");
    assert!(health.borrow().is_none());

    tokio::time::advance(LEGACY_POST_ACK).await;
    tokio::time::timeout(WAIT, health.wait_for(Option::is_some))
        .await
        .unwrap()
        .unwrap();
    assert!(stream.is_closed());
    let report = received.try_recv().unwrap();
    assert!(
        report.contains("tools/call (ping0)") && report.contains("POST acknowledgment timed out"),
        "{report}"
    );
    let ToolOut::Done(revoked) = pinned.run(json!({}), &ToolCtx { cwd: "/tmp".into() }).await
    else {
        panic!()
    };
    assert!(revoked.is_error);
    connected.connection.close().await;
}

#[tokio::test]
async fn failed_auto_fallback_reports_both_rejections() {
    let fixture = Recorded::new(Behavior {
        post_status: StatusCode::BAD_REQUEST,
        get_status: StatusCode::METHOD_NOT_ALLOWED,
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let (reports, mut received) = mpsc::unbounded_channel();
    let connector = fixture
        .connector(temp.path())
        .with_diagnostics(move |report| {
            let _ = reports.send(report);
        });
    let result = tokio::time::timeout(
        WAIT,
        connector.connect(
            "legacy",
            &server_config(LOOPBACK.into(), HttpMcpTransport::Auto),
            1,
            Cancellation::pending(),
        ),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    let first = received.try_recv().unwrap();
    let second = received.try_recv().unwrap();
    assert!(
        first.contains("legacy SSE GET") && first.contains("HTTP 405"),
        "{first}"
    );
    assert!(
        second.contains("initialize (Streamable HTTP)")
            && second.contains("HTTP 400")
            && second.contains("recorded initialize rejection"),
        "{second}"
    );
    assert!(received.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn auto_fallback_timeout_retains_probe_rejection() {
    let fixture = Recorded::new(Behavior {
        get_hangs: true,
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let (reports, mut received) = mpsc::unbounded_channel();
    let connector = fixture
        .connector(temp.path())
        .with_diagnostics(move |report| {
            let _ = reports.send(report);
        });
    let error = connector
        .connect(
            "legacy",
            &server_config(LOOPBACK.into(), HttpMcpTransport::Auto),
            1,
            Cancellation::pending(),
        )
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("timed out"));
    assert_eq!(fixture.server.operations(), ["POST /sse", "GET /sse"]);
    let report = received.try_recv().unwrap();
    assert!(
        report.contains("initialize (Streamable HTTP)")
            && report.contains("recorded initialize rejection"),
        "{report}"
    );
    assert!(received.try_recv().is_err());
}

#[tokio::test]
async fn off_origin_endpoint_cannot_receive_requests_or_headers() {
    let fixture = Recorded::new(Behavior {
        endpoint: Some("http://localhost:81/messages?sessionId=0".into()),
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let connector = fixture.connector(temp.path());
    let mut config = server_config(LOOPBACK.into(), HttpMcpTransport::Sse);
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
    let fixture = Recorded::new(Behavior {
        get_status: StatusCode::UNAUTHORIZED,
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let saved = oauth::tests::authorized(temp.path(), Arc::new(oauth::tests::Recorded::default()))
        .await
        .load()
        .await
        .unwrap()
        .unwrap();
    let remote = "http://playwright-mcp.test:3080/sse";
    let connector = fixture.connector(temp.path());
    let config = server_config(remote.into(), HttpMcpTransport::Sse);
    let refusal = connector
        .connect("legacy", &config, 1, Cancellation::pending())
        .await
        .err()
        .unwrap();
    assert!(refusal.to_string().contains("allow_insecure_http"));
    assert!(fixture.server.operations().is_empty());

    for (url, opt_in) in [(remote, true), (LOOPBACK, false)] {
        Store::new(temp.path(), url)
            .save(saved.clone())
            .await
            .unwrap();
        for mode in [
            HttpMcpTransport::Sse,
            HttpMcpTransport::Auto,
            HttpMcpTransport::StreamableHttp,
        ] {
            let mut config = server_config(url.into(), mode);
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
    let fixture = Recorded::new(Behavior {
        get_status: StatusCode::UNAUTHORIZED,
        ..Behavior::default()
    });
    let temp = tempfile::tempdir().unwrap();
    let mut desired = Config::default();
    desired.mcp.servers.insert(
        "legacy".into(),
        server_config(LOOPBACK.into(), HttpMcpTransport::Sse),
    );
    let hub = ConfigHub::start(MemoryLoader::new(desired)).await.unwrap();
    let registry = Registry::new();
    let reconciler = Reconciler::start(
        hub.handle(),
        registry,
        Arc::new(fixture.connector(temp.path())),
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
