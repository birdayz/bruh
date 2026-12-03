use super::*;

#[tokio::test]
async fn effective_settings_and_historical_spend_survive_fork_reopen_without_prompt_measurement() {
    let (_dir, server, _) =
        fixture(json!([{"text":"source settled","usage":{"input":456,"output":8}}]));
    let source = create(&server).await;
    let mut tab = watch(&server, &source).await;
    next(&mut tab).await;
    send(&server, &source, "settle history").await;
    until(&mut tab, turn_ended("root")).await;
    ok(&server, "Configure", json!({"conversationId":source,"provider":{"type":"mock","name":"work"},"model":"mock-2","effort":"high"})).await;
    until(&mut tab, |event| {
        let status = &event["agent"]["status"];
        status["provider"] == json!({"type":"mock","name":"work"})
            && status["model"] == "mock-2"
            && status["effort"] == "high"
            && status["contextWindow"] == "256000"
            && status.get("pendingActions").is_none()
    })
    .await;
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(&source, &key)).await;
    let destination = reply["id"].as_str().unwrap();
    let mut fork_tab = watch(&server, destination).await;
    let snapshot = next(&mut fork_tab).await;
    let status = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(status["provider"], json!({"type":"mock","name":"work"}));
    assert_eq!(status["model"], "mock-2");
    assert_eq!(status["effort"], "high");
    assert_eq!(status["cost"]["steps"], 1);
    assert_eq!(status["cost"]["output"], "8");
    assert!(status.get("contextTokens").is_none());
    let path = server.path(destination).unwrap();
    assert!(!path.with_extension("settings.json").exists());
    server.close().await;
    let options = Options::new(
        server.options.listen,
        server.options.cwd.clone(),
        server.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let restarted = Server::new(server.factory.clone(), server.store.clone(), options);
    let mut tab = watch(&restarted, destination).await;
    let snapshot = next(&mut tab).await;
    let status = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(status["provider"], json!({"type":"mock","name":"work"}));
    assert_eq!(status["model"], "mock-2");
    assert_eq!(status["effort"], "high");
    assert_eq!(status["cost"]["steps"], 1);
    assert!(status.get("contextTokens").is_none());
    assert!(!path.with_extension("settings.json").exists());
    assert_root_reply(
        &restarted,
        destination,
        &mut tab,
        "mock/work: source settled",
    )
    .await;
    restarted.close().await;
}

#[tokio::test]
async fn saved_named_source_forks_and_reopens_without_settings_before_its_first_request() {
    let (_dir, server, _) = fixture(json!([{"text":"first fork request"}]));
    let source = "named-saved-source";
    let source_path = server.path(source).unwrap();
    let work = ProviderId::new("mock", "work");
    let mut writer = server
        .store
        .create(
            &source_path,
            &bruh_core::session::Meta {
                provider: work.clone(),
                model: "mock-2".into(),
                cwd: server.options.cwd.display().to_string(),
            },
        )
        .unwrap();
    writer.append(&Item::user("saved named history")).unwrap();
    writer
        .append(&Item::assistant("saved named answer"))
        .unwrap();
    drop(writer);
    assert!(!source_path.with_extension("settings.json").exists());
    let before = std::fs::read(&source_path).unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(source, &key)).await;
    assert!(
        reply["sourceIncarnation"]
            .as_str()
            .unwrap()
            .starts_with("saved-")
    );
    assert!(server.hub.live(source).is_none());
    assert_eq!(std::fs::read(&source_path).unwrap(), before);
    let destination = reply["id"].as_str().unwrap();
    let path = server.path(destination).unwrap();
    assert_eq!(bruh_session_store::load(&path).unwrap().meta.provider, work);
    assert!(!path.with_extension("settings.json").exists());
    let mut tab = watch(&server, destination).await;
    let snapshot = next(&mut tab).await;
    assert_eq!(
        snapshot["snapshot"]["agents"][0]["status"]["provider"],
        json!(work)
    );
    close_tab(tab).await;
    server.close().await;

    let options = Options::new(
        server.options.listen,
        server.options.cwd.clone(),
        server.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let restarted = Server::new(server.factory.clone(), server.store.clone(), options);
    let mut tab = watch(&restarted, destination).await;
    let snapshot = next(&mut tab).await;
    let status = &snapshot["snapshot"]["agents"][0]["status"];
    assert_eq!(status["provider"], json!(work));
    assert_eq!(status["model"], "mock-2");
    context_windows(&mut tab, &snapshot, &[("root", "256000")]).await;
    assert!(!path.with_extension("settings.json").exists());
    assert_root_reply(
        &restarted,
        destination,
        &mut tab,
        "mock/work: first fork request",
    )
    .await;
    restarted.close().await;
}

#[tokio::test]
async fn malformed_fork_cutoff_is_rejected_before_replay_or_writer_adoption() {
    let (_dir, server, _) = fixture(json!([]));
    let source = create(&server).await;
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(&source, &key)).await;
    let destination = reply["id"].as_str().unwrap();
    let path = server.path(destination).unwrap();
    server.close().await;
    let mut metadata = bruh_session_store::fork_metadata(&path).unwrap().unwrap();
    metadata.provenance.record_count = 1;
    std::fs::write(
        path.with_extension("fork.json"),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let options = Options::new(
        server.options.listen,
        server.options.cwd.clone(),
        server.options.directory.clone(),
        TOKEN.into(),
    )
    .unwrap();
    let restarted = Server::new(server.factory.clone(), server.store.clone(), options);
    let error = restarted
        .hub
        .get(&restarted, destination)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("cutoff exceeds"));
    assert!(restarted.hub.live(destination).is_none());
    let (_writer, loaded) = restarted.store.open_and_load(&path).unwrap();
    assert!(loaded.records.is_empty());
    restarted.close().await;
}

#[tokio::test]
async fn saved_fork_loads_read_only_and_foreign_writer_is_explicit_in_use() {
    let (_dir, server, closed) = fixture(json!([]));
    let source = "saved-source";
    let path = server.path(source).unwrap();
    let mut writer = server
        .store
        .create(
            &path,
            &bruh_core::session::Meta {
                provider: ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: server.options.cwd.display().to_string(),
            },
        )
        .unwrap();
    writer
        .append_records(&[bruh_core::session::SessionRecord::Item(Item::ToolCall {
            id: "unanswered".into(),
            name: "sleep".into(),
            args: "{}".into(),
            opaque: None,
        })])
        .unwrap();
    let key = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        rpc(&server, "ForkConversation", fork_request(source, &key))
            .await
            .unwrap_err(),
        "aborted"
    );
    assert!(server.hub.live(source).is_none());
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    drop(writer);
    let before = std::fs::read(&path).unwrap();
    // The failed unpublished key is terminal; this is an explicit new request.
    let key = uuid::Uuid::new_v4().to_string();
    let reply = ok(&server, "ForkConversation", fork_request(source, &key)).await;
    assert!(
        reply["sourceIncarnation"]
            .as_str()
            .unwrap()
            .starts_with("saved-")
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(server.hub.live(source).is_none());
    let destination = reply["id"].as_str().unwrap();
    let mut tab = watch(&server, destination).await;
    let snapshot = next(&mut tab).await;
    assert!(snapshot.to_string().contains("unanswered"));
    assert!(snapshot.to_string().contains("isError"));
    server.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}
