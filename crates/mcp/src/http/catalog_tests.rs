//! Fake HTTP transport with independently driven GET and subscription POST SSE streams.
use super::*;
use crate::{ApplyState, Reconciler};
use bruh_config::{CatalogTtl, Config, ConfigHub, DEFAULT_MCP_CATALOG_TTL, MemoryLoader};
use bruh_core::Registry;
use futures_util::{StreamExt, stream::BoxStream};
use http::{HeaderName, HeaderValue};
use rmcp::{
    model::ClientJsonRpcMessage,
    transport::streamable_http_client::{
        StreamableHttpError as Error, StreamableHttpPostResponse as Post,
    },
};
use serde_json::json;
use sse_stream::{Error as SseError, Sse};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::atomic::AtomicUsize,
};
use tokio::sync::{Notify, Semaphore, mpsc};

#[derive(Default)]
struct Activity {
    active: AtomicUsize,
    maximum: AtomicUsize,
    cancelled: AtomicUsize,
    dropped: Notify,
}

struct RequestGuard {
    activity: Arc<Activity>,
    finished: bool,
}

impl RequestGuard {
    fn new(activity: Arc<Activity>) -> Self {
        let active = activity.active.fetch_add(1, Ordering::SeqCst) + 1;
        activity.maximum.fetch_max(active, Ordering::SeqCst);
        Self {
            activity,
            finished: false,
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.activity.active.fetch_sub(1, Ordering::SeqCst);
        if !self.finished {
            self.activity.cancelled.fetch_add(1, Ordering::SeqCst);
            self.activity.dropped.notify_one();
        }
    }
}

#[derive(Clone)]
struct Live {
    phase: Arc<AtomicUsize>,
    posts: Arc<std::sync::Mutex<Vec<Value>>>,
    events: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Sse>>>>,
    gets: Arc<AtomicUsize>,
    deleted: Arc<AtomicUsize>,
    page_started: Arc<Notify>,
    page_gate: Arc<Semaphore>,
    sse: bool,
    modern: bool,
    list_changed: Option<bool>,
    subscription_id: Arc<std::sync::Mutex<Option<Value>>>,
    acknowledgment_started: Arc<Notify>,
    acknowledgment_gate: Arc<Semaphore>,
    reject_subscription: bool,
    listen_error: Option<&'static str>,
    subscription_activity: Arc<Activity>,
    diagnostics: Option<Sink>,
    first_page_blocked: Arc<AtomicBool>,
    first_page_started: Arc<Notify>,
    first_page_gate: Arc<Semaphore>,
    activity: Arc<Activity>,
    barrier_seen: Arc<Notify>,
    hold_retries: bool,
    retry_started: Arc<Notify>,
    call_blocked: Arc<AtomicBool>,
    call_started: Arc<Notify>,
    call_gate: Arc<Semaphore>,
}

impl Live {
    fn new(sse: bool) -> (Self, mpsc::UnboundedSender<Sse>) {
        let (send, receive) = mpsc::unbounded_channel();
        (
            Self {
                phase: Arc::new(AtomicUsize::new(0)),
                posts: Arc::default(),
                events: Arc::new(std::sync::Mutex::new(Some(receive))),
                gets: Arc::new(AtomicUsize::new(0)),
                deleted: Arc::new(AtomicUsize::new(0)),
                page_started: Arc::new(Notify::new()),
                page_gate: Arc::new(Semaphore::new(0)),
                sse,
                modern: false,
                list_changed: Some(true),
                subscription_id: Arc::default(),
                acknowledgment_started: Arc::new(Notify::new()),
                acknowledgment_gate: Arc::new(Semaphore::new(0)),
                reject_subscription: false,
                listen_error: None,
                subscription_activity: Arc::default(),
                diagnostics: None,
                first_page_blocked: Arc::new(AtomicBool::new(false)),
                first_page_started: Arc::new(Notify::new()),
                first_page_gate: Arc::new(Semaphore::new(0)),
                activity: Arc::default(),
                barrier_seen: Arc::new(Notify::new()),
                hold_retries: false,
                retry_started: Arc::new(Notify::new()),
                call_blocked: Arc::new(AtomicBool::new(false)),
                call_started: Arc::new(Notify::new()),
                call_gate: Arc::new(Semaphore::new(0)),
            },
            send,
        )
    }

    fn count(&self, method: &str) -> usize {
        self.posts
            .lock()
            .unwrap()
            .iter()
            .filter(|post| post["method"] == method)
            .count()
    }

    async fn barrier(&self, events: &mpsc::UnboundedSender<Sse>) {
        events
            .send(Sse {
                data: Some(
                    json!({"jsonrpc":"2.0", "id":"burst-barrier", "method":"ping"}).to_string(),
                ),
                event: Some("message".into()),
                ..Default::default()
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.barrier_seen.notified())
            .await
            .unwrap();
    }

    fn change(&self, events: &mpsc::UnboundedSender<Sse>, phase: usize) {
        self.phase.store(phase, Ordering::SeqCst);
        let mut notification =
            json!({"jsonrpc":"2.0", "method":"notifications/tools/list_changed"});
        if self.modern {
            let id = self
                .subscription_id
                .lock()
                .unwrap()
                .clone()
                .expect("server must not notify before the client subscribes");
            notification["params"] = json!({"_meta":{"io.modelcontextprotocol/subscriptionId":id}});
        }
        events
            .send(Sse {
                data: Some(notification.to_string()),
                event: Some("message".into()),
                ..Default::default()
            })
            .unwrap();
    }
}

impl super::Wire for Live {}
impl StreamableHttpClient for Live {
    type Error = io::Error;

    async fn post_message(
        &self,
        _uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session: Option<Arc<str>>,
        _token: Option<String>,
        _headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<Post, Error<io::Error>> {
        let message = serde_json::to_value(message).unwrap();
        self.posts.lock().unwrap().push(message.clone());
        if message["id"] == "burst-barrier" && message.get("result").is_some() {
            self.barrier_seen.notify_one();
            return Ok(Post::Accepted);
        }
        let method = message["method"].as_str().unwrap();
        let mut request_guard =
            (method == "tools/list").then(|| RequestGuard::new(self.activity.clone()));
        if self.modern {
            assert!(session.is_none(), "modern HTTP must not use a session");
        } else if method != "initialize" {
            assert_eq!(session.as_deref(), Some("live-session"));
        }
        if method == "subscriptions/listen" {
            assert!(self.modern, "legacy servers must not be subscribed");
            assert_eq!(
                self.list_changed,
                Some(true),
                "a peer without listChanged must not receive subscriptions/listen"
            );
            assert_eq!(
                message["params"]["notifications"],
                json!({"toolsListChanged":true})
            );
            assert_eq!(
                self.count("tools/list"),
                0,
                "subscribe before discovering the initial catalog"
            );
            match self.listen_error {
                Some("rpc") => return Ok(Post::Json(serde_json::from_value(json!({"jsonrpc":"2.0", "id":message["id"], "error":{"code":-32603, "message":"fixture listen rejected"}})).unwrap(), None)),
                Some("transport") => return Err(Error::UnexpectedServerResponse("fixture listen transport failed".into())),
                Some(status @ ("401" | "403")) => return Err(Error::UnexpectedServerResponse(format!("HTTP {status} {}: {}SUBSCRIPTION_AUTH_SECRET_SENTINEL", if status == "401" { "Unauthorized" } else { "Forbidden" }, "SUBSCRIPTION_PRIVATE_BODY".repeat(2_000)).into())),
                Some("oauth") => return Err(Error::Auth(rmcp::transport::auth::AuthError::TokenExchangeFailed(format!("{}SUBSCRIPTION_AUTH_SECRET_SENTINEL", "SUBSCRIPTION_PRIVATE_BODY".repeat(2_000))))),
                None => {},
                Some(other) => panic!("unknown listen failure: {other}"),
            }
            *self.subscription_id.lock().unwrap() = Some(message["id"].clone());
            let accepted = if self.reject_subscription {
                json!({})
            } else {
                json!({"toolsListChanged":true})
            };
            let acknowledgment = Sse {
                data: Some(json!({"jsonrpc":"2.0", "method":"notifications/subscriptions/acknowledged", "params":{"notifications":accepted, "_meta":{"io.modelcontextprotocol/subscriptionId":message["id"]}}}).to_string()),
                event: Some("message".into()),
                ..Default::default()
            };
            let receive = self
                .events
                .lock()
                .unwrap()
                .take()
                .expect("subscription reconnected");
            let stream_guard = RequestGuard::new(self.subscription_activity.clone());
            let events = futures_util::stream::unfold(
                (receive, stream_guard),
                |(mut receive, guard)| async move {
                    receive
                        .recv()
                        .await
                        .map(|event| (Ok(event), (receive, guard)))
                },
            );
            let started = self.acknowledgment_started.clone();
            let gate = self.acknowledgment_gate.clone();
            return Ok(Post::Sse(
                Box::pin(
                    futures_util::stream::once(async move {
                        started.notify_one();
                        gate.acquire().await.unwrap().forget();
                        Ok(acknowledgment)
                    })
                    .chain(events),
                ),
                None,
            ));
        }
        let auth = json!({"name":"authenticate", "inputSchema":{"type":"object"}});
        let mut result = match method {
            "initialize" => {
                if self.hold_retries && self.count("initialize") > 1 {
                    self.retry_started.notify_one();
                    return std::future::pending().await;
                }
                // Keep the connector's existing Initialize lifecycle while
                // negotiating the newer notification semantics.
                let version = if self.modern {
                    "2026-07-28"
                } else {
                    "2025-06-18"
                };
                let tools = self
                    .list_changed
                    .map_or_else(|| json!({}), |changed| json!({"listChanged":changed}));
                json!({"protocolVersion":version, "capabilities":{"tools":tools}, "serverInfo":{"name":"live", "version":"1"}})
            }
            "notifications/initialized" | "notifications/cancelled" => return Ok(Post::Accepted),
            "tools/list" => {
                if self.modern && self.list_changed == Some(true) {
                    assert!(
                        self.subscription_id.lock().unwrap().is_some(),
                        "initial discovery preceded subscription acknowledgment"
                    );
                }
                let phase = self.phase.load(Ordering::SeqCst);
                if phase == 6 {
                    if let Some(guard) = request_guard.as_mut() {
                        guard.finished = true;
                    }
                    let error = json!({"jsonrpc":"2.0", "id":message["id"], "error":{"code":-32603, "message":"fixture list failed"}});
                    return Ok(Post::Json(serde_json::from_value(error).unwrap(), None));
                }
                if phase == 1
                    && message["params"]["cursor"].is_null()
                    && self.first_page_blocked.load(Ordering::SeqCst)
                {
                    self.first_page_started.notify_one();
                    self.first_page_gate.acquire().await.unwrap().forget();
                }
                if message["params"]["cursor"] == "more" {
                    self.page_started.notify_one();
                    self.page_gate.acquire().await.unwrap().forget();
                    if phase == 3 {
                        // The first page looked valid, but the complete list
                        // is invalid: this cursor has already been visited.
                        json!({"tools":[], "nextCursor":"more"})
                    } else {
                        json!({"tools":[{"name":"query", "inputSchema":{"type":"object", "properties":{"question":{"type":"string"}}, "required":["question"]}, "outputSchema":{"type":"object", "properties":{"answer":{"type":"string"}}, "required":["answer"]}}]})
                    }
                } else if phase == 5 {
                    json!({"tools":[]})
                } else if phase == 4 {
                    json!({"tools":[auth, {"name":"query", "inputSchema":{"type":"object", "properties":{"location":{"type":"integer"}}, "required":["location"]}, "outputSchema":{"type":"object", "properties":{"revision":{"type":"integer"}}, "required":["revision"]}}]})
                } else if phase == 1 || phase == 3 {
                    json!({"tools":[auth], "nextCursor":"more"})
                } else if phase == 7 {
                    json!({"tools":[auth], "ttlMs":1})
                } else {
                    json!({"tools":[auth]})
                }
            }
            "tools/call" => {
                assert_eq!(message["params"]["name"], "query");
                if self.call_blocked.load(Ordering::SeqCst) {
                    self.call_started.notify_one();
                    self.call_gate.acquire().await.unwrap().forget();
                }
                if message["params"]["arguments"] == json!({"location":7}) {
                    json!({"content":[{"type":"text", "text":"fallback v2"}], "structuredContent":{"revision":7}})
                } else {
                    assert_eq!(message["params"]["arguments"], json!({"question":"today"}));
                    json!({"content":[{"type":"text", "text":"fallback text"}], "structuredContent":{"answer":"live HTTP result"}})
                }
            }
            _ => panic!("unexpected method: {message}"),
        };
        if let Some(guard) = request_guard.as_mut() {
            guard.finished = true;
        }
        if self.modern {
            result["resultType"] = json!("complete");
        }
        let response = json!({"jsonrpc":"2.0", "id":message["id"], "result":result});
        let session = (method == "initialize" && !self.modern).then(|| "live-session".into());
        if self.sse {
            Ok(Post::Sse(
                Box::pin(futures_util::stream::iter([Ok(Sse {
                    data: Some(response.to_string()),
                    event: Some("message".into()),
                    ..Default::default()
                })])),
                session,
            ))
        } else {
            Ok(Post::Json(
                serde_json::from_value(response).unwrap(),
                session,
            ))
        }
    }

    async fn get_stream(
        &self,
        _uri: Arc<str>,
        session: Option<Arc<str>>,
        _last: Option<String>,
        _auth: Option<String>,
        _headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, SseError>>, Error<io::Error>> {
        assert!(
            !self.modern,
            "modern notifications use the subscriptions/listen response stream, not GET"
        );
        assert_eq!(session.as_deref(), Some("live-session"));
        self.gets.fetch_add(1, Ordering::SeqCst);
        let receive = self
            .events
            .lock()
            .unwrap()
            .take()
            .expect("GET stream reconnected");
        Ok(Box::pin(futures_util::stream::unfold(
            receive,
            |mut receive| async move { receive.recv().await.map(|event| (Ok(event), receive)) },
        )))
    }

    async fn delete_session(
        &self,
        _uri: Arc<str>,
        session: Arc<str>,
        _auth: Option<String>,
        _headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), Error<io::Error>> {
        assert_eq!(&*session, "live-session");
        self.deleted.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// The one `live` HTTP server, with a section-wide and per-server catalog TTL.
fn configured(global: CatalogTtl, server: Option<CatalogTtl>) -> Config {
    let mut desired = Config {
        version: 1,
        ..Config::default()
    };
    desired.mcp.catalog_ttl_seconds = global;
    desired.mcp.servers.insert(
        "live".into(),
        McpServer {
            enabled: true,
            catalog_ttl_seconds: server,
            stdio: None,
            http: Some(HttpMcpServer {
                url: "https://catalog.invalid/mcp".into(),
                headers: BTreeMap::new(),
                transport: bruh_config::HttpMcpTransport::Auto,
                allow_insecure_http: false,
            }),
        },
    );
    desired
}

async fn start_fixture(
    client: Live,
    path: &std::path::Path,
) -> (
    Arc<MemoryLoader<Config>>,
    ConfigHub<Config>,
    Registry,
    Reconciler,
) {
    let loader = MemoryLoader::new(configured(DEFAULT_MCP_CATALOG_TTL, None));
    let hub = ConfigHub::start(loader.clone()).await.unwrap();
    let registry = Registry::new();
    let diagnostics = client.diagnostics.clone();
    let connector = HttpConnector {
        client,
        oauth: Arc::new(oauth::tests::Recorded::default()),
        auth_directory: path.into(),
        diagnostics,
        elicitation: None,
    };
    let reconciler = Reconciler::start(hub.handle(), registry.clone(), Arc::new(connector)).await;
    (loader, hub, registry, reconciler)
}

async fn fixture(
    client: Live,
    path: &std::path::Path,
) -> (
    Arc<MemoryLoader<Config>>,
    ConfigHub<Config>,
    Registry,
    Reconciler,
) {
    let (loader, hub, registry, reconciler) = start_fixture(client, path).await;
    tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
        .await
        .unwrap();
    assert_eq!(registry.names(), ["live.authenticate"]);
    (loader, hub, registry, reconciler)
}

async fn ready(reconciler: &Reconciler, count: usize) {
    let mut runtime = reconciler.runtime().subscribe();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                runtime.borrow().servers[0].state,
                ApplyState::Ready { tools, authenticated: false, .. } if tools == count
            ) {
                return;
            }
            runtime.changed().await.unwrap();
        }
    })
    .await
    .expect("catalog was not published");
}

#[tokio::test]
async fn idle_get_notifications_publish_complete_http_catalogs_and_retractions() {
    for sse in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (client, events) = Live::new(sse);
        let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;

        client.change(&events, 1);
        tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
            .await
            .unwrap();
        assert_eq!(
            registry.names(),
            ["live.authenticate"],
            "a partial page was published"
        );
        assert_eq!(
            client.count("tools/call"),
            0,
            "refresh required a tool call"
        );
        client.page_gate.add_permits(1);
        ready(&reconciler, 2).await;
        assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
        let query = registry.get("live.query").unwrap();
        assert_eq!(
            query.output_schema(),
            Some(
                json!({"type":"object", "properties":{"answer":{"type":"string"}}, "required":["answer"]})
            )
        );
        let ToolOut::Done(done) = query
            .run(
                json!({"question":"today"}),
                &ToolCtx {
                    cwd: temp.path().into(),
                },
            )
            .await
        else {
            panic!("HTTP tool deferred")
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(
            serde_json::from_str::<Value>(&done.text).unwrap(),
            json!({"answer":"live HTTP result"})
        );

        client.change(&events, 2);
        ready(&reconciler, 1).await;
        assert_eq!(registry.names(), ["live.authenticate"]);
        assert!(registry.get("live.query").is_none());
        assert_eq!(client.count("initialize"), 1);
        assert_eq!(client.count("tools/list"), 4);
        assert_eq!(client.count("tools/call"), 1);
        assert_eq!(client.gets.load(Ordering::SeqCst), 1);
        assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
        assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
        reconciler.close().await;
        assert_eq!(client.deleted.load(Ordering::SeqCst), 1);
        hub.close().await;
    }
}

#[tokio::test]
async fn http_calls_and_catalog_discovery_progress_independently() {
    let temp = tempfile::tempdir().unwrap();
    let (client, events) = Live::new(false);
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    client.page_gate.add_permits(1);
    ready(&reconciler, 2).await;

    // A suspended tools/call must not serialize the notification worker or its
    // tools/list request. Require the retraction before releasing that call.
    client.call_blocked.store(true, Ordering::SeqCst);
    let query = registry.get("live.query").unwrap();
    let ctx = ToolCtx {
        cwd: temp.path().into(),
    };
    let call = tokio::spawn(async move { query.run(json!({"question":"today"}), &ctx).await });
    tokio::time::timeout(Duration::from_secs(5), client.call_started.notified())
        .await
        .unwrap();
    client.change(&events, 2);
    ready(&reconciler, 1).await;
    assert_eq!(registry.names(), ["live.authenticate"]);
    assert!(
        !call.is_finished(),
        "fixture call was not held during refresh"
    );
    assert_eq!(client.call_gate.available_permits(), 0);
    client.call_gate.add_permits(1);
    let ToolOut::Done(done) = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("HTTP call deferred")
    };
    assert!(!done.is_error, "{}", done.text);

    // Restore query, then hold a new discovery while its unrelated call is
    // answered. The SDK reader must still deliver that response immediately.
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    client.page_gate.add_permits(1);
    ready(&reconciler, 2).await;
    client.call_blocked.store(false, Ordering::SeqCst);
    set_ttl(&loader, &hub, CatalogTtl::Seconds(0), None).await;
    let snapshot = reconciler.runtime().current();
    let revision = registry.snapshot().revision();
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    let query = registry.get("live.query").unwrap();
    let ToolOut::Done(done) = tokio::time::timeout(
        Duration::from_secs(5),
        query.run(
            json!({"question":"today"}),
            &ToolCtx {
                cwd: temp.path().into(),
            },
        ),
    )
    .await
    .expect("gated discovery blocked an unrelated call") else {
        panic!("HTTP call deferred")
    };
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(
        client.activity.active.load(Ordering::SeqCst),
        1,
        "discovery was not held during the call"
    );
    assert_eq!(client.page_gate.available_permits(), 0);
    // The identical pass emits no READY event. A TTL waiter settles after
    // acknowledgment, whether it joins this pass or asks for the next one.
    client.page_gate.add_permits(2);
    assert!(registry.refresh().await.is_empty());
    assert_eq!(registry.snapshot().revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &reconciler.runtime().current()));
    assert_eq!(client.count("tools/call"), 2);
    assert_eq!(client.count("initialize"), 1);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn modern_negotiated_peer_subscribes_before_listing_and_uses_tagged_post_sse_notifications() {
    // Low-level conditional-branch coverage, not modern protocol lifecycle
    // interoperability: production still uses the legacy Initialize handshake.
    for sse in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (mut client, events) = Live::new(sse);
        client.modern = true;
        let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
        tokio::time::timeout(
            Duration::from_secs(5),
            client.acknowledgment_started.notified(),
        )
        .await
        .unwrap();
        assert_eq!(
            client.count("tools/list"),
            0,
            "initial listing did not await subscription acknowledgment"
        );
        assert!(registry.is_empty());
        client.acknowledgment_gate.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
            .await
            .unwrap();
        assert_eq!(registry.names(), ["live.authenticate"]);
        assert_eq!(client.count("subscriptions/listen"), 1);
        assert_eq!(client.count("server/discover"), 0);
        assert_eq!(client.count("initialize"), 1);
        assert_eq!(client.gets.load(Ordering::SeqCst), 0);

        client.change(&events, 1);
        tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
            .await
            .unwrap();
        assert_eq!(registry.names(), ["live.authenticate"]);
        client.page_gate.add_permits(1);
        ready(&reconciler, 2).await;
        let query = registry.get("live.query").unwrap();
        assert!(query.output_schema().is_some());
        let ToolOut::Done(done) = query
            .run(
                json!({"question":"today"}),
                &ToolCtx {
                    cwd: temp.path().into(),
                },
            )
            .await
        else {
            panic!("HTTP tool deferred")
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(
            serde_json::from_str::<Value>(&done.text).unwrap(),
            json!({"answer":"live HTTP result"})
        );

        client.change(&events, 2);
        ready(&reconciler, 1).await;
        assert_eq!(registry.names(), ["live.authenticate"]);
        assert_eq!(client.count("initialize"), 1);
        assert_eq!(client.count("subscriptions/listen"), 1);
        assert_eq!(client.count("tools/list"), 4);
        assert_eq!(client.count("tools/call"), 1);
        assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
        reconciler.close().await;
        assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
        hub.close().await;
    }
}

#[tokio::test]
async fn modern_negotiated_peer_rejecting_tools_subscription_never_publishes_tools() {
    // Exercise the negotiated-version branch without claiming a modern
    // discovery handshake: this fixture deliberately accepts Initialize.
    let temp = tempfile::tempdir().unwrap();
    let (mut client, _events) = Live::new(false);
    client.modern = true;
    client.reject_subscription = true;
    client.acknowledgment_gate.add_permits(1);
    let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
    tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
        .await
        .unwrap();
    assert!(registry.is_empty());
    assert_eq!(client.count("tools/list"), 0);
    assert_eq!(client.count("subscriptions/listen"), 1);
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Degraded { .. }
    ));
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn subscription_authorization_failures_emit_one_redacted_diagnostic_without_spilling_secrets()
{
    let spill_paths = || {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("bruh-mcp-diagnostic-")
            })
            .map(|entry| entry.path())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let before = spill_paths();
    for (failure, expected) in [
        (
            "401",
            "HTTP 401 Unauthorized; authorization response body withheld",
        ),
        (
            "403",
            "HTTP 403 Forbidden; authorization response body withheld",
        ),
        ("oauth", "OAuth code exchange failed; authenticate again"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let (mut client, _events) = Live::new(false);
        client.modern = true;
        client.listen_error = Some(failure);
        client.hold_retries = true;
        let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = reports.clone();
        client.diagnostics = Some(Arc::new(move |report| {
            captured.lock().unwrap().push(report)
        }));
        let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
        tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
            .await
            .unwrap();
        let runtime = reconciler.runtime().current();
        assert_eq!(
            runtime.servers[0].state,
            ApplyState::Degraded {
                summary: "MCP tools subscription failed".into()
            }
        );
        assert!(!format!("{runtime:?}").contains("SUBSCRIPTION_AUTH_SECRET_SENTINEL"));
        assert!(registry.is_empty());
        assert_eq!(client.count("subscriptions/listen"), 1);
        assert_eq!(client.count("tools/list"), 0);
        tokio::time::timeout(Duration::from_secs(5), reconciler.close())
            .await
            .unwrap();
        let reports = reports.lock().unwrap().clone();
        assert_eq!(
            reports,
            [format!("MCP live · subscriptions/listen\n{expected}")],
            "{failure}: raw authorization error was repeated or leaked"
        );
        assert!(!reports[0].contains("SUBSCRIPTION_PRIVATE_BODY"));
        assert!(!reports[0].contains("SUBSCRIPTION_AUTH_SECRET_SENTINEL"));
        assert!(
            !reports[0].contains("full output saved"),
            "authorization evidence must never be spilled"
        );
        hub.close().await;
    }
    // The fake secret exceeds the spill threshold and ends in a sentinel that
    // a truncated UI report could conceal. Check any newly-created diagnostic
    // files too, without mutating the process-wide temp directory setting.
    for path in spill_paths().difference(&before) {
        match std::fs::read_to_string(path) {
            Ok(body) => {
                assert!(
                    !body.contains("SUBSCRIPTION_AUTH_SECRET_SENTINEL"),
                    "authorization secret spilled to {}",
                    path.display()
                );
                assert!(
                    !body.contains("SUBSCRIPTION_PRIVATE_BODY"),
                    "authorization body spilled to {}",
                    path.display()
                );
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => panic!(
                "could not inspect diagnostic spill {}: {error}",
                path.display()
            ),
        }
    }
}

#[tokio::test]
async fn modern_peers_without_list_change_capability_discover_without_subscribing() {
    // Conditional negotiated-peer coverage; the production Initialize lifecycle
    // remains unchanged, as in the other synthetic modern fixtures.
    for capability in [None, Some(false)] {
        let temp = tempfile::tempdir().unwrap();
        let (mut client, _events) = Live::new(false);
        client.modern = true;
        client.list_changed = capability;
        let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
        assert_eq!(registry.names(), ["live.authenticate"]);
        assert!(matches!(
            reconciler.runtime().current().servers[0].state,
            ApplyState::Ready {
                tools: 1,
                authenticated: false,
                ..
            }
        ));
        assert_eq!(
            client.count("subscriptions/listen"),
            0,
            "unsupported capability {capability:?} triggered a subscription"
        );
        assert_eq!(client.count("tools/list"), 1);
        assert_eq!(client.count("initialize"), 1);
        assert_eq!(client.gets.load(Ordering::SeqCst), 0);
        reconciler.close().await;
        hub.close().await;
    }
}

#[tokio::test]
async fn a_successful_empty_catalog_withdraws_every_tool_and_can_restore_on_the_same_connection() {
    let temp = tempfile::tempdir().unwrap();
    let (client, events) = Live::new(false);
    let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    client.change(&events, 5);
    ready(&reconciler, 0).await;
    assert!(registry.is_empty());
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(client.deleted.load(Ordering::SeqCst), 0);

    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    assert!(
        registry.is_empty(),
        "restoring a catalog published a partial page"
    );
    client.page_gate.add_permits(1);
    ready(&reconciler, 2).await;
    assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
    let query = registry.get("live.query").unwrap();
    let ToolOut::Done(done) = query
        .run(
            json!({"question":"today"}),
            &ToolCtx {
                cwd: temp.path().into(),
            },
        )
        .await
    else {
        panic!("HTTP call deferred")
    };
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(client.count("tools/list"), 4);
    assert_eq!(client.count("tools/call"), 1);
    assert_eq!(client.gets.load(Ordering::SeqCst), 1);
    assert_eq!(client.deleted.load(Ordering::SeqCst), 0);
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    reconciler.close().await;
    assert_eq!(client.deleted.load(Ordering::SeqCst), 1);
    hub.close().await;
}

#[tokio::test]
async fn modern_subscription_rpc_and_transport_errors_fail_setup_without_listing() {
    for failure in ["rpc", "transport"] {
        let temp = tempfile::tempdir().unwrap();
        let (mut client, _events) = Live::new(false);
        client.modern = true;
        client.listen_error = Some(failure);
        client.hold_retries = true;
        let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
        tokio::time::timeout(Duration::from_secs(5), reconciler.settle())
            .await
            .unwrap();
        let runtime = reconciler.runtime().current();
        let ApplyState::Degraded { summary } = &runtime.servers[0].state else {
            panic!(
                "{failure} did not fail setup: {:?}",
                runtime.servers[0].state
            );
        };
        assert!(
            summary.contains("subscription failed"),
            "{failure}: {summary}"
        );
        assert!(registry.is_empty());
        assert_eq!(client.count("tools/list"), 0);
        assert_eq!(client.count("subscriptions/listen"), 1);
        assert_eq!(
            client.subscription_activity.active.load(Ordering::SeqCst),
            0
        );
        tokio::time::timeout(Duration::from_secs(5), reconciler.close())
            .await
            .unwrap();
        assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
        hub.close().await;
    }
}

#[tokio::test]
async fn modern_subscription_acknowledgment_must_arrive_within_the_setup_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let (mut client, _events) = Live::new(false);
    client.modern = true;
    client.hold_retries = true;
    let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        client.acknowledgment_started.notified(),
    )
    .await
    .unwrap();
    let mut statuses = reconciler.statuses();
    // Start paused time only once initialization has reached the held SSE ack,
    // so unrelated spawn_blocking work cannot cause an automatic clock jump.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(19)).await;
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Applying
    ));
    assert_eq!(client.count("tools/list"), 0);
    assert_eq!(
        client.subscription_activity.active.load(Ordering::SeqCst),
        1
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let status = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let status = statuses.recv().await.unwrap();
            assert!(
                !matches!(status.state, ApplyState::Ready { .. }),
                "setup became READY without subscription acknowledgment"
            );
            if matches!(status.state, ApplyState::Degraded { .. }) {
                break status;
            }
        }
    })
    .await
    .expect("withheld subscription acknowledgment escaped the setup deadline");
    let ApplyState::Degraded { summary } = status.state else {
        unreachable!()
    };
    assert!(summary.contains("initialization timed out"), "{summary}");
    assert!(registry.is_empty());
    assert_eq!(client.count("tools/list"), 0);
    tokio::time::timeout(
        Duration::from_secs(1),
        client.subscription_activity.dropped.notified(),
    )
    .await
    .unwrap();
    assert_eq!(
        client.subscription_activity.active.load(Ordering::SeqCst),
        0
    );
    assert_eq!(client.acknowledgment_gate.available_permits(), 0);
    tokio::time::timeout(Duration::from_secs(1), reconciler.close())
        .await
        .unwrap();
    hub.close().await;
}

#[tokio::test]
async fn subscription_failure_during_initial_listing_rejects_the_initial_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let (mut client, events) = Live::new(false);
    client.modern = true;
    client.hold_retries = true;
    client.phase.store(1, Ordering::SeqCst);
    client.first_page_blocked.store(true, Ordering::SeqCst);
    client.acknowledgment_gate.add_permits(1);
    client.page_gate.add_permits(1);
    let (reports, mut received) = mpsc::unbounded_channel();
    client.diagnostics = Some(Arc::new(move |report| {
        let _ = reports.send(report);
    }));
    let (_loader, hub, registry, reconciler) = start_fixture(client.clone(), temp.path()).await;
    tokio::time::timeout(Duration::from_secs(5), client.first_page_started.notified())
        .await
        .unwrap();
    let mut statuses = reconciler.statuses();
    assert!(registry.is_empty());
    drop(events);
    // Failure is stored before the subscription task reports to diagnostics.
    // Observe that report before releasing discovery, explicitly exercising
    // Changes::check with an already-recorded failure rather than a race.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let report = received.recv().await.unwrap();
            if report.contains("subscriptions/listen") {
                break;
            }
        }
    })
    .await
    .expect("subscription failure was not recorded during initial discovery");
    assert_eq!(
        client.subscription_activity.active.load(Ordering::SeqCst),
        0
    );
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 1);
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Applying
    ));
    client.first_page_gate.add_permits(1);
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = statuses.recv().await.unwrap();
            assert!(
                !matches!(status.state, ApplyState::Ready { .. }),
                "failed subscription allowed an initial READY catalog"
            );
            if matches!(status.state, ApplyState::Degraded { .. }) {
                break status;
            }
        }
    })
    .await
    .expect("stored subscription failure was ignored after initial discovery");
    let ApplyState::Degraded { summary } = status.state else {
        unreachable!()
    };
    assert!(
        summary.contains("subscription ended or failed"),
        "{summary}"
    );
    assert!(registry.is_empty());
    assert_eq!(client.count("tools/list"), 2);
    assert_eq!(client.count("subscriptions/listen"), 1);
    tokio::time::timeout(Duration::from_secs(5), reconciler.close())
        .await
        .unwrap();
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
    assert_eq!(
        client.subscription_activity.active.load(Ordering::SeqCst),
        0
    );
    hub.close().await;
}

#[tokio::test]
async fn modern_negotiated_peer_subscription_end_revokes_the_catalog() {
    // This tests subscription teardown under modern peer_info, independently
    // of the intentionally unchanged legacy Initialize lifecycle.
    let temp = tempfile::tempdir().unwrap();
    let (mut client, events) = Live::new(false);
    client.modern = true;
    client.acknowledgment_gate.add_permits(1);
    let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    let mut statuses = reconciler.statuses();
    drop(events);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                statuses.recv().await.unwrap().state,
                ApplyState::Degraded { .. }
            ) {
                break;
            }
        }
    })
    .await
    .expect("subscription stream ended without degrading the connection");
    assert!(registry.is_empty());
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(client.count("subscriptions/listen"), 1);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn invalid_refresh_never_publishes_a_partial_catalog_and_degrades_the_generation() {
    let temp = tempfile::tempdir().unwrap();
    let (client, events) = Live::new(false);
    let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    // First obtain a two-tool catalog, so publishing the next refresh's first
    // page would be observable as an incorrect early retraction.
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    client.page_gate.add_permits(1);
    ready(&reconciler, 2).await;

    let mut statuses = reconciler.statuses();
    client.change(&events, 3);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
    client.page_gate.add_permits(1);
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = statuses.recv().await.unwrap();
            if matches!(status.state, ApplyState::Degraded { .. }) {
                break status;
            }
        }
    })
    .await
    .expect("invalid complete refresh did not degrade the connection");
    let ApplyState::Degraded { summary } = status.state else {
        unreachable!()
    };
    assert!(summary.contains("cursor"), "{summary}");
    assert!(registry.is_empty());
    assert_eq!(status.generation, 1);
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(
        client.count("tools/list"),
        5,
        "repeated cursor was not bounded"
    );

    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn refresh_deadline_covers_all_pages_and_revokes_before_retrying() {
    let temp = tempfile::tempdir().unwrap();
    let (mut client, events) = Live::new(false);
    client.hold_retries = true;
    let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    let pinned = registry.get("live.authenticate").unwrap();
    let mut statuses = reconciler.statuses();
    tokio::time::pause();
    client.first_page_blocked.store(true, Ordering::SeqCst);
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.first_page_started.notified())
        .await
        .expect("refresh never requested its first page");
    let began = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_secs(10)).await;
    client.first_page_gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .expect("refresh never requested its second page");
    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(registry.names(), ["live.authenticate"]);
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 1);
    assert!(
        statuses.try_recv().is_err(),
        "refresh expired before its complete-pass deadline"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let status = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let status = statuses.recv().await.unwrap();
            if matches!(status.state, ApplyState::Degraded { .. }) {
                break status;
            }
        }
    })
    .await
    .expect("complete refresh exceeded 20 seconds without degrading");
    let ApplyState::Degraded { summary } = status.state else {
        unreachable!()
    };
    assert!(summary.contains("refresh timed out"), "{summary}");
    assert!(
        tokio::time::Instant::now().duration_since(began) < Duration::from_secs(30),
        "deadline was reset for the second page"
    );
    assert!(registry.is_empty());
    let ToolOut::Done(done) = pinned
        .run(
            json!({}),
            &ToolCtx {
                cwd: temp.path().into(),
            },
        )
        .await
    else {
        panic!("revoked tool deferred")
    };
    assert!(done.is_error);
    assert!(
        done.text.contains("removed or reconfigured"),
        "{}",
        done.text
    );
    assert_eq!(
        client.count("tools/call"),
        0,
        "revoked pinned tool reached the transport"
    );
    tokio::time::timeout(Duration::from_secs(1), client.activity.dropped.notified())
        .await
        .unwrap();
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
    assert_eq!(client.activity.cancelled.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::timeout(Duration::from_secs(1), client.retry_started.notified())
        .await
        .expect("timed-out connection did not retry");
    assert_eq!(client.count("initialize"), 2);
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    assert_eq!(client.page_gate.available_permits(), 0);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn same_name_schema_refresh_replaces_new_snapshots_but_preserves_pinned_executors() {
    let temp = tempfile::tempdir().unwrap();
    let (client, events) = Live::new(false);
    let (_loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    client.page_gate.add_permits(1);
    ready(&reconciler, 2).await;
    let old = registry.snapshot();
    let old_query = old.get("live.query").unwrap();
    let old_input = old
        .all_specs()
        .into_iter()
        .find(|spec| spec.name == "live.query")
        .unwrap()
        .parameters;
    let old_output = old.output_schema("live.query").unwrap();
    assert_eq!(
        old_input,
        json!({"type":"object", "properties":{"question":{"type":"string"}}, "required":["question"]})
    );
    assert_eq!(old_query.output_schema(), Some(old_output.clone()));
    let mut statuses = reconciler.statuses();
    client.change(&events, 4);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(
                statuses.recv().await.unwrap().state,
                ApplyState::Ready { tools: 2, .. }
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let new = registry.snapshot();
    let new_query = new.get("live.query").unwrap();
    let new_input = new
        .all_specs()
        .into_iter()
        .find(|spec| spec.name == "live.query")
        .unwrap()
        .parameters;
    let new_output = json!({"type":"object", "properties":{"revision":{"type":"integer"}}, "required":["revision"]});
    assert!(new.revision() > old.revision());
    assert_eq!(
        new_input,
        json!({"type":"object", "properties":{"location":{"type":"integer"}}, "required":["location"]})
    );
    assert_eq!(new.output_schema("live.query"), Some(new_output.clone()));
    assert_eq!(new_query.output_schema(), Some(new_output));
    assert_eq!(
        old.all_specs()
            .into_iter()
            .find(|spec| spec.name == "live.query")
            .unwrap()
            .parameters,
        old_input
    );
    assert_eq!(old.output_schema("live.query"), Some(old_output.clone()));
    assert_eq!(old_query.output_schema(), Some(old_output));
    let ctx = ToolCtx {
        cwd: temp.path().into(),
    };
    for (query, args, expected) in [
        (
            old_query,
            json!({"question":"today"}),
            json!({"answer":"live HTTP result"}),
        ),
        (new_query, json!({"location":7}), json!({"revision":7})),
    ] {
        let ToolOut::Done(done) = query.run(args, &ctx).await else {
            panic!("HTTP tool deferred")
        };
        assert!(!done.is_error, "{}", done.text);
        assert_eq!(serde_json::from_str::<Value>(&done.text).unwrap(), expected);
    }
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(client.count("tools/call"), 2);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn removal_cancels_a_blocked_refresh_without_resurrecting_tools() {
    blocked_refresh_cleanup("remove").await;
}

#[tokio::test]
async fn shutdown_cancels_a_blocked_refresh_without_releasing_its_gate() {
    blocked_refresh_cleanup("shutdown").await;
}

#[tokio::test]
async fn reconfiguration_cancels_a_blocked_refresh_before_replacing_the_connection() {
    blocked_refresh_cleanup("reconfigure").await;
}

async fn blocked_refresh_cleanup(action: &str) {
    let temp = tempfile::tempdir().unwrap();
    let (mut client, events) = Live::new(false);
    client.hold_retries = true;
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 1);
    if action != "shutdown" {
        let mut statuses = reconciler.statuses();
        let mut desired = (*hub.handle().current().value).clone();
        if action == "remove" {
            desired.mcp.servers.clear();
        } else {
            desired
                .mcp
                .servers
                .get_mut("live")
                .unwrap()
                .http
                .as_mut()
                .unwrap()
                .headers
                .insert("x-generation".into(), "two".into());
        }
        loader.publish(desired);
        hub.handle().settle().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while statuses.recv().await.unwrap().state != ApplyState::Closed {}
        })
        .await
        .unwrap();
        if action == "reconfigure" {
            tokio::time::timeout(Duration::from_secs(5), client.retry_started.notified())
                .await
                .unwrap();
        }
    }
    // Never release page_gate. Cleanup must cancel and drop the suspended
    // transport request, rather than letting it finish normally.
    tokio::time::timeout(Duration::from_secs(5), reconciler.close())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.activity.dropped.notified())
        .await
        .unwrap();
    assert_eq!(client.page_gate.available_permits(), 0);
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
    assert_eq!(client.activity.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(client.activity.maximum.load(Ordering::SeqCst), 1);
    assert!(
        registry.is_empty(),
        "a late refresh resurrected a removed source"
    );
    assert_eq!(
        client.count("initialize"),
        if action == "reconfigure" { 2 } else { 1 }
    );
    assert_eq!(client.deleted.load(Ordering::SeqCst), 1);
    hub.close().await;
}

#[tokio::test]
async fn dropping_the_catalog_receiver_ends_local_discovery_before_transport_shutdown() {
    struct WorkerDropped(Option<oneshot::Sender<()>>);
    impl Drop for WorkerDropped {
        fn drop(&mut self) {
            let _ = self.0.take().unwrap().send(());
        }
    }
    let (client, events) = Live::new(false);
    let (handler, changes) = crate::catalog::Handler::new();
    let mut service = handler
        .serve(StreamableHttpClientTransport::with_client(
            client.clone(),
            StreamableHttpClientTransportConfig::with_uri("https://catalog.invalid/mcp"),
        ))
        .await
        .unwrap();
    let refresh = crate::catalog::Refresh::default();
    let (worker_dropped, dropped) = oneshot::channel();
    let guard = WorkerDropped(Some(worker_dropped));
    let catalogs = refresh.start(
        "live".into(),
        service.peer().clone(),
        changes,
        None,
        Vec::new(),
        move |_| {
            // Keep a unique destructor inside the task's closure so its drop
            // proves the worker exited, not merely that its output was fenced.
            let _ = &guard;
            Some(ToolSet::new())
        },
        |error| panic!("unexpected discovery failure: {error}"),
    );
    client.change(&events, 1);
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    drop(catalogs);
    tokio::time::timeout(Duration::from_secs(5), dropped)
        .await
        .expect("receiver drop did not end local discovery")
        .unwrap();
    assert_eq!(client.page_gate.available_permits(), 0);
    // Receiver drop cancels the local discovery future. The SDK owns the
    // underlying HTTP request independently until its service is shut down.
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 1);
    assert_eq!(client.activity.cancelled.load(Ordering::SeqCst), 0);
    service
        .close_with_timeout(Duration::from_secs(2))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.activity.dropped.notified())
        .await
        .unwrap();
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
    assert_eq!(client.activity.cancelled.load(Ordering::SeqCst), 1);
    refresh.close().await;
}

#[tokio::test]
async fn notifications_during_initial_discovery_are_not_lost() {
    notifications_during_discovery(true).await;
}

#[tokio::test]
async fn notifications_during_a_refresh_trigger_a_followup_without_reconnecting() {
    notifications_during_discovery(false).await;
}

async fn notifications_during_discovery(initial: bool) {
    let temp = tempfile::tempdir().unwrap();
    let (client, events) = Live::new(true);
    let (_loader, hub, registry, reconciler) = if initial {
        client.phase.store(1, Ordering::SeqCst);
        start_fixture(client.clone(), temp.path()).await
    } else {
        let fixture = fixture(client.clone(), temp.path()).await;
        client.change(&events, 1);
        fixture
    };
    tokio::time::timeout(Duration::from_secs(5), client.page_started.notified())
        .await
        .unwrap();
    if initial {
        assert!(
            registry.is_empty(),
            "initial discovery published a partial page"
        );
    }
    // All of these arrive while tools/list is pending, not in response to a
    // call. The final notification must not be lost when that list completes.
    for _ in 0..32 {
        client.change(&events, 2);
    }
    // The server's ping is ordered after the whole burst on the same SSE
    // stream. Its response proves the SDK consumed the burst before discovery
    // is released, rather than relying on scheduler timing or sleeps.
    client.barrier(&events).await;
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 1);
    let mut statuses = reconciler.statuses();
    client.page_gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut expanded = false;
        loop {
            let status = statuses.recv().await.unwrap();
            match status.state {
                ApplyState::Ready { tools: 2, .. } => expanded = true,
                ApplyState::Ready { tools: 1, .. } if expanded => break,
                ApplyState::Degraded { summary } => panic!("refresh failed: {summary}"),
                _ => {}
            }
        }
    })
    .await
    .expect("notification during discovery was lost");
    assert_eq!(registry.names(), ["live.authenticate"]);
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(client.count("tools/call"), 0);
    client.barrier(&events).await;
    assert_eq!(
        client.count("tools/list"),
        if initial { 3 } else { 4 },
        "burst was not coalesced to one followup discovery"
    );
    assert_eq!(
        client.activity.maximum.load(Ordering::SeqCst),
        1,
        "discovery requests overlapped"
    );
    assert_eq!(client.activity.active.load(Ordering::SeqCst), 0);
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    reconciler.close().await;
    hub.close().await;
}

/// Publish a new TTL and wait until the reconciler has it.
async fn set_ttl(
    loader: &MemoryLoader<Config>,
    hub: &ConfigHub<Config>,
    global: CatalogTtl,
    server: Option<CatalogTtl>,
) {
    loader.publish(configured(global, server));
    hub.handle().settle().await.unwrap();
}

/// A stateless server changed its catalog without notifying: phase 4 adds
/// `query` with an output schema the old catalog did not have.
#[tokio::test]
async fn expired_catalogs_are_rediscovered_at_turn_start_without_notifications() {
    let temp = tempfile::tempdir().unwrap();
    let (client, _events) = Live::new(false);
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    client.phase.store(4, Ordering::SeqCst);

    // The default TTL has not expired: no tools/list.
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 1);
    assert_eq!(registry.names(), ["live.authenticate"]);

    // A per-server 0 rediscovers at every turn start, before it returns.
    set_ttl(
        &loader,
        &hub,
        DEFAULT_MCP_CATALOG_TTL,
        Some(CatalogTtl::Seconds(0)),
    )
    .await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 2);
    assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
    let snapshot = registry.snapshot();
    assert_eq!(
        snapshot.output_schema("live.query"),
        Some(
            json!({"type":"object", "properties":{"revision":{"type":"integer"}}, "required":["revision"]})
        )
    );
    let ToolOut::Done(done) = snapshot
        .get("live.query")
        .unwrap()
        .run(
            json!({"location":7}),
            &ToolCtx {
                cwd: temp.path().into(),
            },
        )
        .await
    else {
        panic!("HTTP tool deferred")
    };
    assert!(!done.is_error, "{}", done.text);
    assert_eq!(
        serde_json::from_str::<Value>(&done.text).unwrap(),
        json!({"revision":7})
    );
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Ready {
            tools: 2,
            authenticated: false,
            ..
        }
    ));

    // A per-server `never` wins over a section-wide 0, and `never` disables.
    set_ttl(
        &loader,
        &hub,
        CatalogTtl::Seconds(0),
        Some(CatalogTtl::Never),
    )
    .await;
    assert!(registry.refresh().await.is_empty());
    set_ttl(&loader, &hub, CatalogTtl::Never, None).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 2);
    // A section-wide 0 applies to a server without its own value.
    set_ttl(&loader, &hub, CatalogTtl::Seconds(0), None).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 3);

    // TTL edits are live settings, never a reconnect.
    assert_eq!(client.count("initialize"), 1);
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn ttl_follows_the_clock_and_a_failed_refresh_keeps_the_catalog() {
    let temp = tempfile::tempdir().unwrap();
    let (client, _events) = Live::new(false);
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    set_ttl(&loader, &hub, CatalogTtl::Seconds(60), None).await;
    let pinned = registry.get("live.authenticate").unwrap();
    let elapse = |seconds| async move {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
    };

    elapse(59).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(
        client.count("tools/list"),
        1,
        "refreshed before the TTL expired"
    );

    elapse(2).await;
    client.phase.store(6, Ordering::SeqCst);
    let notices = registry.refresh().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, "mcp");
    assert!(
        notices[0].1.starts_with("live: catalog refresh failed")
            && notices[0].1.ends_with("keeping the previous catalog"),
        "{notices:?}"
    );
    assert_eq!(client.count("tools/list"), 2);
    // Nothing was dropped or reconnected.
    assert_eq!(registry.names(), ["live.authenticate"]);
    assert!(Arc::ptr_eq(
        &registry.get("live.authenticate").unwrap(),
        &pinned
    ));
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Ready {
            tools: 1,
            authenticated: false,
            ..
        }
    ));
    assert_eq!(client.count("initialize"), 1);

    // The next attempt waits another TTL rather than stalling every turn.
    client.phase.store(4, Ordering::SeqCst);
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 2);
    elapse(61).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 3);
    assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
    assert_eq!(reconciler.runtime().current().servers[0].generation, 1);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn unchanged_rediscovery_renews_freshness_and_replaces_the_server_ttl_hint() {
    let temp = tempfile::tempdir().unwrap();
    let (client, _events) = Live::new(false);
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    set_ttl(&loader, &hub, CatalogTtl::Seconds(180), None).await;
    let revision = registry.snapshot().revision();
    let snapshot = reconciler.runtime().current();
    let elapse = |seconds| async move {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(seconds)).await;
        tokio::time::resume();
    };
    elapse(181).await;
    client.phase.store(7, Ordering::SeqCst);
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 2);
    assert_eq!(registry.snapshot().revision(), revision);
    assert!(Arc::ptr_eq(&snapshot, &reconciler.runtime().current()));

    // The unchanged pass's 1 ms hint applies. The SDK's response cache keeps
    // it on the real clock, so let that pass too.
    tokio::time::sleep(Duration::from_millis(5)).await;
    elapse(1).await;
    client.phase.store(0, Ordering::SeqCst);
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 3);

    // The next unchanged pass sent none, which leaves the configured TTL.
    elapse(110).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 3);
    elapse(71).await;
    assert!(registry.refresh().await.is_empty());
    assert_eq!(client.count("tools/list"), 4);
    assert_eq!(registry.snapshot().revision(), revision);
    assert_eq!(client.count("initialize"), 1);
    reconciler.close().await;
    hub.close().await;
}

#[tokio::test]
async fn a_slow_ttl_refresh_is_bounded_and_never_published_after_the_turn_started() {
    let temp = tempfile::tempdir().unwrap();
    let (client, _events) = Live::new(false);
    let (loader, hub, registry, reconciler) = fixture(client.clone(), temp.path()).await;
    set_ttl(&loader, &hub, CatalogTtl::Seconds(0), None).await;
    client.first_page_blocked.store(true, Ordering::SeqCst);
    client.phase.store(1, Ordering::SeqCst);

    tokio::time::pause();
    let began = tokio::time::Instant::now();
    let notices = registry.refresh().await;
    let waited = began.elapsed();
    tokio::time::resume();
    assert!(
        (Duration::from_secs(5)..Duration::from_secs(6)).contains(&waited),
        "{waited:?}"
    );
    assert_eq!(
        notices,
        [(
            "mcp".to_string(),
            "live: catalog refresh timed out after 5s; keeping the previous catalog".to_string()
        )]
    );
    assert_eq!(registry.names(), ["live.authenticate"]);

    // Releasing the slow page later must not continue the abandoned pass
    // (it would request the second page) or publish into the running turn.
    client.first_page_gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.activity.active.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        client.count("tools/list"),
        2,
        "the abandoned pass continued"
    );
    assert_eq!(registry.names(), ["live.authenticate"]);
    assert!(matches!(
        reconciler.runtime().current().servers[0].state,
        ApplyState::Ready {
            tools: 1,
            authenticated: false,
            ..
        }
    ));

    // The same connection serves the next turn's refresh.
    client.first_page_blocked.store(false, Ordering::SeqCst);
    client.phase.store(4, Ordering::SeqCst);
    assert!(registry.refresh().await.is_empty());
    assert_eq!(registry.names(), ["live.authenticate", "live.query"]);
    assert_eq!(client.count("initialize"), 1);
    reconciler.close().await;
    hub.close().await;
}
