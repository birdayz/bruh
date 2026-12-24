//! The in-memory channel an embedded host serves its terminal on (RFC 0037):
//! the socket's `BruhService`, HTTP/2 gRPC framing and all, without a socket.
use super::*;
use crate::proto::bruh::web::v1 as pb;
use pb::__buffa::oneof::{agent_update::Change, watch_response::Update};

/// The text of an assistant message entry.
fn said(entry: &pb::Entry) -> Option<String> {
    let entry = serde_json::to_value(entry).unwrap();
    (entry["message"]["role"] == "ROLE_ASSISTANT").then(|| {
        entry["message"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    })
}

/// What a watcher has been shown of the answer after `message`: its deltas,
/// restarted from what a replacement snapshot carries. `Some` once settled.
fn shown(text: &mut String, message: &pb::WatchResponse, answer: &str) -> Option<String> {
    match &message.update {
        Some(Update::Snapshot(snapshot)) => {
            let root = &snapshot.agents[0];
            if root.streaming_text.is_empty() {
                // Settled while the watcher was behind: the entry says it all.
                if let Some(answer) = root.transcript.last().and_then(said) {
                    *text = answer.clone();
                    return Some(answer);
                }
            }
            *text = root.streaming_text.clone();
        }
        Some(Update::Agent(agent)) => match &agent.change {
            Some(Change::Delta(delta)) => {
                // Each delta continues exactly where the last left off: a
                // skipped update would be drawn as text that never was.
                assert!(
                    answer[text.len()..].starts_with(delta.text.as_str()),
                    "a delta skipped ahead at {} with no snapshot between",
                    text.len()
                );
                text.push_str(&delta.text);
            }
            Some(Change::Entry(entry)) => return said(entry).map(|_| text.clone()),
            _ => {}
        },
        _ => {}
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_that_falls_behind_gets_a_snapshot_never_a_gap() {
    // A watcher that stops reading falls behind only once its stream stalls:
    // until then the server keeps draining the conversation's updates into
    // the transport. That takes more than every buffer between the two can
    // hold: hyper's client stream window (2 MiB), the server's send buffer
    // (400 KiB) and the in-memory pipe. A 200 000-character answer fit in
    // them, so whether the watcher lagged was a race between the mock
    // streaming and the server encoding, which the encoder won on a busy or
    // single-core machine (CI, `taskset -c 0`).
    const BUFFERED: usize = 2 * 1024 * 1024 + 400 * 1024 + crate::socket::IN_MEMORY_BUFFER;
    let len = 2 * BUFFERED;
    // Small enough deltas that what is still to come once the stream has
    // stalled is far more than the conversation keeps for a slow watcher.
    let chunk = 128;
    assert!((len - BUFFERED) / chunk > 4 * crate::conversation::BACKLOG);
    let text: String = (0..len)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect();
    // Whether a stalled stream resumes inside a blocking read or a
    // non-blocking one is a race; rounds make both likely.
    let steps: Vec<Value> = (0..8)
        .map(|_| json!({ "text": text, "chunk": chunk }))
        .collect();
    let (_dir, server, _) = fixture(Value::Array(steps));
    let client = server.embedded().client();
    for _ in 0..8 {
        stall_and_resume(&server, &client, &text).await;
    }
    server.close().await;
}

/// One answer streamed to a watcher that stops reading until it has
/// finished, which then reads it all: shown whole, through a snapshot.
async fn stall_and_resume(
    server: &Arc<Server>,
    client: &crate::connect::bruh::web::v1::BruhServiceClient<crate::socket::Transport>,
    text: &str,
) {
    let id = client
        .create_conversation(pb::CreateConversationRequest::default())
        .await
        .unwrap()
        .into_owned()
        .id;
    let mut stream = client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    loop {
        let message: pb::WatchResponse =
            stream.message().await.unwrap().unwrap().to_owned_message();
        if matches!(message.update, Some(Update::Snapshot(_))) {
            break;
        }
    }
    client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "Say it".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    // Not reading: flow control stops the stream, and the conversation's
    // backlog overflows behind it.
    let conversation = server.hub.live(&id).unwrap();
    tokio::time::timeout(Duration::from_secs(60), async {
        while conversation.watch().0.agents[0]
            .transcript
            .last()
            .and_then(said)
            .is_none_or(|answer| answer != text)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn never finished");
    let mut seen = String::new();
    let mut snapshots = 0;
    loop {
        let message: pb::WatchResponse =
            tokio::time::timeout(Duration::from_secs(30), stream.message())
                .await
                .expect("the stream went quiet")
                .unwrap()
                .expect("the stream ended")
                .to_owned_message();
        if matches!(message.update, Some(Update::Snapshot(_))) {
            snapshots += 1;
        }
        if let Some(settled) = shown(&mut seen, &message, text) {
            assert_eq!(
                settled, text,
                "streamed text lost or repeated across the lag"
            );
            break;
        }
    }
    assert!(snapshots > 0, "the watcher never fell behind");
}

/// A terminal's stream gathers streamed text as a browser's does, and a
/// gathered delta carries its last part's sequence: the terminal holds
/// updates by sequence, so the next one numbers past every part.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_gets_streamed_text_gathered_under_its_last_parts_sequence() {
    let text = "Streamed to a terminal one character at a time. ".repeat(10);
    let (_dir, server, _) = fixture(json!([{ "text": text, "chunk": 1 }]));
    let client = server.embedded().client();
    let id = client
        .create_conversation(pb::CreateConversationRequest::default())
        .await
        .unwrap()
        .into_owned()
        .id;
    let mut stream = client
        .watch(pb::WatchRequest {
            conversation_id: id.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut last = loop {
        let message: pb::WatchResponse =
            stream.message().await.unwrap().unwrap().to_owned_message();
        if let Some(Update::Snapshot(snapshot)) = &message.update {
            break snapshot.seq.unwrap_or_default();
        }
    };
    client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "Say it".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let (mut seen, mut messages) = (String::new(), 0);
    loop {
        let message: pb::WatchResponse =
            tokio::time::timeout(Duration::from_secs(30), stream.message())
                .await
                .expect("the stream went quiet")
                .unwrap()
                .expect("the stream ended")
                .to_owned_message();
        if message.seq == 0 {
            continue;
        }
        if let Some(Update::Agent(agent)) = &message.update {
            match &agent.change {
                Some(Change::Delta(delta)) => {
                    // One update per character, and the gathered one numbered
                    // by the last of them.
                    assert_eq!(
                        message.seq - last,
                        delta.text.chars().count() as u64,
                        "a gathered delta's sequence is its last part's"
                    );
                    seen.push_str(&delta.text);
                    messages += 1;
                }
                Some(Change::Entry(entry)) if said(entry).is_some() => break,
                _ => {}
            }
        }
        last = message.seq;
    }
    assert_eq!(seen, text, "nothing lost, reordered or repeated");
    assert!(
        messages < text.chars().count() / 4,
        "{messages} messages for {} deltas",
        text.chars().count()
    );
    server.close().await;
}
