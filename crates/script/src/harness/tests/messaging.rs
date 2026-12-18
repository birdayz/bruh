use super::*;
use bruh_core::messaging::{Identity, Kind};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

#[derive(Clone)]
struct Messenger {
    sent: Arc<Mutex<Vec<(String, String, bool)>>>,
    valid: Arc<AtomicBool>,
    status: Arc<Mutex<OutcomeStatus>>,
    text: Arc<Mutex<String>>,
    held: Arc<AtomicBool>,
    release: Arc<Notify>,
    /// The error the next wait fails with, after its request was sent.
    wait_error: Arc<Mutex<Option<String>>>,
}

impl Default for Messenger {
    fn default() -> Self {
        Self {
            sent: Arc::default(),
            valid: Arc::new(AtomicBool::new(true)),
            status: Arc::new(Mutex::new(OutcomeStatus::Completed)),
            text: Arc::new(Mutex::new("final reply".into())),
            held: Arc::new(AtomicBool::new(false)),
            release: Arc::new(Notify::new()),
            wait_error: Arc::default(),
        }
    }
}

fn receipt(request: bool) -> Receipt {
    Receipt {
        request_id: if request { "request-1" } else { "note-1" }.into(),
        recipient: Identity {
            owner: "private-owner".into(),
            generation: 41,
            session: Some(PathBuf::from("/private/recipient.jsonl")),
        },
        kind: if request { Kind::Request } else { Kind::Note },
    }
}

#[async_trait]
impl SessionMessenger for Messenger {
    fn snapshot(&self) -> Option<Arc<dyn SessionMessenger>> {
        self.valid
            .load(Ordering::SeqCst)
            .then(|| Arc::new(self.clone()) as Arc<dyn SessionMessenger>)
    }

    async fn send(&self, target: &str, message: &str, request: bool) -> Result<Receipt, String> {
        if !self.valid.load(Ordering::SeqCst) {
            return Err("source session changed".into());
        }
        self.sent
            .lock()
            .unwrap()
            .push((target.into(), message.into(), request));
        Ok(receipt(request))
    }

    async fn wait(&self, request_id: &str) -> Result<Outcome, String> {
        if let Some(error) = self.wait_error.lock().unwrap().take() {
            return Err(error);
        }
        if !self.valid.load(Ordering::SeqCst) {
            return Err("source session changed".into());
        }
        if request_id != "request-1" || !self.sent.lock().unwrap().iter().any(|row| row.2) {
            return Err("request not authorized to this source".into());
        }
        if self.held.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        Ok(Outcome {
            receipt: receipt(true),
            status: *self.status.lock().unwrap(),
            text: self.text.lock().unwrap().clone(),
        })
    }
}

async fn target(h: &HarnessHost) -> Value {
    h.call("sessions.search", json!({"limit":1})).await.unwrap()["sessions"][0]["id"].clone()
}

fn messaging_host(messenger: Arc<Messenger>) -> HarnessHost {
    host(Some(Arc::new(Store))).with_messenger(messenger)
}

#[tokio::test]
async fn read_authority_does_not_grant_messaging() {
    let h = host(Some(Arc::new(Store)));
    assert!(h.operations().iter().any(|op| op.name == "sessions.search"));
    for name in ["sessions.send", "sessions.ask", "sessions.wait"] {
        assert!(!h.operations().iter().any(|op| op.name == name));
        assert!(h.call(name, json!({})).await.is_err());
    }
}

#[tokio::test]
async fn note_default_and_explicit_request_use_only_authorized_catalog_targets() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    let note = h
        .call("sessions.send", json!({"id":id,"message":"note"}))
        .await
        .unwrap();
    assert_eq!(
        note,
        json!({"requestId":"note-1","kind":"note","status":"queued"})
    );
    let request = h
        .call(
            "sessions.send",
            json!({"id":id,"message":"request","request":true}),
        )
        .await
        .unwrap();
    assert_eq!(
        request,
        json!({"requestId":"request-1","kind":"request","status":"queued"})
    );
    assert_eq!(
        *messenger.sent.lock().unwrap(),
        vec![
            ("/authorized/1".into(), "note".into(), false),
            ("/authorized/1".into(), "request".into(), true),
        ]
    );
    assert!(!request.to_string().contains("private"));
    assert!(
        h.call(
            "sessions.send",
            json!({"id":"/unauthorized/path","message":"no"})
        )
        .await
        .unwrap_err()
        .contains("authorized session id")
    );
    assert_eq!(messenger.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn ask_and_reconnected_wait_return_the_same_correlated_reply() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    let answer = h
        .call("sessions.ask", json!({"id":id,"message":"question"}))
        .await
        .unwrap();
    assert_eq!(
        answer,
        json!({"requestId":"request-1","status":"completed","text":"final reply","truncated":false})
    );
    let later = h
        .call("sessions.wait", json!({"requestId":"request-1"}))
        .await
        .unwrap();
    assert_eq!(later, answer);
    assert_eq!(messenger.sent.lock().unwrap().len(), 1);
    assert!(
        h.call("sessions.wait", json!({"requestId":"note-1"}))
            .await
            .is_err()
    );
    assert!(
        h.call(
            "sessions.wait",
            json!({"requestId":"another-senders-receipt"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn messaging_validates_inputs_and_never_accepts_sender_or_raw_path_fields() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    for args in [
        json!({"id":id,"message":""}),
        json!({"id":id,"message":"x".repeat(65537)}),
        json!({"id":id,"message":"hello","source":"human"}),
        json!({"id":id,"message":"hello","sender":"root"}),
        json!({"id":id,"message":"hello","path":"/other"}),
        json!({"id":id,"message":"hello","request":"true"}),
    ] {
        assert!(h.call("sessions.send", args).await.is_err());
    }
    assert!(messenger.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_message_limit_counts_unicode_characters_before_messaging() {
    for name in ["sessions.send", "sessions.ask"] {
        let messenger = Arc::new(Messenger::default());
        let h = messaging_host(messenger.clone());
        let id = target(&h).await;
        let message = "🦀".repeat(65_536);
        h.call(name, json!({"id":id,"message":message}))
            .await
            .unwrap();
        assert_eq!(
            *messenger.sent.lock().unwrap(),
            vec![(
                "/authorized/1".into(),
                message.clone(),
                name == "sessions.ask"
            )]
        );
        let error = h
            .call(name, json!({"id":id,"message":format!("{message}x")}))
            .await
            .unwrap_err();
        assert!(error.contains("(schema /properties/message/maxLength)"));
        assert_eq!(messenger.sent.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn stale_harness_and_revoked_source_grants_cannot_send() {
    let messenger = Arc::new(Messenger::default());
    let mut h = messaging_host(messenger.clone());
    let id = target(&h).await;
    h.generation += 1;
    assert!(
        h.call("sessions.send", json!({"id":id,"message":"no"}))
            .await
            .unwrap_err()
            .contains("session changed")
    );
    assert!(messenger.sent.lock().unwrap().is_empty());
    h.generation -= 1;
    messenger.valid.store(false, Ordering::SeqCst);
    assert!(
        h.call("sessions.ask", json!({"id":id,"message":"no"}))
            .await
            .unwrap_err()
            .contains("source session changed")
    );
    assert!(messenger.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn snapshots_preserve_explicit_messaging_grants() {
    let h = messaging_host(Arc::new(Messenger::default()));
    let snapshot = h.snapshot().unwrap();
    assert!(
        snapshot
            .operations()
            .iter()
            .any(|op| op.name == "sessions.send")
    );
    assert!(
        snapshot
            .operations()
            .iter()
            .any(|op| op.name == "sessions.wait")
    );
}

#[tokio::test]
async fn snapshots_remove_revoked_messaging_grants_without_losing_catalog_access() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let captured = h.snapshot().unwrap();
    messenger.valid.store(false, Ordering::SeqCst);
    for snapshot in [h.snapshot().unwrap(), captured.snapshot().unwrap()] {
        let operations = snapshot.operations();
        assert!(operations.iter().any(|op| op.name == "sessions.search"));
        for name in ["sessions.send", "sessions.ask", "sessions.wait"] {
            assert!(!operations.iter().any(|op| op.name == name));
            assert!(snapshot.call(name, json!({})).await.is_err());
        }
    }
    assert!(messenger.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn stopped_failed_and_discarded_requests_reject_with_partial_final_text() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    h.call(
        "sessions.send",
        json!({"id":id,"message":"question","request":true}),
    )
    .await
    .unwrap();
    for (status, expected) in [
        (OutcomeStatus::Stopped, "stopped"),
        (OutcomeStatus::Failed, "failed"),
        (OutcomeStatus::Discarded, "discarded"),
        (OutcomeStatus::Interrupted, "interrupted"),
    ] {
        *messenger.status.lock().unwrap() = status;
        *messenger.text.lock().unwrap() = "partial final answer".into();
        let error = h
            .call("sessions.wait", json!({"requestId":"request-1"}))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            format!("session request request-1 {expected}\npartial final answer")
        );
    }
}

#[tokio::test]
async fn large_unicode_replies_are_explicitly_truncated_inside_the_output_bound() {
    let messenger = Arc::new(Messenger::default());
    *messenger.text.lock().unwrap() = "🦀\u{0001}".repeat(20000);
    let h = messaging_host(messenger);
    let id = target(&h).await;
    let result = h
        .call("sessions.ask", json!({"id":id,"message":"question"}))
        .await
        .unwrap();
    assert_eq!(result["truncated"], true);
    let expected = "🦀\u{0001}".repeat(1_638);
    assert_eq!(expected.len(), 8 * 1024 - 2);
    assert_eq!(result["text"].as_str().unwrap(), expected.as_str());
    assert!(result.to_string().len() <= 64 * 1024);
    assert!(!result.to_string().contains("/private"));
}

#[tokio::test]
async fn reply_at_eight_kib_survives_script_harness_without_truncation() {
    let messenger = Arc::new(Messenger::default());
    let reply = "\u{0001}".repeat(8 * 1024);
    *messenger.text.lock().unwrap() = reply.clone();
    let h = messaging_host(messenger);
    let id = target(&h).await;
    let result = h
        .call("sessions.ask", json!({"id":id,"message":"question"}))
        .await
        .unwrap();
    assert!(result.to_string().len() <= 64 * 1024);
    assert_eq!(
        result,
        json!({"requestId":"request-1","status":"completed","text":reply,"truncated":false})
    );
}

#[tokio::test]
async fn dropping_a_wait_does_not_withdraw_the_queued_request() {
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    h.call(
        "sessions.send",
        json!({"id":id,"message":"question","request":true}),
    )
    .await
    .unwrap();
    messenger.held.store(true, Ordering::SeqCst);
    let mut wait = Box::pin(h.call("sessions.wait", json!({"requestId":"request-1"})));
    assert!(
        std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(wait.as_mut(), cx))
        })
        .await
        .is_pending()
    );
    drop(wait);
    assert_eq!(messenger.sent.lock().unwrap().len(), 1);
    messenger.held.store(false, Ordering::SeqCst);
    assert_eq!(
        h.call("sessions.wait", json!({"requestId":"request-1"}))
            .await
            .unwrap()["text"],
        "final reply"
    );
}

#[tokio::test]
async fn native_typescript_messaging_uses_the_declared_async_operations() {
    let messenger = Arc::new(Messenger::default());
    let h = Arc::new(messaging_host(messenger));
    let execution = crate::execute(
        "const page=await sessions.search({limit:1}); const id=page.sessions[0].id; const note=await sessions.send({id,message:'FYI'}); const receipt=await sessions.send({id,message:'question',request:true}); const reply=await sessions.wait({requestId:receipt.requestId}); const answer=await sessions.ask({id,message:'follow-up'}); return {note,reply,answer};",
        h,
        crate::Limits::default(),
    ).await.unwrap();
    assert_eq!(execution.value["note"]["kind"], "note");
    assert_eq!(execution.value["reply"]["text"], "final reply");
    assert_eq!(execution.value["answer"]["text"], "final reply");
}

/// What a send or an ask did shows as the message it sent: to the session by
/// its id and the title the catalog listed it with; a note as queued, a
/// request with its receipt's id, and an ask with the answer or why there is
/// none, even when the call fails.
#[tokio::test]
async fn sends_and_asks_report_the_message_they_sent() {
    use bruh_core::tool::{MessageKind, MessageOutcome, MessageTarget};
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    let to = MessageTarget::Session {
        id: id.as_str().unwrap().into(),
        title: "session 1".into(),
    };
    let sent = |effects: Vec<HostEffect>| match effects.as_slice() {
        [HostEffect::Message(sent)] => sent.clone(),
        other => panic!("{other:?}"),
    };

    let (note, effects) = h
        .call_with_effects("sessions.send", json!({"id":id,"message":"note"}))
        .await;
    note.unwrap();
    let note = sent(effects);
    assert_eq!(
        (
            &note.to,
            note.kind,
            note.request.as_str(),
            note.body.as_str()
        ),
        (&to, MessageKind::Note, "", "note")
    );
    assert!(!note.awaited && note.outcome.is_none());

    let (answer, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"question?"}))
        .await;
    assert_eq!(answer.unwrap()["text"], "final reply");
    let asked = sent(effects);
    assert_eq!(
        (
            asked.kind,
            asked.request.as_str(),
            asked.bytes,
            asked.awaited
        ),
        (MessageKind::Request, "request-1", 9, true)
    );
    assert_eq!(asked.outcome, Some(MessageOutcome::answer("final reply")));

    *messenger.status.lock().unwrap() = OutcomeStatus::Failed;
    let (failed, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"again?"}))
        .await;
    let error = failed.unwrap_err();
    assert_eq!(sent(effects).outcome, Some(MessageOutcome::Failure(error)));

    // Stopped with nothing said: the request and how it ended, no more.
    *messenger.status.lock().unwrap() = OutcomeStatus::Stopped;
    *messenger.text.lock().unwrap() = String::new();
    let (stopped, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"quiet?"}))
        .await;
    assert_eq!(stopped.unwrap_err(), "session request request-1 stopped");
    assert_eq!(
        sent(effects).outcome,
        Some(MessageOutcome::Failure(
            "session request request-1 stopped".into()
        ))
    );

    // The wait itself fails after the request was sent: still shown, with why.
    *messenger.wait_error.lock().unwrap() = Some("owner lost; outcome uncertain".into());
    let (lost, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"lost?"}))
        .await;
    assert_eq!(lost.unwrap_err(), "owner lost; outcome uncertain");
    let lost = sent(effects);
    assert_eq!(
        (lost.request.as_str(), lost.body.as_str(), lost.awaited),
        ("request-1", "lost?", true)
    );
    assert_eq!(
        lost.outcome,
        Some(MessageOutcome::Failure(
            "owner lost; outcome uncertain".into()
        ))
    );

    // An id from an earlier execution, looked up cold: the title comes with it.
    let cold = messaging_host(messenger.clone());
    let (note, effects) = cold
        .call_with_effects("sessions.send", json!({"id":id,"message":"cold"}))
        .await;
    note.unwrap();
    assert_eq!(sent(effects).to, to);

    // Refused before anything was sent: nothing to show.
    let (refused, effects) = h
        .call_with_effects(
            "sessions.send",
            json!({"id":"s000000000000","message":"no"}),
        )
        .await;
    assert!(refused.is_err());
    assert!(effects.is_empty());
}

/// A long answer and a long failure: the model's text is bounded on its own,
/// the card keeps 8 KiB with the whole size, or says how much is missing.
#[tokio::test]
async fn long_outcomes_keep_their_size_on_the_card() {
    use bruh_core::tool::MessageOutcome;
    let messenger = Arc::new(Messenger::default());
    let h = messaging_host(messenger.clone());
    let id = target(&h).await;
    let long = "ä".repeat(40_000);
    *messenger.text.lock().unwrap() = long.clone();
    let (answer, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"long?"}))
        .await;
    assert_eq!(answer.unwrap()["truncated"], true);
    let [HostEffect::Message(sent)] = effects.as_slice() else {
        panic!("{effects:?}")
    };
    let Some(MessageOutcome::Answer { text, bytes }) = &sent.outcome else {
        panic!("{:?}", sent.outcome)
    };
    assert_eq!((text.len(), *bytes), (8 * 1024, long.len()));
    *messenger.status.lock().unwrap() = OutcomeStatus::Failed;
    let (failed, effects) = h
        .call_with_effects("sessions.ask", json!({"id":id,"message":"long fail?"}))
        .await;
    assert!(
        failed
            .unwrap_err()
            .starts_with("session request request-1 failed\n")
    );
    let [HostEffect::Message(sent)] = effects.as_slice() else {
        panic!("{effects:?}")
    };
    let Some(MessageOutcome::Failure(reason)) = &sent.outcome else {
        panic!("{:?}", sent.outcome)
    };
    let full = format!("session request request-1 failed\n{long}");
    assert!(reason.len() <= 8 * 1024);
    let kept = reason.split("\n… ").next().unwrap().len();
    assert!(
        reason.ends_with(&format!("\n… {} more bytes", full.len() - kept)),
        "{}",
        &reason[reason.len() - 40..]
    );
}
