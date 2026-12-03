use super::*;
use crate::connect::bruh::web::v1::BruhServiceExt as _;
use buffa::Message as _;
use http_body_util::BodyExt as _;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt as _;

#[derive(Clone, Copy)]
enum StallAt {
    BeforeService,
    AfterResponse,
}

struct StalledRpc {
    gate: Arc<ReplyGate>,
    finished: Arc<tokio::sync::Notify>,
    attempts: Arc<AtomicUsize>,
    body: Arc<Mutex<Option<Vec<u8>>>>,
}

impl StalledRpc {
    fn response_body(&self) -> Vec<u8> {
        let body = self.body.lock().unwrap().clone().unwrap();
        assert!(body.len() >= 5);
        assert_eq!(body[0], 0);
        let length = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
        assert_eq!(body.len(), length + 5);
        body[5..].to_vec()
    }

    async fn entered<T: std::fmt::Debug>(&self, sending: &mut tokio::task::JoinHandle<T>) {
        io_ready(
            async {
                tokio::select! {
                    biased;
                    result = sending => panic!("send completed before live RPC stall: {result:?}"),
                    _ = self.gate.entered.notified() => {}
                }
            },
            "live RPC stall",
        )
        .await;
    }

    async fn release(&self) {
        self.gate.release.notify_one();
        io_ready(self.finished.notified(), "stalled handler completion").await;
    }
}

async fn io_ready<T>(future: impl Future<Output = T>, stage: &str) -> T {
    let started = std::time::Instant::now();
    tokio::pin!(future);
    loop {
        tokio::select! {
            biased;
            result = &mut future => return result,
            _ = tokio::task::yield_now() => {
                assert!(started.elapsed() < Duration::from_secs(10), "stalled at {stage}");
            }
        }
    }
}

async fn stall_rpc(
    registration: &mut Registration,
    method: &'static str,
    at: StallAt,
) -> StalledRpc {
    let serving = registration.task.take().unwrap();
    serving.abort();
    let _ = serving.await;
    let endpoint = registration.endpoint.clone();
    let listener = crate::socket::bind(&endpoint.owner.socket).unwrap();
    let service =
        connectrpc::ConnectRpcService::new(endpoint.clone().register(connectrpc::Router::new()));
    let gate = Arc::new(ReplyGate::default());
    let finished = Arc::new(tokio::sync::Notify::new());
    let attempts = Arc::new(AtomicUsize::new(0));
    let body = Arc::new(Mutex::new(None));
    let stalled = StalledRpc {
        gate: gate.clone(),
        finished: finished.clone(),
        attempts: attempts.clone(),
        body: body.clone(),
    };
    let service = tower::service_fn(move |request: http::Request<hyper::body::Incoming>| {
        let first = request.uri().path() == method && attempts.fetch_add(1, Ordering::SeqCst) == 0;
        let service = service.clone();
        let gate = gate.clone();
        let finished = finished.clone();
        let body = body.clone();
        async move {
            // A lost client cannot cancel the independently running owner in this fixture.
            tokio::spawn(async move {
                if first && matches!(at, StallAt::BeforeService) {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
                let response = service.oneshot(request).await.unwrap();
                if first {
                    assert!(response.status().is_success());
                    let response_body = response
                        .into_body()
                        .collect()
                        .await
                        .unwrap()
                        .to_bytes()
                        .to_vec();
                    *body.lock().unwrap() = Some(response_body);
                    if matches!(at, StallAt::AfterResponse) {
                        gate.entered.notify_one();
                        gate.release.notified().await;
                    }
                    finished.notify_one();
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "test withheld a completed RPC response",
                    ))
                } else {
                    Ok(response)
                }
            })
            .await
            .unwrap()
        }
    });
    let closed = endpoint.closed.clone();
    registration.task = Some(tokio::spawn(crate::socket::serve_unix(
        listener,
        service,
        async move { closed.cancelled().await },
    )));
    stalled
}

async fn pump_scheduler() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

async fn assert_rpc_deadline<T, E>(
    started: tokio::time::Instant,
    sending: &mut tokio::task::JoinHandle<std::result::Result<T, E>>,
) -> E
where
    T: std::fmt::Debug,
    E: std::fmt::Debug + std::fmt::Display,
{
    tokio::time::pause();
    let before_deadline = Duration::from_secs(29)
        .checked_sub(started.elapsed())
        .expect("real IO setup exceeded the deadline oracle");
    tokio::time::advance(before_deadline).await;
    pump_scheduler().await;
    assert!(
        futures_util::poll!(&mut *sending).is_pending(),
        "RPC ended before the fixed production deadline"
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    let error = io_ready(sending, "production RPC deadline")
        .await
        .unwrap()
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("timed out"), "{text}");
    assert!(text.contains("uncertain"), "{text}");
    assert!(text.contains("no replay"), "{text}");
    tokio::time::resume();
    error
}

fn assert_live(registration: &Registration) {
    assert!(!registration.task.as_ref().unwrap().is_finished());
    assert!(registration.endpoint.owner.socket.exists());
    assert!(!registration.endpoint.closed.is_cancelled());
}

#[tokio::test]
async fn stalled_source_lookup_times_out_without_admission_or_private_native_errors() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let mut source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let native = directory.grant(source.inbox().sender("root")).unwrap();
    let grant = native.grant.as_ref().unwrap().id.clone();
    let stall = stall_rpc(
        &mut source_registration,
        "/bruh.web.v1.BruhService/ValidateSessionMessageSource",
        StallAt::BeforeService,
    )
    .await;
    let sender = native.clone();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move { sender.send("target", "question", true).await });
    stall.entered(&mut sending).await;
    let error = assert_rpc_deadline(started, &mut sending).await;
    let id = error
        .strip_prefix("request ")
        .unwrap()
        .split(':')
        .next()
        .unwrap();
    uuid::Uuid::parse_str(id).unwrap();
    for private in [
        temp.path().to_str().unwrap(),
        &grant,
        &source_registration.endpoint.owner.token,
        source_registration.endpoint.owner.socket.to_str().unwrap(),
    ] {
        assert!(!error.contains(private), "{error}");
    }
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 1);
    stall.release().await;
    assert!(target.inbox().is_empty());
    for category in ["ledger", "external"] {
        assert_eq!(
            std::fs::read_dir(directory.root.join(category))
                .unwrap()
                .count(),
            0
        );
    }
    assert_live(&source_registration);
    assert!(directory.source(Some(&grant)).await.is_ok());
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 2);
    target_registration.close().await;
    source_registration.close().await;
}

#[tokio::test]
async fn stalled_issued_authorization_times_out_without_retry_refresh_or_admission() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let mut source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let native = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let issued = Arc::new(AtomicUsize::new(0));
    let issuing = issued.clone();
    *scope.inner.authorization_hook.lock().unwrap() = Some(Arc::new(move || {
        issuing.fetch_add(1, Ordering::SeqCst);
    }));
    let stall = stall_rpc(
        &mut source_registration,
        "/bruh.web.v1.BruhService/AuthorizeSessionMessage",
        StallAt::AfterResponse,
    )
    .await;
    let owner = target_registration.endpoint.owner.clone();
    let grant = native.grant.as_ref().unwrap().id.clone();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move {
        crate::socket::Channel::unix(owner.socket)
            .client()
            .send_session_message(pb::SendSessionMessageRequest {
                request_id: "authorization-deadline".into(),
                target: "target".into(),
                owner_token: owner.token,
                source_grant: Some(grant),
                message: "immutable question".into(),
                request: true,
                ..Default::default()
            })
            .await
    });
    stall.entered(&mut sending).await;
    let body = stall.response_body();
    let response = pb::AuthorizeSessionMessageResponse::decode(&mut &body[..]).unwrap();
    let authorization =
        rpc::authorization_from_proto(response.authorization.as_option().unwrap()).unwrap();
    assert_eq!(authorization.envelope.request_id, "authorization-deadline");
    assert_eq!(authorization.envelope.message, "immutable question");
    assert_eq!(authorization.envelope.kind, Kind::Request);
    assert_eq!(
        authorization.envelope.source,
        native.grant.as_ref().unwrap().sender.source().unwrap()
    );
    assert_eq!(
        authorization.recipient,
        *target.inbox().recipient().identity()
    );
    assert_eq!(issued.load(Ordering::SeqCst), 1);
    assert_rpc_deadline(started, &mut sending).await;
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(issued.load(Ordering::SeqCst), 1);
    assert_live(&source_registration);
    assert_live(&target_registration);
    stall.release().await;
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(issued.load(Ordering::SeqCst), 1);
    assert!(target.inbox().is_empty());
    for category in ["ledger", "external"] {
        assert_eq!(
            std::fs::read_dir(directory.root.join(category))
                .unwrap()
                .count(),
            0
        );
    }
    target_registration.close().await;
    source_registration.close().await;
}

async fn external_admission_deadline(at: StallAt) {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("later final")]],
    );
    let mut registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let stall = stall_rpc(
        &mut registration,
        "/bruh.web.v1.BruhService/SendSessionMessage",
        at,
    )
    .await;
    let client = directory.external();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move {
        client
            .send_with_id("admission-deadline", "target", "question", true)
            .await
    });
    stall.entered(&mut sending).await;
    let token = directory
        .external_token("admission-deadline", false)
        .unwrap();
    assert!(
        directory
            .path("ledger", "admission-deadline", "lock")
            .exists()
    );
    let queued = matches!(at, StallAt::AfterResponse);
    assert_eq!(target.inbox().delivery().inputs.len(), usize::from(queued));
    assert_eq!(
        directory
            .path("ledger", "admission-deadline", "json")
            .exists(),
        queued
    );
    assert_rpc_deadline(started, &mut sending).await;
    assert_live(&registration);
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(
        directory
            .external_token("admission-deadline", false)
            .unwrap(),
        token
    );
    assert!(
        directory
            .path("ledger", "admission-deadline", "lock")
            .exists()
    );
    if !queued {
        assert!(target.inbox().is_empty());
        stall.release().await;
    }
    let entry = directory.entry("admission-deadline").unwrap();
    assert!(entry.queued);
    assert_eq!(entry.external_token.as_ref(), Some(&token));
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    let reconnected = Directory::new(temp.path()).unwrap().external();
    assert_eq!(
        reconnected
            .send_with_id("admission-deadline", "target", "question", true)
            .await
            .unwrap(),
        entry.receipt
    );
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    run(&mut target).await;
    let outcome = reconnected.wait("admission-deadline").await.unwrap();
    assert_eq!(outcome.receipt, entry.receipt);
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "later final");
    assert_eq!(
        reconnected.wait("admission-deadline").await.unwrap(),
        outcome
    );
    if queued {
        stall.release().await;
    }
    let body = stall.response_body();
    let response = pb::SendSessionMessageResponse::decode(&mut &body[..]).unwrap();
    assert_eq!(
        rpc::receipt_from_proto(response.receipt.as_option().unwrap()).unwrap(),
        entry.receipt
    );
    assert_eq!(stall.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        directory
            .external_token("admission-deadline", false)
            .unwrap(),
        token
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    registration.close().await;
}

#[tokio::test]
async fn stalled_recipient_before_admission_preserves_bearer_and_later_completes_once() {
    external_admission_deadline(StallAt::BeforeService).await;
}

#[tokio::test]
async fn stalled_queued_acknowledgement_preserves_bearer_work_and_reconnecting_result() {
    external_admission_deadline(StallAt::AfterResponse).await;
}

struct StalledConnection {
    entered: Arc<tokio::sync::Notify>,
    attempts: Arc<AtomicUsize>,
    dropped: Arc<AtomicUsize>,
    cancelled: CancellationToken,
}

struct ConnectionAttempt(Arc<AtomicUsize>);

impl Drop for ConnectionAttempt {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl StalledConnection {
    fn install(directory: &Directory, operation: &'static str, socket: &Path) -> Self {
        let entered = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let cancelled = CancellationToken::new();
        let stall = Self {
            entered: entered.clone(),
            attempts: attempts.clone(),
            dropped: dropped.clone(),
            cancelled: cancelled.clone(),
        };
        let socket = socket.to_owned();
        *directory.channel_factory.lock().unwrap() = Some(Arc::new(move |selected, path| {
            assert_eq!(selected, operation);
            assert_eq!(path, socket.as_path());
            let entered = entered.clone();
            let attempts = attempts.clone();
            let dropped = dropped.clone();
            let cancelled = cancelled.clone();
            let connector = tower::service_fn(move |_: http::Uri| {
                attempts.fetch_add(1, Ordering::SeqCst);
                let attempt = ConnectionAttempt(dropped.clone());
                let entered = entered.clone();
                let cancelled = cancelled.clone();
                async move {
                    let _attempt = attempt;
                    entered.notify_one();
                    cancelled.cancelled().await;
                    Err::<hyper_util::rt::TokioIo<tokio::net::UnixStream>, _>(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "test cancelled connector",
                    ))
                }
            });
            crate::socket::Channel::with_connector_timeout(connector, Duration::from_secs(60))
        }));
        stall
    }

    async fn entered<T: std::fmt::Debug>(&self, sending: &mut tokio::task::JoinHandle<T>) {
        io_ready(
            async {
                tokio::select! {
                    biased;
                    result = sending => panic!("send completed before lazy connection stall: {result:?}"),
                    _ = self.entered.notified() => {}
                }
            },
            "lazy connector entry",
        )
        .await;
    }

    async fn finish(&self, directory: &Directory) {
        assert_eq!(self.attempts.load(Ordering::SeqCst), 1);
        directory.channel_factory.lock().unwrap().take();
        self.cancelled.cancel();
        io_ready(
            async {
                while self.dropped.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            },
            "lazy connector cancellation",
        )
        .await;
        pump_scheduler().await;
        assert_eq!(self.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(self.dropped.load(Ordering::SeqCst), 1);
    }
}

impl Drop for StalledConnection {
    fn drop(&mut self) {
        self.cancelled.cancel();
    }
}

fn assert_connection_deadline(error: &anyhow::Error, operation: &str) {
    let diagnostic = format!(
        "session message {operation} timed out; admission is uncertain; no replay was attempted; inspect the request id"
    );
    assert!(error.is::<tokio::time::error::Elapsed>(), "{error:#}");
    assert!(
        error.chain().any(|cause| cause.to_string() == diagnostic),
        "{error:#}"
    );
}

#[tokio::test]
async fn lazy_source_lookup_uses_production_admission_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let native = directory.grant(source.inbox().sender("root")).unwrap();
    let grant = native.grant.as_ref().unwrap().id.clone();
    let stall = StalledConnection::install(
        &directory,
        "source lookup",
        &source_registration.endpoint.owner.socket,
    );
    let lookup = directory.clone();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move { lookup.source(Some(&grant)).await });
    stall.entered(&mut sending).await;
    let error = assert_rpc_deadline(started, &mut sending).await;
    assert_connection_deadline(&error, "source lookup");
    stall.finish(&directory).await;
    assert!(target.inbox().is_empty());
    for category in ["ledger", "external"] {
        assert_eq!(
            std::fs::read_dir(directory.root.join(category))
                .unwrap()
                .count(),
            0
        );
    }
    assert_live(&source_registration);
    assert_live(&target_registration);
    target_registration.close().await;
    source_registration.close().await;
}

#[tokio::test]
async fn lazy_source_authorization_uses_production_admission_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let native = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let issued = Arc::new(AtomicUsize::new(0));
    let issuing = issued.clone();
    *scope.inner.authorization_hook.lock().unwrap() = Some(Arc::new(move || {
        issuing.fetch_add(1, Ordering::SeqCst);
    }));
    let grant = native.grant.as_ref().unwrap().id.clone();
    let recipient = target.inbox().recipient().identity().clone();
    let stall = StalledConnection::install(
        &directory,
        "source authorization",
        &source_registration.endpoint.owner.socket,
    );
    let authorizing = directory.clone();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move {
        authorizing
            .authorize(
                &grant,
                &recipient,
                "lazy-authorization",
                Kind::Request,
                "immutable question",
            )
            .await
    });
    stall.entered(&mut sending).await;
    assert_eq!(issued.load(Ordering::SeqCst), 0);
    let error = assert_rpc_deadline(started, &mut sending).await;
    assert_connection_deadline(&error, "source authorization");
    stall.finish(&directory).await;
    assert_eq!(issued.load(Ordering::SeqCst), 0);
    assert!(target.inbox().is_empty());
    for category in ["ledger", "external"] {
        assert_eq!(
            std::fs::read_dir(directory.root.join(category))
                .unwrap()
                .count(),
            0
        );
    }
    assert_live(&source_registration);
    assert_live(&target_registration);
    target_registration.close().await;
    source_registration.close().await;
}

#[tokio::test]
async fn lazy_recipient_admission_uses_production_deadline_and_preserves_bearer() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let stall = StalledConnection::install(
        &directory,
        "recipient admission",
        &registration.endpoint.owner.socket,
    );
    let client = directory.external();
    let started = tokio::time::Instant::now();
    let mut sending = tokio::spawn(async move {
        client
            .send_with_id("lazy-admission", "target", "question", true)
            .await
    });
    stall.entered(&mut sending).await;
    let token = directory.external_token("lazy-admission", false).unwrap();
    assert!(directory.path("ledger", "lazy-admission", "lock").exists());
    assert!(!directory.path("ledger", "lazy-admission", "json").exists());
    assert!(target.inbox().is_empty());
    let error = assert_rpc_deadline(started, &mut sending).await;
    assert_connection_deadline(&error, "recipient admission");
    stall.finish(&directory).await;
    assert_eq!(
        directory.external_token("lazy-admission", false).unwrap(),
        token
    );
    assert!(directory.path("ledger", "lazy-admission", "lock").exists());
    assert!(!directory.path("ledger", "lazy-admission", "json").exists());
    assert!(target.inbox().is_empty());
    assert_live(&registration);
    registration.close().await;
}

#[tokio::test]
async fn correlated_reply_wait_is_not_limited_by_admission_deadline() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("unhurried final")]],
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    client
        .send_with_id("long-reply", "target", "question", true)
        .await
        .unwrap();
    let mut waiting = tokio::spawn(async move { client.wait("long-reply").await });
    io_ready(
        registration.endpoint.wait_entered.notified(),
        "correlated wait entry",
    )
    .await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(120)).await;
    pump_scheduler().await;
    assert!(futures_util::poll!(&mut waiting).is_pending());
    assert_live(&registration);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    tokio::time::resume();
    run(&mut target).await;
    let outcome = io_ready(waiting, "correlated final reply")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "unhurried final");
    registration.close().await;
}
