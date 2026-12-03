use super::*;
use tokio::sync::{Notify, oneshot};

#[tokio::test]
async fn cancelling_waiter_wins_prepublication_gate_even_while_staging_io_continues() {
    let directory = tempfile::tempdir().unwrap();
    let destination = directory.path().join("fork.jsonl");
    let store = Arc::new(bruh_session_store::LocalStore::new(directory.path()).unwrap());
    let meta = Meta {
        provider: bruh_core::provider::ProviderId::default_instance("mock"),
        model: "mock-1".into(),
        cwd: directory.path().display().to_string(),
    };
    let provenance = bruh_session_store::ForkProvenance {
        source_id: "source".into(),
        source_agent: None,
        source_incarnation: uuid::Uuid::new_v4().to_string(),
        source_generation: 1,
        source_publication: 0,
        record_count: 0,
        request_id: None,
        effort: None,
    };
    let staged = Arc::new(Notify::new());
    let (release, blocked) = std::sync::mpsc::channel();
    let (done, result) = oneshot::channel();
    let task = {
        let destination = destination.clone();
        let staged = staged.clone();
        tokio::spawn(async move {
            let publication = PublicationGate::default();
            let gate = publication.0.clone();
            let work = tokio::task::spawn_blocking(move || {
                let outcome = bruh_session_store::fork_with_prepublication(
                    store.as_ref(),
                    &destination,
                    &meta,
                    &[],
                    &provenance,
                    || {
                        staged.notify_one();
                        blocked.recv().unwrap();
                        begin_publication(&gate)
                    },
                );
                let _ = done.send(outcome.map(|_| ()));
            });
            let _ = work.await;
            drop(publication);
        })
    };
    staged.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert!(
        result
            .await
            .unwrap()
            .unwrap_err()
            .to_string()
            .contains("cancelled before publication")
    );
    assert!(!destination.exists());
    assert!(!destination.with_extension("fork.json").exists());
    assert!(!std::fs::read_dir(directory.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".bruh-fork-")
    }));
}

#[test]
fn dropping_a_gate_after_publication_wins_cannot_reclassify_it_as_cancelled() {
    let publication = PublicationGate::default();
    let gate = publication.0.clone();
    begin_publication(&gate).unwrap();
    drop(publication);
    assert_eq!(gate.load(Ordering::SeqCst), PUBLISHING);
}
