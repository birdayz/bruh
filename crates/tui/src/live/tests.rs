use super::*;
use async_trait::async_trait;
use bruh_core::item::{Role, Usage};
use bruh_core::provider::{Provider, Request, Response};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Semaphore, mpsc};

mod saved_picker;
mod shutdown;

struct Held {
    source: Arc<Semaphore>,
    branch: Arc<Semaphore>,
    requests: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl Provider for Held {
    fn name(&self) -> &str {
        "held"
    }
    fn default_model(&self) -> &str {
        "test"
    }
    async fn stream(&self, request: Request<'_>, tx: &event::EventTx) -> Result<Response> {
        let thought = request
            .items
            .iter()
            .rev()
            .find_map(|item| match item {
                Item::Message {
                    role: Role::User,
                    text,
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        self.requests.send(thought.clone()).unwrap();
        let gate = if thought == "source" {
            &self.source
        } else {
            &self.branch
        };
        tx.send(Event::TextDelta("finished ".into())).unwrap();
        gate.acquire().await.unwrap().forget();
        tx.send(Event::TextDelta(thought.clone())).unwrap();
        Ok(Response {
            items: vec![Item::assistant(format!("finished {thought}"))],
            usage: Usage::default(),
            ttft: None,
        })
    }
}

struct Resources(Arc<AtomicUsize>);
impl SessionResources for Resources {
    fn shutdown(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move { drop(self) })
    }
}
impl Drop for Resources {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

struct Factory {
    provider: Arc<Held>,
    closed: Arc<AtomicUsize>,
    gate: Option<Arc<Semaphore>>,
    begun: mpsc::UnboundedSender<()>,
}

fn options(provider: Arc<Held>) -> Options {
    let mut options = crate::tests::ui(false).opts;
    options.providers.register(provider);
    options
}

impl ForkFactory for Factory {
    fn create(&self, snapshot: SessionSnapshot) -> BoxFuture<'static, Result<HostedSession>> {
        let provider = self.provider.clone();
        let resources = Resources(self.closed.clone());
        let gate = self.gate.clone();
        let begun = self.begun.clone();
        Box::pin(async move {
            begun.send(()).unwrap();
            if let Some(gate) = gate {
                gate.acquire().await.unwrap().forget();
            }
            let mut agent = Agent::new(
                provider.clone(),
                bruh_core::Registry::new(),
                bruh_core::ToolCtx { cwd: snapshot.cwd },
            );
            agent.resume((*snapshot.records).clone())?;
            Ok(HostedSession {
                agent,
                options: options(provider),
                resources: Box::new(resources),
            })
        })
    }
}

async fn receive<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn selected_until(ui: &mut Ui, predicate: impl Fn(&Ui) -> bool) {
    while !predicate(ui) {
        let news = tokio::time::timeout(Duration::from_secs(5), next_news(&mut ui.root))
            .await
            .unwrap()
            .unwrap();
        ui.root_news(news, 80).unwrap();
    }
}

async fn adopt_fork(ui: &mut Ui) {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), next(&mut ui.live, 80))
            .await
            .unwrap()
        {
            News::Background(result) => result.unwrap(),
            News::Fork(result) => {
                ui.fork_ready(*result, 80).await.unwrap();
                return;
            }
            _ => {}
        }
    }
}

fn transcript(ui: &mut Ui) -> String {
    ui.transcript
        .render(80)
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn fork_responds_before_borrowed_source_is_released_and_views_keep_drafts_and_output() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    let closed = Arc::new(AtomicUsize::new(0));
    let (begun, _began) = mpsc::unbounded_channel();
    let mut opts = options(provider.clone());
    opts.forks = Some(Arc::new(Factory {
        provider: provider.clone(),
        closed: closed.clone(),
        gate: None,
        begun,
    }));
    let mut agent = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let mut ui = Ui::local(&mut agent, opts, 80).await.unwrap();
    ui.live = Some(Box::new(Host::default()));
    let (root, driver) = bruh_core::driver::start(&mut agent);
    ui.root = Some(root);
    let test = async {
        ui.submit("source".into(), 80).unwrap();
        assert_eq!(receive(&mut received).await, "source");
        selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
        ui.input.insert_str("source unsent draft");
        ui.fork();
        adopt_fork(&mut ui).await;
        assert_eq!(ui.live_id, 1);
        assert!(ui.input.is_empty());
        assert!(!ui.context_known);
        assert!(
            ui.inbox.is_empty(),
            "fork must not automatically continue the copied question"
        );
        let snapshot = (ui.snapshots.as_ref().unwrap())()
            .unwrap()
            .capture()
            .unwrap();
        assert!(!format!("{:?}", snapshot.records).contains("finished "));
        assert!(received.try_recv().is_err());
        ui.input.insert_str("branch draft");
        ui.submit("branch".into(), 80).unwrap();
        assert_eq!(receive(&mut received).await, "branch");
        selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
        provider.branch.add_permits(1);
        selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
        assert!(transcript(&mut ui).contains("finished branch"));
        assert!(
            ui.live.as_ref().unwrap().views[0].running_turn.is_some(),
            "source was stopped by forking"
        );
        assert_eq!(provider.source.available_permits(), 0);
        provider.source.add_permits(1);
        while ui.live.as_ref().unwrap().views[0].running_turn.is_some() {
            tokio::time::timeout(Duration::from_secs(5), background(&mut ui.live, 80))
                .await
                .unwrap()
                .unwrap();
        }
        ui.select_live(0);
        assert_eq!(ui.live_id, 0);
        assert_eq!(ui.input.text(), "source unsent draft");
        let source = transcript(&mut ui);
        assert!(source.contains("finished source"));
        assert!(!source.contains("finished branch"));
        ui.select_live(0);
        assert_eq!(ui.input.text(), "branch draft");
        ui.shutdown_live().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    };
    tokio::join!(test, driver);
    assert!(
        agent
            .items()
            .iter()
            .any(|item| matches!(item, Item::Message { text, .. } if text == "finished source"))
    );
    assert!(
        !agent
            .items()
            .iter()
            .any(|item| matches!(item, Item::Message { text, .. } if text == "branch"))
    );
}

#[tokio::test]
async fn stopping_selected_fork_does_not_stop_source_and_quit_joins_both() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    let closed = Arc::new(AtomicUsize::new(0));
    let (begun, _began) = mpsc::unbounded_channel();
    let mut opts = options(provider.clone());
    opts.forks = Some(Arc::new(Factory {
        provider: provider.clone(),
        closed: closed.clone(),
        gate: None,
        begun,
    }));
    let mut agent = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let mut ui = Ui::local(&mut agent, opts, 80).await.unwrap();
    ui.live = Some(Box::new(Host::default()));
    let (root, driver) = bruh_core::driver::start(&mut agent);
    ui.root = Some(root);
    let test = async {
        ui.submit("source".into(), 80).unwrap();
        receive(&mut received).await;
        selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
        ui.fork();
        adopt_fork(&mut ui).await;
        ui.submit("branch".into(), 80).unwrap();
        receive(&mut received).await;
        selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
        ui.stop_turn();
        selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
        assert!(ui.live.as_ref().unwrap().views[0].running_turn.is_some());
        assert!(!transcript(&mut ui).contains("finished source"));
        // Quit must also cancel and join the still-held source, without ever
        // releasing either provider gate.
        ui.stop_all();
        tokio::time::timeout(Duration::from_secs(5), ui.shutdown_live())
            .await
            .unwrap();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    };
    tokio::join!(test, driver);
    assert_eq!(agent.phase(), bruh_core::state::Phase::Idle);
}

#[tokio::test]
async fn quit_cancels_pending_factory_and_preserves_the_source() {
    let (requests, _received) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    let closed = Arc::new(AtomicUsize::new(0));
    let (begun, mut began) = mpsc::unbounded_channel();
    let mut opts = options(provider.clone());
    opts.forks = Some(Arc::new(Factory {
        provider: provider.clone(),
        closed: closed.clone(),
        gate: Some(Arc::new(Semaphore::new(0))),
        begun,
    }));
    let mut agent = Agent::new(
        provider,
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let mut ui = Ui::local(&mut agent, opts, 80).await.unwrap();
    ui.live = Some(Box::new(Host::default()));
    let original = (ui.snapshots.as_ref().unwrap())()
        .unwrap()
        .capture()
        .unwrap();
    ui.fork();
    receive(&mut began).await;
    ui.fork();
    assert_eq!(
        ui.message.as_deref(),
        Some("a fork is already initializing")
    );
    ui.shutdown_live().await;
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    let after = agent.snapshots().capture().unwrap();
    assert_eq!(original.publication, after.publication);
    assert_eq!(original.incarnation, after.incarnation);
    assert!(agent.items().is_empty());
}

#[tokio::test]
async fn source_can_finish_during_setup_without_moving_the_captured_cutoff() {
    let (requests, mut received) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    let closed = Arc::new(AtomicUsize::new(0));
    let (begun, mut began) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let mut opts = options(provider.clone());
    opts.forks = Some(Arc::new(Factory {
        provider: provider.clone(),
        closed: closed.clone(),
        gate: Some(gate.clone()),
        begun,
    }));
    let mut agent = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let mut ui = Ui::local(&mut agent, opts, 80).await.unwrap();
    ui.live = Some(Box::new(Host::default()));
    let (root, driver) = bruh_core::driver::start(&mut agent);
    ui.root = Some(root);
    let test = async {
        ui.submit("source".into(), 80).unwrap();
        receive(&mut received).await;
        selected_until(&mut ui, |ui| ui.running_turn.is_some()).await;
        ui.fork();
        receive(&mut began).await;
        provider.source.add_permits(1);
        selected_until(&mut ui, |ui| ui.running_turn.is_none()).await;
        assert!(transcript(&mut ui).contains("finished source"));
        assert!(ui.live.as_ref().unwrap().pending.is_some());
        gate.add_permits(1);
        adopt_fork(&mut ui).await;
        let copied = (ui.snapshots.as_ref().unwrap())()
            .unwrap()
            .capture()
            .unwrap();
        assert!(!format!("{:?}", copied.records).contains("finished source"));
        assert_eq!(ui.live_id, 1);
        ui.shutdown_live().await;
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    };
    tokio::join!(test, driver);
}

#[tokio::test]
async fn saved_picker_focuses_other_live_roots_but_current_journal_still_resumes() {
    use bruh_core::session_store::SessionStore;
    let directory = tempfile::tempdir().unwrap();
    let store = bruh_session_store::LocalStore::new(directory.path()).unwrap();
    let (requests, _) = mpsc::unbounded_channel();
    let provider = Arc::new(Held {
        source: Arc::new(Semaphore::new(0)),
        branch: Arc::new(Semaphore::new(0)),
        requests,
    });
    let meta = bruh_core::session::Meta {
        provider: bruh_core::provider::ProviderId::default_instance("held"),
        model: "test".into(),
        cwd: directory.path().display().to_string(),
    };
    let source_path = directory.path().join("source.jsonl");
    let branch_path = directory.path().join("branch.jsonl");
    let mut source = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: directory.path().to_path_buf(),
        },
    )
    .with_session(store.create(&source_path, &meta).unwrap());
    let mut branch = Agent::new(
        provider.clone(),
        bruh_core::Registry::new(),
        bruh_core::ToolCtx {
            cwd: directory.path().to_path_buf(),
        },
    )
    .with_session(store.create(&branch_path, &meta).unwrap());
    let mut ui = Ui::local(&mut source, options(provider.clone()), 80)
        .await
        .unwrap();
    let mut other = Ui::local(&mut branch, options(provider), 80).await.unwrap();
    let (root, source_events) = bruh_core::driver::Root::scripted();
    ui.root = Some(root);
    other.live_id = 1;
    let mut host = Host::default();
    host.views.push(other);
    ui.live = Some(Box::new(host));
    assert!(
        !ui.focus_live_path(&source_path),
        "same-session selection must execute ordinary Resume and refresh metadata"
    );
    assert_eq!(ui.live_id, 0);
    assert!(ui.focus_live_path(&branch_path));
    assert_eq!(ui.live_id, 1);
    assert!(!ui.focus_live_path(&branch_path));
    // Name maintenance has no Started/Ended envelope and belongs to its own
    // background projection, not whichever root happens to be on screen.
    source_events
        .send(bruh_core::driver::News::Event(Event::SessionNameChanged {
            path: source_path.clone(),
            generation: source.inbox().snapshot().generation,
            revision: 1,
            name: Some("Background source name".into()),
        }))
        .unwrap();
    while ui.live.as_ref().unwrap().views[0].session_name.is_none() {
        tokio::time::timeout(Duration::from_secs(5), background(&mut ui.live, 80))
            .await
            .unwrap()
            .unwrap();
    }
    assert!(ui.session_name.is_none());
    assert!(ui.focus_live_path(&source_path));
    assert_eq!(ui.live_id, 0);
    assert_eq!(ui.session_name.as_deref(), Some("Background source name"));
    assert_eq!(ui.session_name_revision, 1);
    ui.shutdown_live().await;
}

#[test]
fn fork_and_live_are_frontend_commands_not_queued_resume_actions() {
    assert!(matches!(Ui::command(":fork"), Action::Fork));
    assert!(matches!(Ui::command(":live"), Action::Live));
    assert!(matches!(
        Ui::command(":fork unsent thought"),
        Action::Message(_)
    ));
}
