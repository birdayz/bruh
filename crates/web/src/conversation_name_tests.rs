use super::*;

struct SnapshotWriter(PathBuf);
impl bruh_core::session::SessionWriter for SnapshotWriter {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn title_events_require_current_path_generation_and_a_newer_revision() {
    let directory = tempfile::tempdir().unwrap();
    let mut conversation = Arc::try_unwrap(super::retry_tests::conversation(directory.path()))
        .ok()
        .unwrap();
    conversation.snapshots = bruh_core::Agent::new(
        Arc::new(bruh_core::mock::Mock::new(
            serde_json::from_str(r#"{"steps":[]}"#).unwrap(),
        )),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: directory.path().into(),
        },
    )
    .with_session(Box::new(SnapshotWriter(conversation.path.clone())))
    .snapshots();
    let conversation = Arc::new(conversation);
    conversation.set_title("Current name".into(), 5);
    let current = conversation.capture().unwrap();
    let path = current.session_path.unwrap();
    let (_, mut changes) = conversation.watch();
    for (path, generation, revision) in [
        (directory.path().join("other.jsonl"), current.generation, 9),
        (path.clone(), current.generation + 1, 9),
        (path.clone(), current.generation, 4),
        (path.clone(), current.generation, 5),
    ] {
        conversation
            .root_news(News::Event(Event::SessionNameChanged {
                path,
                generation,
                revision,
                name: Some("Stale automatic name".into()),
            }))
            .await;
    }
    assert!(changes.try_recv().is_err());
    conversation
        .root_news(News::Event(Event::SessionNameChanged {
            path: path.clone(),
            generation: current.generation,
            revision: 6,
            name: Some("Useful new name".into()),
        }))
        .await;
    let change = changes.try_recv().unwrap();
    assert!(
        matches!(&change.update, Some(Update::Title(title)) if title.title == "Useful new name" && title.revision == 6)
    );
    conversation.set_title(String::new(), 7);
    changes.try_recv().unwrap();
    conversation
        .root_news(News::Event(Event::SessionNameChanged {
            path,
            generation: current.generation,
            revision: 6,
            name: Some("Late automatic name".into()),
        }))
        .await;
    assert!(changes.try_recv().is_err());
    let (snapshot, _) = conversation.watch();
    assert!(snapshot.title.is_empty());
    assert_eq!(snapshot.title_revision, 7);
}
