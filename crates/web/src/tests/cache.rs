use super::*;

#[tokio::test]
async fn watch_resumes_a_cached_interval_without_duplicates_then_falls_back_after_reopen() {
    let (_dir, server, _) = fixture(json!([{"text":"first answer"}, {"text":"second answer"}]));
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "first question").await;
    until(&mut tab, turn_ended("root")).await;
    let mut fresh = watch(&server, &id).await;
    let snapshot = next(&mut fresh).await;
    let cached = &snapshot["snapshot"]["agents"][0];
    let cache = json!({
        "agent":"root", "epoch":cached["transcriptEpoch"],
        "revision":cached.get("transcriptRevision").cloned().unwrap_or(json!("0")),
        "start":"0", "end":"2"
    });
    send(&server, &id, "second question").await;
    let seen = until(&mut tab, turn_ended("root")).await;
    for update in &seen {
        if update["agent"].get("entry").is_some() {
            assert_eq!(update["agent"]["transcriptRevision"], "0");
        } else {
            assert!(update["agent"].get("transcriptRevision").is_none());
        }
    }
    let mut resumed = watch_message(
        &server,
        json!({"conversationId":id, "transcriptCache":[cache.clone()]}),
    )
    .await;
    let snapshot = next(&mut resumed).await;
    let root = &snapshot["snapshot"]["agents"][0];
    assert_eq!(root["transcriptResumed"], true);
    assert_eq!(root["transcriptStart"], "2");
    assert_eq!(root["transcript"], json!(entries(&seen, "root")));
    assert_eq!(root["lastPrompt"]["text"], "second question");
    assert_eq!(root["status"]["state"], "AGENT_STATE_IDLE");
    assert!(root.get("streamingText").is_none());
    assert!(root.get("streamingReasoning").is_none());
    assert!(root.get("delivery").is_some());

    let mut current = cache.clone();
    current["end"] = json!("4");
    let mut complete = watch_message(
        &server,
        json!({"conversationId":id, "transcriptCache":[current.clone()]}),
    )
    .await;
    let snapshot = next(&mut complete).await;
    let root = &snapshot["snapshot"]["agents"][0];
    assert_eq!(root["transcriptResumed"], true);
    assert_eq!(root["transcriptStart"], "4");
    assert!(
        root.get("transcript")
            .is_none_or(|entries| entries.as_array().unwrap().is_empty())
    );

    for mut tab in [tab, fresh, resumed, complete] {
        tab.reader.abort();
        let _ = (&mut tab.reader).await;
    }
    server.hub.reap(Duration::ZERO).await;
    assert!(server.hub.live(&id).is_none());
    let mut reopened = watch_message(
        &server,
        json!({"conversationId":id, "transcriptCache":[current]}),
    )
    .await;
    let snapshot = next(&mut reopened).await;
    let root = &snapshot["snapshot"]["agents"][0];
    assert_ne!(root["transcriptEpoch"], cache["epoch"]);
    assert_ne!(root["transcriptResumed"], true);
    assert_eq!(root["transcript"].as_array().unwrap().len(), 4);
    server.close().await;
}

#[tokio::test]
async fn watch_bounds_cursor_admission_and_ignores_unknown_agents() {
    let (_dir, server, _) = fixture(json!([]));
    let id = create(&server).await;
    for cursors in [
        json!(
            (0..257)
                .map(|n| json!({"agent":format!("agent-{n}")}))
                .collect::<Vec<_>>()
        ),
        json!([{"agent":"root"}, {"agent":"root"}]),
        json!([{"agent":"x".repeat(65)}]),
        json!([{"agent":"é".repeat(33)}]),
    ] {
        let mut tab = watch_message(
            &server,
            json!({"conversationId":id, "transcriptCache":cursors}),
        )
        .await;
        assert_eq!(
            next(&mut tab).await["streamError"]["code"],
            "invalid_argument"
        );
    }
    let cursors = (0..256)
        .map(|n| json!({"agent":format!("agent-{n}")}))
        .collect::<Vec<_>>();
    let mut tab = watch_message(
        &server,
        json!({"conversationId":id, "transcriptCache":cursors}),
    )
    .await;
    let snapshot = next(&mut tab).await;
    assert_eq!(snapshot["snapshot"]["agents"].as_array().unwrap().len(), 1);
    assert_ne!(snapshot["snapshot"]["agents"][0]["transcriptResumed"], true);
    server.close().await;
}
