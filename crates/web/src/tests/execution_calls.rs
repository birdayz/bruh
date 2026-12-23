//! ListExecutionCalls: every call a script made, paged from the session's
//! call log (RFC 0036 § Every call, recorded).
use super::*;

/// A script of 150 sleeps with a read of a missing file after every 15th:
/// 160 calls, past the 128 its result itemizes.
fn long_script() -> Value {
    let mut calls = Vec::new();
    for n in 0..150 {
        calls.push(json!(["sleep", {"ms": 0}]));
        if n % 15 == 14 {
            calls.push(json!(["read", {"path": format!("missing-{n}.txt")}]));
        }
    }
    json!({ "calls": calls })
}

async fn page(server: &Arc<Server>, request: Value) -> Result<Value, String> {
    rpc(server, "ListExecutionCalls", request).await
}

fn ordinals(page: &Value) -> Vec<u64> {
    page["calls"]
        .as_array()
        .map(|calls| {
            calls
                .iter()
                .map(|c| c["ordinal"].as_u64().unwrap_or(0))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_long_script_pages_every_call_in_order_by_group_in_forks_until_its_log_is_gone() {
    let (dir, server, _) = fixture_with(
        json!([
            {"calls":[{"id":"s1","name":"script","args":long_script().to_string()}]},
            {"text":"done"},
            // A later script under the same call id, as a provider that
            // repeats ids would give it.
            {"calls":[{"id":"s1","name":"script","args":json!({"calls":[["sleep",{"ms":0}],["sleep",{"ms":0}]]}).to_string()}]},
            {"text":"again"}
        ]),
        true,
    );
    let id = create(&server).await;
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "go").await;
    until(&mut tab, turn_ended("root")).await;

    // Every call, itemized or not, in order, a page at a time; the host
    // clamps what it is asked for.
    let mut seen = Vec::new();
    loop {
        let reply = page(
            &server,
            json!({"conversationId": id, "callId": "s1", "offset": seen.len(), "limit": 1000, "expectedTotal": 160}),
        )
        .await
        .unwrap();
        assert_eq!(reply["total"], 160, "{reply}");
        let got = ordinals(&reply);
        assert!(got.len() <= 200);
        if got.is_empty() {
            break;
        }
        if seen.is_empty() {
            let first = &reply["calls"][0];
            assert_eq!(first["name"], "sleep");
            assert_eq!(first["arguments"], r#"{"ms":0}"#);
            assert_eq!(first["result"], "\"slept 0ms\"");
        }
        seen.extend(got);
    }
    assert_eq!(seen, (0..160).collect::<Vec<_>>());
    let small = page(
        &server,
        json!({"conversationId": id, "callId": "s1", "offset": 150, "limit": 4}),
    )
    .await
    .unwrap();
    assert_eq!(ordinals(&small), [150, 151, 152, 153]);

    // One group's calls: the reads, or one tool's.
    let reads = page(
        &server,
        json!({"conversationId": id, "callId": "s1", "kind": "KIND_EXPLORE", "offset": 8}),
    )
    .await
    .unwrap();
    assert_eq!(reads["total"], 10);
    assert_eq!(ordinals(&reads), [143, 159]);
    assert!(
        reads["calls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] == "read" && c["isError"] == true)
    );
    let sleeps = page(
        &server,
        json!({"conversationId": id, "callId": "s1", "kind": "KIND_TOOL", "name": "sleep", "limit": 1}),
    )
    .await
    .unwrap();
    assert_eq!(sleeps["total"], 150);
    let others = page(
        &server,
        json!({"conversationId": id, "callId": "s1", "kind": "KIND_TOOL", "name": "bash"}),
    )
    .await
    .unwrap();
    // JSON leaves out a zero.
    assert!(
        others.get("total").is_none() && others.get("calls").is_none(),
        "{others}"
    );

    // What it does not have is NOT_FOUND.
    let missing = |request: Value| {
        let server = server.clone();
        async move { page(&server, request).await.unwrap_err() }
    };
    assert_eq!(
        missing(json!({"conversationId": id, "callId": "never"})).await,
        "not_found"
    );
    assert_eq!(
        missing(json!({"conversationId": "nobody", "callId": "s1"})).await,
        "not_found"
    );
    assert_eq!(
        missing(json!({"conversationId": id, "agent": "ghost", "callId": "s1"})).await,
        "not_found"
    );
    assert_eq!(
        page(&server, json!({"conversationId": id, "callId": ""}))
            .await
            .unwrap_err(),
        "invalid_argument"
    );

    // A fork pages the calls of the scripts it copied.
    let fork = ok(
        &server,
        "ForkConversation",
        json!({"sourceConversationId": id, "idempotencyKey": uuid::Uuid::new_v4().to_string()}),
    )
    .await;
    let fork = fork["id"].as_str().unwrap().to_owned();
    let forked = page(
        &server,
        json!({"conversationId": fork, "callId": "s1", "offset": 159}),
    )
    .await
    .unwrap();
    assert_eq!(forked["total"], 160);
    assert_eq!(ordinals(&forked), [159]);

    // The same call id again (some providers repeat ids): the log now holds
    // the later script, so the earlier one's card, which knows it made 160
    // calls, is refused rather than shown the later one's.
    send(&server, &id, "again").await;
    until(&mut tab, turn_ended("root")).await;
    assert_eq!(
        page(
            &server,
            json!({"conversationId": id, "callId": "s1", "offset": 128, "expectedTotal": 160})
        )
        .await
        .unwrap_err(),
        "failed_precondition"
    );
    let later = page(
        &server,
        json!({"conversationId": id, "callId": "s1", "expectedTotal": 2}),
    )
    .await
    .unwrap();
    assert_eq!(later["total"], 2);

    // A journal whose log is gone keeps the journal and loses the calls.
    let fork_journal = server.path(&fork).unwrap();
    bruh_session_store::remove_calls(&fork_journal).unwrap();
    assert_eq!(
        missing(json!({"conversationId": fork, "callId": "s1"})).await,
        "not_found"
    );

    // A deleted session has neither.
    server.close().await;
    let journal = server.path(&id).unwrap();
    assert!(journal.with_extension("calls").is_dir());
    std::fs::remove_file(&journal).unwrap();
    bruh_session_store::remove_calls(&journal).unwrap();
    assert_eq!(
        missing(json!({"conversationId": id, "callId": "s1"})).await,
        "not_found"
    );
    drop(dir);
}

#[tokio::test]
async fn a_sub_agents_script_pages_from_its_own_journal_even_once_it_is_deleted() {
    let spawn = json!({"op": "agents.spawn", "args": {"name": "helper", "task": "work"}});
    let (_dir, server, _) = fixture_with(
        json!([
            {"calls":[{"id":"c1","name":"script","args":spawn.to_string()}]},
            {"agent":"helper","calls":[{"id":"h1","name":"script","args":long_script().to_string()}]},
            {"agent":"helper","text":"done"},
            {"text":"spawned"}
        ]),
        true,
    );
    let id = create(&server).await;
    send(&server, &id, "get a helper").await;
    let request = json!({"conversationId": id, "agent": "helper", "callId": "h1", "offset": 150});
    let mut reply = Err(String::new());
    for _ in 0..500 {
        reply = page(&server, request.clone()).await;
        if reply.as_ref().is_ok_and(|reply| reply["total"] == 160) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let reply = reply.unwrap();
    assert_eq!(reply["total"], 160, "{reply}");
    assert_eq!(ordinals(&reply), (150..160).collect::<Vec<_>>());
    // Its calls are the helper's, not the root's.
    assert_eq!(
        page(&server, json!({"conversationId": id, "callId": "h1"}))
            .await
            .unwrap_err(),
        "not_found"
    );
    // Deleted, its journal stays, and so do its calls.
    ok(
        &server,
        "DeleteAgent",
        json!({"conversationId": id, "agent": "helper"}),
    )
    .await;
    let reply = page(&server, request).await.unwrap();
    assert_eq!(reply["total"], 160);
    server.close().await;
}
