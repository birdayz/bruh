use super::*;

#[tokio::test]
async fn locally_refused_external_sends_leave_no_credentials_or_ledger_locks() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let stale = registration.endpoint.owner.clone();
    let client = directory.external();
    for (id, target, message) in [
        ("empty", "target", " "),
        ("invalid/id", "target", "question"),
        ("invalid-target", "../target", "question"),
    ] {
        assert!(
            client
                .send_with_id(id, target, message, true)
                .await
                .is_err()
        );
    }
    registration.close().await;
    atomic(&directory.path("owners", "target", "json"), &stale).unwrap();
    for attempt in 0..32 {
        let error = client
            .send_with_id(&format!("offline-{attempt}"), "target", "question", true)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("offline"), "{error:#}");
    }
    for category in ["external", "ledger"] {
        assert_eq!(
            std::fs::read_dir(directory.root.join(category))
                .unwrap()
                .count(),
            0,
            "locally refused sends wrote {category} files"
        );
    }
    assert!(target.inbox().is_empty());
}

#[tokio::test]
async fn an_unacknowledged_send_keeps_its_external_receipt_authority() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let target = agent(temp.path(), "target", vec![]);
    let mut registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let gate = Arc::new(ReplyGate::default());
    *registration.endpoint.admission_gate.lock().unwrap() = Some(gate.clone());
    let client = directory.external();
    let mut sending = tokio::spawn(async move {
        client
            .send_with_id("uncertain-external", "target", "question", true)
            .await
    });
    tokio::select! {
        result = &mut sending => panic!("send completed before recipient admission gate: {result:?}"),
        entered = tokio::time::timeout(Duration::from_secs(30), gate.entered.notified()) => {
            entered.expect("recipient did not reach admission gate");
        }
    }
    let token = directory
        .external_token("uncertain-external", false)
        .unwrap();
    assert!(
        !directory
            .path("ledger", "uncertain-external", "json")
            .exists()
    );
    let serving = registration.task.take().unwrap();
    serving.abort();
    let _ = serving.await;
    assert!(
        tokio::time::timeout(Duration::from_secs(30), sending)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    assert_eq!(
        directory
            .external_token("uncertain-external", false)
            .unwrap(),
        token
    );
    assert!(
        directory
            .path("ledger", "uncertain-external", "lock")
            .exists()
    );
    assert!(target.inbox().is_empty());
    drop(registration);
}

#[tokio::test]
async fn external_receipts_reconnect_only_with_their_persisted_bearer() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("external final")]],
    );
    let registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let client = directory.external();
    let receipt = client
        .send_with_id("external", "target", "question", true)
        .await
        .unwrap();
    let token = directory.external_token("external", false).unwrap();
    let credential = directory.path("external", "external", "json");
    let metadata = std::fs::symlink_metadata(&credential).unwrap();
    assert!(metadata.is_file() && !metadata.file_type().is_symlink());
    assert_eq!(
        std::os::unix::fs::MetadataExt::mode(&metadata) & 0o777,
        0o600
    );
    assert_eq!(std::os::unix::fs::MetadataExt::uid(&metadata), unsafe {
        libc::geteuid()
    });
    let metadata = std::fs::metadata(directory.root.join("external")).unwrap();
    assert_eq!(
        std::os::unix::fs::MetadataExt::mode(&metadata) & 0o777,
        0o700
    );
    assert!(!serde_json::to_string(&receipt).unwrap().contains(&token));
    assert_eq!(
        directory
            .external()
            .send_with_id("external", "target", "question", true)
            .await
            .unwrap(),
        receipt
    );
    assert_eq!(directory.external_token("external", false).unwrap(), token);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    run(&mut target).await;
    let outcome = client.wait("external").await.unwrap();
    assert_eq!(outcome.text, "external final");
    assert!(!serde_json::to_string(&outcome).unwrap().contains(&token));
    let owner = &registration.endpoint.owner;
    let rpc = crate::socket::Channel::unix(owner.socket.clone()).client();
    for supplied in [None, Some(uuid::Uuid::new_v4().to_string())] {
        let error = rpc
            .wait_session_message(pb::WaitSessionMessageRequest {
                request_id: "external".into(),
                owner_token: owner.token.clone(),
                external_receipt_token: supplied,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(!format!("{error:#}").contains(&token));
    }
    assert!(
        rpc.wait_session_message(pb::WaitSessionMessageRequest {
            request_id: "external".into(),
            owner_token: owner.token.clone(),
            external_receipt_token: Some(token.clone()),
            ..Default::default()
        })
        .await
        .is_ok()
    );
    atomic(
        &credential,
        &ExternalReceipt {
            token: uuid::Uuid::new_v4().to_string(),
        },
    )
    .unwrap();
    assert!(directory.external().wait("external").await.is_err());
    assert!(
        directory
            .external()
            .send_with_id("external", "target", "question", true)
            .await
            .is_err()
    );
    std::fs::remove_file(&credential).unwrap();
    assert!(directory.external().wait("external").await.is_err());
    assert!(
        directory
            .external()
            .send_with_id("external", "target", "question", true)
            .await
            .is_err()
    );
    assert_eq!(
        directory.entry("external").unwrap().outcome,
        Some(outcome.clone())
    );
    atomic(&credential, &ExternalReceipt { token }).unwrap();
    registration.close().await;
    assert_eq!(
        Directory::new(temp.path())
            .unwrap()
            .external()
            .wait("external")
            .await
            .unwrap(),
        outcome
    );
}

#[tokio::test]
async fn generic_external_wait_cannot_read_native_receipts_even_with_a_forged_credential() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("native private final")]],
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
    let native = scope
        .grant()
        .unwrap()
        .capture_scope()
        .unwrap()
        .client()
        .await
        .unwrap();
    let receipt = native
        .send_with_id("native", "target", "question", true)
        .await
        .unwrap();
    assert!(!directory.path("external", "native", "json").exists());
    assert!(directory.external().wait("native").await.is_err());
    assert!(directory.entry("native").unwrap().outcome.is_none());
    run(&mut target).await;
    let expected = native.wait("native").await.unwrap();
    assert_eq!(expected.text, "native private final");
    let forged = directory
        .external_token("some-external-receipt", true)
        .unwrap();
    atomic(
        &directory.path("external", "native", "json"),
        &ExternalReceipt {
            token: forged.clone(),
        },
    )
    .unwrap();
    assert!(directory.external().wait("native").await.is_err());
    let owner = &target_registration.endpoint.owner;
    let rpc = crate::socket::Channel::unix(owner.socket.clone()).client();
    assert!(
        rpc.wait_session_message(pb::WaitSessionMessageRequest {
            request_id: receipt.request_id.clone(),
            owner_token: owner.token.clone(),
            external_receipt_token: Some(forged),
            ..Default::default()
        })
        .await
        .is_err()
    );
    scope.revoke();
    assert!(native.wait("native").await.is_err());
    assert!(directory.external().wait("native").await.is_err());
    assert_eq!(directory.entry("native").unwrap().outcome, Some(expected));
    drop(target_registration);
    drop(source_registration);
}

#[tokio::test]
async fn external_authority_failure_cannot_synthesize_an_outcome_for_a_lost_native_owner() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let target = agent(temp.path(), "target", vec![]);
    let source_registration = directory
        .register(source.inbox().recipient())
        .await
        .unwrap();
    let mut target_registration = directory
        .register(target.inbox().recipient())
        .await
        .unwrap();
    let scope = directory.scope(source.inbox());
    let native = scope
        .grant()
        .unwrap()
        .capture_scope()
        .unwrap()
        .client()
        .await
        .unwrap();
    native
        .send_with_id("lost-native", "target", "question", true)
        .await
        .unwrap();
    let serving = target_registration.task.take().unwrap();
    serving.abort();
    let _ = serving.await;
    let lease = target_registration.lease.take().unwrap();
    lease.unlock().unwrap();
    drop(lease);
    assert!(directory.external().wait("lost-native").await.is_err());
    atomic(
        &directory.path("external", "lost-native", "json"),
        &ExternalReceipt {
            token: uuid::Uuid::new_v4().to_string(),
        },
    )
    .unwrap();
    assert!(directory.external().wait("lost-native").await.is_err());
    assert!(directory.entry("lost-native").unwrap().outcome.is_none());
    let outcome = native.wait("lost-native").await.unwrap();
    assert_eq!(outcome.status, OutcomeStatus::Interrupted);
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    drop(target_registration);
    drop(source_registration);
}

#[tokio::test]
async fn external_admission_requires_one_immutable_bearer_and_preserves_nonhuman_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::new(temp.path()).unwrap();
    let source = agent(temp.path(), "source", vec![]);
    let mut target = agent(
        temp.path(),
        "target",
        vec![vec![Item::assistant("not a command")]],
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
    let native = scope
        .grant()
        .unwrap()
        .capture_scope()
        .unwrap()
        .client()
        .await
        .unwrap();
    let owner = &target_registration.endpoint.owner;
    let rpc = crate::socket::Channel::unix(owner.socket.clone()).client();
    let request = pb::SendSessionMessageRequest {
        request_id: "external-wire".into(),
        target: "target".into(),
        owner_token: owner.token.clone(),
        message: ":quit".into(),
        request: true,
        ..Default::default()
    };
    assert!(rpc.send_session_message(request.clone()).await.is_err());
    let token = uuid::Uuid::new_v4().to_string();
    let valid = pb::SendSessionMessageRequest {
        external_receipt_token: Some(token.clone()),
        ..request
    };
    assert!(
        rpc.send_session_message(pb::SendSessionMessageRequest {
            request_id: "mixed".into(),
            source_grant: Some(native.grant.as_ref().unwrap().id.clone()),
            ..valid.clone()
        })
        .await
        .is_err()
    );
    assert!(target.inbox().is_empty());
    let receipt = rpc
        .send_session_message(valid.clone())
        .await
        .unwrap()
        .into_owned();
    assert!(!serde_json::to_string(&receipt).unwrap().contains(&token));
    assert!(rpc.send_session_message(valid.clone()).await.is_ok());
    assert!(
        rpc.send_session_message(pb::SendSessionMessageRequest {
            external_receipt_token: Some(uuid::Uuid::new_v4().to_string()),
            ..valid
        })
        .await
        .is_err()
    );
    assert_eq!(target.inbox().delivery().inputs.len(), 1);
    run(&mut target).await;
    assert_eq!(target.human_turns(), 0);
    assert!(target.items().iter().any(|item| matches!(item, Item::Message { origin: Some(MessageOrigin::Agent), text, .. } if text.contains(":quit"))));
    assert_eq!(
        directory
            .entry("external-wire")
            .unwrap()
            .envelope
            .source
            .identity
            .owner,
        "external"
    );
    drop(target_registration);
    drop(source_registration);
}
