use super::*;
use async_trait::async_trait;
use bruh_core::provider::{Provider, Request, Response};
use bruh_core::session::{Meta, SessionRecord};
use bruh_core::session_store::SessionStore;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

struct HeldName {
    entered: Arc<Notify>,
    cancelled: Arc<Notify>,
    calls: AtomicUsize,
}

struct Cancelled(Arc<Notify>);
impl Drop for Cancelled {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[async_trait]
impl Provider for HeldName {
    fn name(&self) -> &str {
        "held-name"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, _request: Request<'_>, tx: &event::EventTx) -> Result<Response> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let _guard = Cancelled(self.cancelled.clone());
        let _ = tx.send(Event::TextDelta("private naming delta".into()));
        self.entered.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn escape_cancels_real_idle_name_maintenance_without_consuming_the_draft_or_creating_a_turn()
{
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(bruh_session_store::LocalStore::new(directory.path()).unwrap());
    let path = directory.path().join("session.jsonl");
    let records = vec![
        SessionRecord::Item(Item::user("finished task")),
        SessionRecord::Item(Item::assistant("Existing answer.")),
    ];
    let mut writer = store
        .create(
            &path,
            &Meta {
                provider: bruh_core::provider::ProviderId::default_instance("held-name"),
                model: "test".into(),
                cwd: directory.path().display().to_string(),
            },
        )
        .unwrap();
    writer.append_records(&records).unwrap();
    let entered = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let provider = Arc::new(HeldName {
        entered: entered.clone(),
        cancelled: cancelled.clone(),
        calls: AtomicUsize::new(0),
    });
    let mut agent = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: directory.path().to_path_buf(),
        },
    )
    .with_session(writer)
    .with_automatic_names(true);
    agent.resume(records).unwrap();
    let mut options = ui(false).opts;
    options.providers.register(provider.clone());
    options.sessions = Some(store.clone());
    let mut ui = Ui::local(&mut agent, options, 100).await.unwrap();
    ui.input.insert_str("keep this unsent draft");
    let before = ui.transcript.render(100);
    let (root, driver) = bruh_core::driver::start(&mut agent);
    ui.root = Some(root);
    let (mut keys, keyboard) = Keys::scripted();
    let mut screen = Recorder::new(100);
    let interface = async {
        let human = async move {
            entered.notified().await;
            keyboard
                .send(Ok(TermEvent::Key(KeyEvent::from(KeyCode::Esc))))
                .unwrap();
            cancelled.notified().await;
            // EOF exits without clearing the draft, so the postcondition can
            // distinguish Escape cancelling maintenance from editor mutation.
            drop(keyboard);
        };
        let (result, ()) = tokio::join!(
            ui.interact(&mut screen, &mut keys, RootLocation::Embedded),
            human
        );
        result.unwrap();
        ui.shutdown_live().await;
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(interface, driver);
    })
    .await
    .expect("idle Escape did not cancel naming");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(ui.input.text(), "keep this unsent draft");
    assert!(ui.running_turn.is_none());
    assert!(ui.turn_started.is_none());
    assert_eq!(ui.transcript.render(100), before);
    assert!(!screen.text().contains("private naming delta"));
    assert_eq!(agent.human_turns(), 1);
    assert_eq!(
        store
            .automatic_name_state(&path)
            .unwrap()
            .unwrap()
            .attempted_through_human_turn,
        1
    );
}
