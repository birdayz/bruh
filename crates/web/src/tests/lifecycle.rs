//! Closing a conversation ends everything it started: the root's background
//! work, its agents, and their background work — gracefully, then for good.
use super::*;
use bruh_core::process::group_exists;
use std::path::Path;
use std::time::{Duration, Instant};

/// A background bash call whose group records its id, and whose TERM trap
/// leaves proof that it was asked to stop before it was killed.
fn background(id: &str, markers: &Path) -> Value {
    let pgid = markers.join(format!("{id}.pgid"));
    let termed = markers.join(format!("{id}.termed"));
    let command = format!(
        "trap 'touch \"{}\"; exit 143' TERM; sleep 300 & echo $$ > \"{p}.tmp\"; mv \"{p}.tmp\" \"{p}\"; wait",
        termed.display(),
        p = pgid.display(),
    );
    json!({
        "id": id,
        "name": "bash",
        "args": json!({ "command": command, "background": true }).to_string(),
    })
}

async fn group_of(markers: &Path, id: &str) -> i32 {
    let path = markers.join(format!("{id}.pgid"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(Instant::now() < deadline, "{id} never started");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::read_to_string(path)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_conversation_terminates_the_roots_and_its_agents_processes() {
    let markers = tempfile::tempdir().unwrap();
    let create = json!({ "op": "agents.spawn", "args": { "name": "helper", "task": "start it" } })
        .to_string();
    let (_dir, server, closed) = fixture_with(
        json!([
            {"calls":[
                {"id":"c1","name":"script","args":create},
                background("root-bash", markers.path()),
            ]},
            {"agent":"helper","calls":[background("helper-bash", markers.path())]},
            {"agent":"helper","text":"started"},
            {"text":"delegated"},
            {"text":"noted"},
        ]),
        true,
    );
    let id = super::create(&server).await;
    send(&server, &id, "start everything").await;
    let root = group_of(markers.path(), "root-bash").await;
    let helper = group_of(markers.path(), "helper-bash").await;
    assert!(group_exists(root) && group_exists(helper));
    let conversation = server.hub.live(&id).unwrap();
    let agents = conversation.agents().unwrap().clone();
    assert!(agents.entry("helper").is_some());

    let started = Instant::now();
    server.close().await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    for (name, pgid) in [("root-bash", root), ("helper-bash", helper)] {
        assert!(!group_exists(pgid), "{name} survived the close");
        assert!(
            markers.path().join(format!("{name}.termed")).exists(),
            "{name} was killed without being asked to stop"
        );
    }
    assert!(
        agents.entries().is_empty(),
        "the helper outlived its conversation"
    );
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn closing_a_conversation_ends_watch_refuses_dead_inbox_writes_and_reap_respects_leases() {
    let (_dir, server, closed) = fixture(json!([]));
    let id = super::create(&server).await;

    // A request lease pins the conversation against idle reaping.
    let lease = server.hub.acquire(&server, &id).await.unwrap();
    server.hub.reap(Duration::ZERO).await;
    assert!(server.hub.live(&id).is_some());
    assert_eq!(closed.load(Ordering::SeqCst), 0);
    drop(lease);

    // Watch ends promptly when the conversation closes rather than hanging on heartbeats.
    let mut tab = watch(&server, &id).await;
    next(&mut tab).await;
    send(&server, &id, "persist journal").await;
    until(&mut tab, turn_ended("root")).await;
    let conversation = server.hub.live(&id).unwrap();
    conversation.close().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let ended = tokio::time::timeout(Duration::from_secs(3), async {
        while tab.rx.recv().await.is_some() {}
    })
    .await;
    assert!(
        ended.is_ok(),
        "watch stream did not end on conversation close"
    );

    // A closed conversation refuses sends and queued actions.
    assert!(
        conversation
            .send("", "lost message".into(), false)
            .await
            .is_err()
    );
    assert!(
        conversation
            .queue(bruh_core::action::Action::Compact, None)
            .is_err()
    );
    assert!(conversation.compact().is_err());

    // Acquiring after close reopens a fresh live instance instead of returning the dead one.
    let reopened = server.hub.acquire(&server, &id).await.unwrap();
    assert!(!reopened.is_closing());
    drop(reopened);

    server.close().await;
}
