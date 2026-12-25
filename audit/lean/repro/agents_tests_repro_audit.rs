//! Throwaway reproductions for the lean-audit findings. Not part of the repo.
use super::*;
use bruh_core::durable::Durable;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Sends a sibling's note to `helper` while helper's first provider request is
/// in flight, so the note joins the turn that answers the request.
struct NoteWhileAnswering {
    inner: Arc<Mock>,
    agents: Mutex<Option<Agents>>,
    calls: AtomicUsize,
}

#[async_trait]
impl bruh_core::Provider for NoteWhileAnswering {
    fn name(&self) -> &str {
        "mock"
    }
    fn default_model(&self) -> &str {
        "mock-1"
    }
    async fn stream(
        &self,
        req: bruh_core::provider::Request<'_>,
        tx: &bruh_core::EventTx,
    ) -> Result<bruh_core::Response> {
        if req.system.contains("You are the agent `helper`")
            && self.calls.fetch_add(1, Ordering::SeqCst) == 0
        {
            let agents = self.agents.lock().unwrap().clone().expect("agents installed");
            assert!(matches!(
                agents.send("peer", "helper", "fyi: unrelated").unwrap(),
                Sent::Note
            ));
        }
        self.inner.stream(req, tx).await
    }
}

/// Finding 2 (in-session): a request is consumed and answered with a final
/// message; a note joins the same turn; the model says nothing to the note.
/// Expected by the spec's wording: the requester gets the final message.
#[tokio::test]
async fn repro_finding2_silent_step_after_a_joined_note_erases_the_answer() {
    let provider = Arc::new(NoteWhileAnswering {
        inner: script(serde_json::json!([
            { "agent": "helper", "text": "The answer is 42." },
            { "agent": "helper", "usage": { "input": 100, "output": 2 } },
        ])),
        agents: Mutex::new(None),
        calls: AtomicUsize::new(0),
    });
    let s = session(provider.clone());
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.create(ROOT, create_request("peer")).await.unwrap();
    *provider.agents.lock().unwrap() = Some(s.agents.clone());
    s.agents.send(ROOT, "helper", "what is the answer?").unwrap();
    idle(&s.agents).await;
    *provider.agents.lock().unwrap() = None;
    let helper = s.agents.entry("helper").unwrap();
    let journal = helper.journal.clone().unwrap();
    let history: Vec<String> = bruh_session_store::load(&journal)
        .unwrap()
        .records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Item(Item::Message { role, text, .. }) => {
                Some(format!("{role:?}: {text}"))
            }
            _ => None,
        })
        .collect();
    eprintln!("REPRO2 helper turns={} last_reply={:?}", helper.turns, helper.last_reply);
    eprintln!("REPRO2 helper journal={history:#?}");
    eprintln!("REPRO2 root inbox={:?}", s.root.inbox().pending_users());
    assert_eq!(helper.turns, 1, "the note joined the turn that answered the request");
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1]\nThe answer is 42."],
        "the requester gets the final message of the turn that consumed its request"
    );
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(60), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

fn owed(journal: &Path) -> std::collections::BTreeMap<String, String> {
    Durable::fold(&bruh_session_store::load(journal).unwrap().records)
        .owed
        .into_iter()
        .collect()
}

/// Finding 1: a child's reply to the root is queued in the root's inbox but is
/// not kept in the root's durable inbox, while the child records `Replied`.
/// A host exit before the root accepts it loses the reply.
#[tokio::test]
async fn repro_finding1_a_reply_to_the_root_is_lost_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    let provider = script(serde_json::json!([{ "agent": "worker", "text": "the answer" }]));
    let meta = Meta {
        provider: bruh_core::Provider::id(&*provider),
        model: "mock-1".into(),
        cwd: dir.path().display().to_string(),
    };

    // First life. The root has a journal and so a durable inbox. Nobody drives
    // it here: it stands for a root in the middle of a long turn.
    let root = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_session(bruh_session_store::create_unlisted(&journal, &meta).unwrap());
    let agents = Agents::new(
        Arc::new(Fixture {
            provider: provider.clone(),
        }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    agents.attach_root(root.inbox(), Some(&journal));
    agents.create(ROOT, create_request("worker")).await.unwrap();
    // Control: human input typed while the root is busy.
    root.inbox().push_user("typed while the root is busy");
    agents.send(ROOT, "worker", "question").unwrap();
    idle(&agents).await;
    let child_journal = agents.entry("worker").unwrap().journal.unwrap();
    until("the child records Replied", || owed(&child_journal).is_empty()).await;
    assert_eq!(
        root.inbox().pending_users(),
        [
            "typed while the root is busy",
            "[reply from worker to #1]\nthe answer"
        ],
        "both are queued for the root in memory"
    );
    let inbox_dir = PathBuf::from(format!("{}.inbox", journal.display()));
    let mut on_disk: Vec<String> = std::fs::read_dir(&inbox_dir)
        .map(|entries| {
            entries
                .filter_map(|entry| std::fs::read_to_string(entry.ok()?.path()).ok())
                .collect()
        })
        .unwrap_or_default();
    on_disk.sort();
    eprintln!("REPRO1 root durable inbox ({}): {on_disk:#?}", inbox_dir.display());

    // The host exits: the daemon's graceful suspend. A crash leaves the same.
    agents.suspend(Duration::from_secs(5)).await;
    drop(agents);
    drop(root);

    // Second life: fresh memory, the same journals.
    let provider = script(serde_json::json!([]));
    let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
    let mut root = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_session(writer);
    root.recover(loaded.records).unwrap();
    let agents = Agents::new(
        Arc::new(Fixture { provider }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    agents.attach_root(root.inbox(), Some(&journal));
    let (restored, failed) = agents.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    eprintln!(
        "REPRO1 after restart: root inbox={:?} child owes={:?}",
        root.inbox().pending_users(),
        owed(&child_journal)
    );
    assert!(
        owed(&child_journal).is_empty(),
        "the child's journal says its reply was delivered"
    );
    assert_eq!(
        root.inbox().pending_users(),
        [
            "typed while the root is busy",
            "[reply from worker to #1]\nthe answer"
        ],
        "a reply the child recorded as delivered survives the restart"
    );
}
