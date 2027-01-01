use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use bruh_proto::pb;
use bruh_tui::link::{self, News};
use futures_util::future::BoxFuture;
use tokio::sync::watch;

use crate::{Handles, commands, names};

const PATH: &str = "/sessions/current.jsonl";

struct Host(Mutex<pb::ConversationSummary>);

impl link::Sessions for Host {
    fn conversations(&self) -> BoxFuture<'static, Result<pb::ListConversationsResponse>> {
        let session = self.0.lock().unwrap().clone();
        Box::pin(async move {
            Ok(pb::ListConversationsResponse {
                conversations: vec![session],
                ..Default::default()
            })
        })
    }

    fn shown(&self) -> Option<pb::ConversationSummary> {
        Some(self.0.lock().unwrap().clone())
    }

    fn rename(
        &self,
        request: pb::RenameConversationRequest,
    ) -> BoxFuture<'static, Result<pb::RenameConversationResponse>> {
        let result = (|| {
            let mut session = self.0.lock().unwrap();
            ensure!(request.id == session.id, "wrong conversation");
            ensure!(request.revision == session.revision, "stale revision");
            ensure!(request.title != "Refused", "rename refused");
            session.name = (!request.title.is_empty()).then(|| request.title.clone());
            session.title = request.title;
            session.revision += 1;
            Ok(pb::RenameConversationResponse {
                title: session.title.clone(),
                revision: session.revision,
                ..Default::default()
            })
        })();
        Box::pin(async move { result })
    }
}

impl link::Queue for Host {
    fn snapshot(&self) -> pb::InboxSnapshot {
        pb::InboxSnapshot {
            session_path: PATH.into(),
            generation: 5,
            ..Default::default()
        }
    }
    fn delivery(&self) -> pb::Delivery {
        unreachable!()
    }
    fn push_user(&self, _: String) -> Result<()> {
        unreachable!()
    }
    fn push_action(&self, _: pb::ActionSpec) {
        panic!("a manual name is metadata, not queued work");
    }
    fn push_action_for(&self, _: u64, _: pb::ActionSpec) -> Option<u64> {
        unreachable!()
    }
    fn observe_effort_options(&self, _: pb::ObservedEffortOptions) {
        unreachable!()
    }
    fn is_empty(&self) -> bool {
        unreachable!()
    }
}

impl link::CommandSource for Host {
    fn names(&self) -> Vec<String> {
        unreachable!()
    }
    fn prepare(&self, _: &str) -> Result<Option<pb::SendResponse>> {
        anyhow::bail!("plugin refused\nplugin details")
    }
    fn statuses(&self) -> Vec<pb::PluginStatusInfo> {
        unreachable!()
    }
    fn subscribe(&self) -> watch::Receiver<u64> {
        unreachable!()
    }
}

impl bruh_tui::BrowserProfile for Host {
    fn list(&self) -> Result<Vec<pb::BrowserProfile>> {
        anyhow::bail!("list failed\nlist details")
    }
    fn select(&self, _: &str) -> Result<String> {
        anyhow::bail!("profile refused\nprofile details")
    }
    fn unlink(&self) -> Result<String> {
        unreachable!()
    }
}

fn diagnostics(handles: &Handles, app: &mut crate::app::App) -> String {
    use crossterm::event::KeyCode;
    app.event(super::key(KeyCode::Left));
    assert!(app.message.is_none());
    handles.open(app, commands::Panel::Diagnostics);
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 44)).unwrap();
    let shown = super::draw(app, &mut terminal);
    app.event(super::key(KeyCode::Esc));
    shown
}

#[test]
fn immediate_refusals_keep_the_full_error_after_the_next_key() {
    let mut handles = handles();
    handles.browser_profile = Some(current());
    let mut app = super::app();
    app.selected(link::Selected::Failed(
        "switch refused\nswitch details".into(),
    ));
    assert_eq!(app.message.as_deref(), Some("switch refused"));
    handles.command(&mut app, commands::parse(":cd -"), None);
    handles.plugin(&mut app, ":goal ship");
    assert_eq!(app.message.as_deref(), Some("plugin refused"));
    assert_eq!(app.composer.text(), ":goal ship");
    handles.browser_profile(&mut app, Some("profile".into()));
    assert_eq!(app.message.as_deref(), Some("profile refused"));
    handles.browser_profile(&mut app, None);
    assert_eq!(app.message.as_deref(), Some("list failed"));
    app.browser_returned(
        Err(anyhow::anyhow!(
            "could not hand the browser back: refused\nrelease details"
        )),
        false,
    );
    assert_eq!(
        app.message.as_deref(),
        Some("Browser: could not hand the browser back: refused")
    );
    assert!(app.blocks.is_empty());
    assert_eq!(app.diagnostics.lock().unwrap().tally().unwrap().1, 6);
    let shown = diagnostics(&handles, &mut app);
    for expected in [
        "switch details",
        "No previous directory",
        "plugin details",
        "profile details",
        "list details",
        "release details",
    ] {
        assert!(shown.contains(expected), "{shown}");
    }
}

impl link::TaskView for Host {
    fn tally(&self) -> pb::TaskTally {
        unreachable!()
    }
    fn elapsed(&self, _: u64) -> Option<std::time::Duration> {
        unreachable!()
    }
    fn list(&self) -> pb::TaskList {
        unreachable!()
    }
    fn subscribe_tally(&self) -> watch::Receiver<()> {
        unreachable!()
    }
}

fn current() -> Arc<Host> {
    Arc::new(Host(Mutex::new(pb::ConversationSummary {
        id: "current".into(),
        path: Some(PATH.into()),
        revision: 7,
        title: "Automatic name".into(),
        name: Some("Automatic name".into()),
        ..Default::default()
    })))
}

/// Handles on one named conversation and nothing else.
pub(super) fn handles() -> Handles {
    handles_of(&current())
}

fn handles_of(host: &Arc<Host>) -> Handles {
    Handles {
        inbox: host.clone(),
        commands: host.clone(),
        tasks: host.clone(),
        providers: None,
        setup: None,
        sessions: Some(host.clone()),
        browser_profile: None,
        agents: None,
        mcp_runtime: None,
        mcp_control: None,
        secrets: None,
    }
}

#[tokio::test]
async fn name_uses_the_host_revision_validates_and_rolls_back_on_failure() {
    let host = current();
    let handles = handles_of(&host);
    let mut app = super::app();
    app.name_saves = names::Saves::new(Some(host.clone()));
    app.title = Some("Automatic name".into());
    app.title_revision = 7;

    let title_news = |path: &str, generation, revision| News::Title {
        path: path.into(),
        generation,
        title: pb::Title {
            title: "Late automatic name".into(),
            revision,
            ..Default::default()
        },
    };
    let path = Some(Path::new(PATH));
    app.news(title_news("/sessions/other.jsonl", 5, 9), || {
        handles.inbox.snapshot()
    });
    app.news(title_news(PATH, 4, 9), || handles.inbox.snapshot());
    assert_eq!(app.title.as_deref(), Some("Automatic name"));

    handles.command(&mut app, commands::parse(":name Manual name"), None);
    assert_eq!(app.title.as_deref(), Some("Manual name"));
    assert_eq!(app.message.as_deref(), Some("saving session name…"));
    app.news(title_news(PATH, 5, 8), || handles.inbox.snapshot());
    assert_eq!(app.title.as_deref(), Some("Manual name"));
    let saved = app.name_saves.rx.recv().await.unwrap();
    app.name_saved(saved, path);
    assert_eq!(app.title_revision, 8);
    assert_eq!(app.message.as_deref(), Some("session named: Manual name"));
    app.news(title_news(PATH, 5, 8), || handles.inbox.snapshot());
    assert_eq!(app.title.as_deref(), Some("Manual name"));

    handles.command(&mut app, commands::parse(":name invalid\nname"), None);
    assert_eq!(app.title.as_deref(), Some("Manual name"));
    assert_eq!(app.name_saves.desired(Path::new(PATH)), None);
    assert_eq!(
        app.message.as_deref(),
        Some("session name cannot contain control characters")
    );

    handles.command(&mut app, commands::parse(":name Refused"), None);
    assert_eq!(app.title.as_deref(), Some("Refused"));
    let saved = app.name_saves.rx.recv().await.unwrap();
    app.name_saved(saved, path);
    assert_eq!(app.title.as_deref(), Some("Manual name"));
    assert_eq!(
        app.message.as_deref(),
        Some("session name not saved: rename refused")
    );

    let shown = diagnostics(&handles, &mut app);
    assert!(
        shown.contains("cannot contain control characters"),
        "{shown}"
    );
    assert!(
        shown.contains("session name not saved: rename refused"),
        "{shown}"
    );

    handles.command(&mut app, commands::parse(":name -"), None);
    let saved = app.name_saves.rx.recv().await.unwrap();
    app.name_saved(saved, path);
    assert!(app.title.is_none());
    assert_eq!(app.title_revision, 9);
    assert_eq!(app.message.as_deref(), Some("session name cleared"));
    assert!(host.0.lock().unwrap().name.is_none());
}
