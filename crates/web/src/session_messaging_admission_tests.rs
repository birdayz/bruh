use super::*;

fn authorize_request(
    grant: &str,
    recipient: &Identity,
    id: &str,
) -> pb::AuthorizeSessionMessageRequest {
    pb::AuthorizeSessionMessageRequest {
        grant: grant.to_owned(),
        request_id: id.to_owned(),
        recipient: rpc::identity_to_proto(recipient).into(),
        kind: rpc::kind_to_proto(Kind::Request).into(),
        message: "immutable question".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn scope_revocation_waits_for_message_bound_authorization() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let native = directory
        .grant_scoped(
            source.inbox().sender("root"),
            Some(Arc::downgrade(&scope.inner)),
        )
        .unwrap();
    let bearer = native.grant.as_ref().unwrap().id.clone();
    let request = authorize_request(&bearer, target.inbox().recipient().identity(), "bound");
    let expected_source = native.grant.as_ref().unwrap().sender.source().unwrap();
    let (entered, started) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel();
    let released = Mutex::new(released);
    *scope.inner.authorization_hook.lock().unwrap() = Some(Arc::new(move || {
        entered.send(()).unwrap();
        released
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
    }));
    let (events, observed) = std::sync::mpsc::channel();
    *scope.inner.admission_observer.lock().unwrap() = Some(events.clone());
    let endpoint = registration.endpoint.clone();
    let authorizing = endpoint.clone();
    let (returned, authorization) = std::sync::mpsc::channel();
    let issuer = std::thread::spawn(move || {
        returned
            .send(authorizing.authorize_message(request))
            .unwrap();
    });
    started.recv_timeout(Duration::from_secs(30)).unwrap();
    let revoker = std::thread::spawn(move || {
        scope.revoke();
        events.send(ScopeAdmission::Returned).unwrap();
    });
    let first = observed.recv_timeout(Duration::from_secs(30)).unwrap();
    release.send(()).unwrap();
    let authorization = authorization
        .recv_timeout(Duration::from_secs(30))
        .unwrap()
        .unwrap();
    issuer.join().unwrap();
    revoker.join().unwrap();
    assert_eq!(first, ScopeAdmission::Waiting);
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(30)).unwrap(),
        ScopeAdmission::Acquired
    );
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(30)).unwrap(),
        ScopeAdmission::Returned
    );
    assert_eq!(authorization.envelope.source, expected_source);
    assert_eq!(authorization.envelope.request_id, "bound");
    assert_eq!(authorization.envelope.kind, Kind::Request);
    assert_eq!(authorization.envelope.message, "immutable question");
    assert_eq!(
        authorization.recipient,
        *target.inbox().recipient().identity()
    );
    assert!(target.inbox().is_empty());
    assert!(!directory.path("ledger", "bound", "json").exists());
    assert!(
        endpoint
            .authorize_message(authorize_request(
                &bearer,
                target.inbox().recipient().identity(),
                "later"
            ))
            .is_err()
    );
    drop(registration);
}

#[tokio::test]
async fn scope_revocation_before_source_authorization_prevents_recipient_admission() {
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
    let gate = Arc::new(ReplyGate::default());
    *source_registration
        .endpoint
        .authorization_gate
        .lock()
        .unwrap() = Some(gate.clone());
    let mut sending = tokio::spawn(async move {
        native
            .send_with_id("rejected", "target", "immutable question", true)
            .await
    });
    tokio::select! {
        biased;
        result = &mut sending => panic!("send ended before source authorization gate: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(30), gate.entered.notified()) => entered.unwrap(),
    }
    scope.revoke();
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), sending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert!(target.inbox().is_empty());
    assert!(!directory.path("ledger", "rejected", "json").exists());
    drop(source_registration);
    drop(target_registration);
}

#[tokio::test]
async fn authorized_native_send_returns_its_receipt_after_scope_revocation() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("accepted final")]],
    );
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
    let gate = Arc::new(ReplyGate::default());
    *target_registration.endpoint.admission_gate.lock().unwrap() = Some(gate.clone());
    let sender = native.clone();
    let mut sending = tokio::spawn(async move {
        sender
            .send_with_id("accepted", "target", "immutable question", true)
            .await
    });
    tokio::select! {
        biased;
        result = &mut sending => panic!("send ended before bound authorization: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(30), gate.entered.notified()) => entered.unwrap(),
    }
    assert!(target.inbox().is_empty());
    scope.revoke();
    *target_registration.endpoint.admission_gate.lock().unwrap() = None;
    gate.release.notify_one();
    let receipt = tokio::time::timeout(Duration::from_secs(30), sending)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(receipt.request_id, "accepted");
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    assert!(native.wait("accepted").await.is_err());
    assert!(
        native
            .send_with_id("later", "target", "another question", true)
            .await
            .is_err()
    );
    run(&mut target).await;
    let outcome = directory.entry("accepted").unwrap().outcome.unwrap();
    assert_eq!(outcome.receipt, receipt);
    assert_eq!(outcome.status, OutcomeStatus::Completed);
    assert_eq!(outcome.text, "accepted final");
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    drop(source_registration);
    drop(target_registration);
}

#[tokio::test]
async fn native_admission_rejects_any_changed_source_authorization_binding() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("bound final")]],
    );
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
    let expected_source = native.grant.as_ref().unwrap().sender.source().unwrap();
    for field in ["request", "recipient", "kind", "message", "source", "agent"] {
        let id = format!("changed-{field}");
        let mut authorization = Authorization {
            recipient: target.inbox().recipient().identity().clone(),
            envelope: Envelope {
                request_id: id.clone(),
                source: expected_source.clone(),
                kind: Kind::Request,
                message: "immutable question".into(),
            },
        };
        match field {
            "request" => authorization.envelope.request_id = "other-request".into(),
            "recipient" => authorization.recipient.generation += 1,
            "kind" => authorization.envelope.kind = Kind::Note,
            "message" => authorization.envelope.message = "rewritten question".into(),
            "source" => authorization.envelope.source.identity.generation += 1,
            "agent" => authorization.envelope.source.agent = "another-agent".into(),
            _ => unreachable!(),
        }
        *source_registration
            .endpoint
            .authorization_response
            .lock()
            .unwrap() = Some(authorization);
        let error = native
            .send_with_id(&id, "target", "immutable question", true)
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("source authorization does not match the immutable send")
        );
        assert!(target.inbox().is_empty());
        assert!(!directory.path("ledger", &id, "json").exists());
    }
    *source_registration
        .endpoint
        .authorization_response
        .lock()
        .unwrap() = None;
    native
        .send_with_id("exact", "target", "immutable question", true)
        .await
        .unwrap();
    let entry = directory.entry("exact").unwrap();
    assert_eq!(entry.envelope.source, expected_source);
    assert_eq!(entry.envelope.request_id, "exact");
    assert_eq!(entry.envelope.kind, Kind::Request);
    assert_eq!(entry.envelope.message, "immutable question");
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    run(&mut target).await;
    assert_eq!(native.wait("exact").await.unwrap().text, "bound final");
    drop(source_registration);
    drop(target_registration);
}

async fn lost_authorization_reply(teardown: &str) {
    use crate::connect::bruh::web::v1::BruhServiceExt as _;
    use buffa::Message as _;
    use http_body_util::BodyExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt as _;

    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut source = agent(temp.path(), "source", vec![]);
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
    let expected = Authorization {
        recipient: target.inbox().recipient().identity().clone(),
        envelope: Envelope {
            request_id: "lost-authorization".into(),
            source: native.grant.as_ref().unwrap().sender.source().unwrap(),
            kind: Kind::Request,
            message: "immutable question".into(),
        },
    };
    let issued = Arc::new(AtomicUsize::new(0));
    let issuing = issued.clone();
    *scope.inner.authorization_hook.lock().unwrap() = Some(Arc::new(move || {
        issuing.fetch_add(1, Ordering::SeqCst);
    }));
    let serving = source_registration.task.take().unwrap();
    serving.abort();
    let _ = tokio::time::timeout(Duration::from_secs(30), serving)
        .await
        .unwrap();
    let endpoint = source_registration.endpoint.clone();
    let listener = crate::socket::bind(&endpoint.owner.socket).unwrap();
    let service =
        connectrpc::ConnectRpcService::new(endpoint.clone().register(connectrpc::Router::new()));
    let attempts = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(ReplyGate::default());
    let observing = attempts.clone();
    let issued_response = issued.clone();
    let reply_gate = gate.clone();
    let expected_reply = expected.clone();
    let service = tower::service_fn(move |request: http::Request<hyper::body::Incoming>| {
        let first_authorization = request.uri().path()
            == "/bruh.web.v1.BruhService/AuthorizeSessionMessage"
            && observing.fetch_add(1, Ordering::SeqCst) == 0;
        let service = service.clone();
        let issued_response = issued_response.clone();
        let reply_gate = reply_gate.clone();
        let expected_reply = expected_reply.clone();
        async move {
            let response = service.oneshot(request).await.unwrap();
            if first_authorization {
                assert!(response.status().is_success());
                let body = response.into_body().collect().await.unwrap().to_bytes();
                assert!(body.len() >= 5);
                assert_eq!(body[0], 0);
                let length = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
                assert_eq!(body.len(), length + 5);
                let response =
                    pb::AuthorizeSessionMessageResponse::decode(&mut &body[5..]).unwrap();
                assert_eq!(
                    rpc::authorization_from_proto(response.authorization.as_option().unwrap())
                        .unwrap(),
                    expected_reply
                );
                assert_eq!(issued_response.load(Ordering::SeqCst), 1);
                reply_gate.entered.notify_one();
                reply_gate.release.notified().await;
                Err(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "test discarded an issued authorization response",
                ))
            } else {
                Ok(response)
            }
        }
    });
    let closed = endpoint.closed.clone();
    source_registration.task = Some(tokio::spawn(crate::socket::serve_unix(
        listener,
        service,
        async move { closed.cancelled().await },
    )));
    let mut sending = tokio::spawn(async move {
        native
            .send_with_id("lost-authorization", "target", "immutable question", true)
            .await
    });
    tokio::select! {
        biased;
        result = &mut sending => panic!("send ended before its authorization response was issued: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(30), gate.entered.notified()) => entered.unwrap(),
    }
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(issued.load(Ordering::SeqCst), 1);
    assert!(target.inbox().is_empty());
    assert!(
        !directory
            .path("ledger", "lost-authorization", "json")
            .exists()
    );
    match teardown {
        "live" => {}
        "revoke" => scope.revoke(),
        "replace" => {
            let meta = Meta {
                provider: source.provider_id(),
                model: source.model().into(),
                cwd: temp.path().display().to_string(),
            };
            let writer =
                bruh_session_store::create_unlisted(&temp.path().join("replacement.jsonl"), &meta)
                    .unwrap();
            source.switch_session(vec![], writer).unwrap();
            assert_ne!(
                source.inbox().recipient().identity(),
                &expected.envelope.source.identity
            );
        }
        _ => unreachable!(),
    }
    gate.release.notify_one();
    assert!(
        tokio::time::timeout(Duration::from_secs(30), sending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "lost authorization must not be requested again"
    );
    assert_eq!(
        issued.load(Ordering::SeqCst),
        1,
        "lost authorization must not be refreshed"
    );
    assert!(target.inbox().is_empty());
    assert!(target.inbox().delivery().inputs.is_empty());
    assert!(
        !directory
            .path("ledger", "lost-authorization", "json")
            .exists()
    );
    assert!(
        !directory
            .path("external", "lost-authorization", "json")
            .exists()
    );
    assert!(
        !source_registration.task.as_ref().unwrap().is_finished(),
        "the listener must remain available for an observable retry"
    );
    tokio::time::timeout(Duration::from_secs(30), target_registration.close())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), source_registration.close())
        .await
        .unwrap();
}

#[tokio::test]
async fn lost_source_authorization_reply_never_retries_or_admits() {
    lost_authorization_reply("live").await;
}

#[tokio::test]
async fn lost_source_authorization_reply_after_scope_revocation_never_retries_or_admits() {
    lost_authorization_reply("revoke").await;
}

#[tokio::test]
async fn lost_source_authorization_reply_after_generation_replacement_never_retries_or_admits() {
    lost_authorization_reply("replace").await;
}
