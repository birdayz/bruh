use super::*;
use bruh_core::diagnostics::attach;
use bruh_core::event::EventTx;
use bruh_core::provider::{Request, Response, ResponseFailure};
use bruh_core::tool::{Tool, ToolOut};

const SECRET: &str = "PRIVATE_CHILD_RESPONSE_BODY_86da";
const SUMMARY: &str = "connection failed";

#[derive(Debug)]
struct TransportFailure;
impl std::fmt::Display for TransportFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SDK HTTP body: {SECRET}")
    }
}
impl std::error::Error for TransportFailure {}

fn failure() -> anyhow::Error {
    attach(
        anyhow::Error::new(TransportFailure).context(ResponseFailure::new(
            "unusable response",
            bruh_core::Usage {
                input: 7,
                output: 3,
                ..Default::default()
            },
            Some(Duration::from_millis(1)),
        )),
        SUMMARY,
        format!("Full connection response:\n{SECRET}"),
    )
    .context(format!("fixture failed with {SECRET}"))
}

struct DiagnosticProvider {
    main: Arc<Mock>,
    seen: Mutex<Vec<Vec<Item>>>,
}

#[async_trait]
impl bruh_core::Provider for DiagnosticProvider {
    fn name(&self) -> &str {
        "diagnostic"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    async fn stream(&self, request: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.seen.lock().unwrap().push(request.items.to_vec());
        if request.system.contains("You are the agent `helper`") {
            return Err(failure());
        }
        self.main.stream(request, tx).await
    }
}

#[tokio::test]
async fn child_failure_report_reaches_humans_but_not_creator_reply_or_next_request() {
    let provider = Arc::new(DiagnosticProvider {
        main: script(serde_json::json!([
            { "calls": [call("list", serde_json::json!({ "action": "list" }))] },
            { "text": "handled the failure" },
        ])),
        seen: Mutex::new(Vec::new()),
    });
    let mut s = session(provider.clone());
    let mut events = s.agents.events();
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.send(ROOT, "helper", "first").unwrap();
    s.agents.send(ROOT, "helper", "second").unwrap();
    idle(&s.agents).await;
    let replies = s.root.inbox().pending_users();
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0].starts_with("[reply from helper to #1, #2]\nhelper failed:"),
        "{replies:?}"
    );
    assert!(replies[0].contains(SUMMARY));
    assert!(!replies[0].contains(SECRET));
    let entry = s.agents.entry("helper").unwrap();
    assert_eq!(entry.cost.input(), 7);
    assert_eq!(entry.cost.output, 3);
    let human_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    assert!(human_events.iter().any(|(name, event)| name == "helper"
        && matches!(event.as_ref(), Event::Error(error) if error.contains(SECRET))));
    let (tx, _) = bruh_core::event::channel();
    s.root.run_pending(&tx).await.unwrap();
    let listed = results(&s.root);
    assert_eq!(listed.len(), 1);
    assert!(listed[0].0.contains("helper"));
    assert!(!listed[0].0.contains(SECRET));
    assert!(
        !serde_json::to_string(s.root.items())
            .unwrap()
            .contains(SECRET)
    );
    for request in provider.seen.lock().unwrap().iter() {
        assert!(!serde_json::to_string(request).unwrap().contains(SECRET));
    }
}

struct Unavailable;
#[async_trait]
impl bruh_core::Provider for Unavailable {
    fn name(&self) -> &str {
        "unavailable"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn ready(&self) -> Result<()> {
        Err(failure())
    }
    async fn stream(&self, _: Request<'_>, _: &EventTx) -> Result<Response> {
        unreachable!("availability check must not call the model")
    }
}

struct FailedFactory;
#[async_trait]
impl Factory for FailedFactory {
    async fn build(&self, _: Build) -> Result<Agent> {
        Err(failure())
    }
    fn create_journal(&self, _: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        unreachable!("build fails first")
    }
    fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        unreachable!("test does not restore")
    }
    fn providers(&self) -> Option<bruh_core::provider::Providers> {
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(Arc::new(Unavailable));
        Some(providers)
    }
}

#[tokio::test]
async fn agent_tools_keep_factory_and_availability_reports_out_of_model_results() {
    let mut s = session(script(serde_json::json!([])));
    s.agents = Agents::new(
        Arc::new(FailedFactory),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    s.agents.attach_root(s.root.inbox(), None);
    let tool = s.agents.tool(ROOT);
    for args in [
        serde_json::json!({ "action": "create", "name": "helper" }),
        serde_json::json!({ "action": "models" }),
    ] {
        let ToolOut::Done(out) = tool
            .run(
                args,
                &ToolCtx {
                    cwd: s._dir.path().into(),
                },
            )
            .await
        else {
            panic!("agents tool must return immediately")
        };
        assert!(out.text.contains(SUMMARY), "{}", out.text);
        assert!(!out.text.contains(SECRET), "{}", out.text);
    }
}

struct RejectAnswers(PathBuf);
impl SessionWriter for RejectAnswers {
    fn path(&self) -> &Path {
        &self.0
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if records.iter().any(|record| {
            matches!(
                record,
                SessionRecord::Item(Item::Message {
                    role: Role::Assistant,
                    ..
                })
            )
        }) {
            return Err(failure());
        }
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

struct PoisonedFactory(Fixture);
#[async_trait]
impl Factory for PoisonedFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        self.0.build(build).await
    }
    fn create_journal(&self, path: &Path, _: &Meta) -> Result<Box<dyn SessionWriter>> {
        Ok(Box::new(RejectAnswers(path.into())))
    }
    fn open_journal(&self, _: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        unreachable!("test does not restore")
    }
}

#[tokio::test]
async fn poisoned_child_pause_and_list_are_model_safe_after_diagnostic_failure() {
    let provider = script(serde_json::json!([
        { "agent": "helper", "text": "uncommitted answer" },
    ]));
    let mut s = session(provider.clone());
    s.agents = Agents::new(
        Arc::new(PoisonedFactory(Fixture { provider })),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    s.agents.attach_root(s.root.inbox(), Some(&s.journal));
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.agents.send(ROOT, "helper", "first").unwrap();
    idle(&s.agents).await;
    s.agents.send(ROOT, "helper", "second").unwrap();
    idle(&s.agents).await;
    let State::Paused(reason) = s.agents.entry("helper").unwrap().state else {
        panic!("poisoned child must be paused")
    };
    assert!(reason.contains(SUMMARY), "{reason}");
    assert!(!reason.contains(SECRET), "{reason}");
    for reply in s.root.inbox().pending_users() {
        assert!(!reply.contains(SECRET), "{reply}");
    }
    let ToolOut::Done(out) = s
        .agents
        .tool(ROOT)
        .run(
            serde_json::json!({ "action": "list" }),
            &ToolCtx {
                cwd: s._dir.path().into(),
            },
        )
        .await
    else {
        panic!("agents list must return immediately")
    };
    assert!(out.text.contains(SUMMARY), "{}", out.text);
    assert!(!out.text.contains(SECRET), "{}", out.text);
}

/// The runtime note telling a creator its agent paused asks for no answer, so
/// a creator that says nothing to it has answered.
#[tokio::test]
async fn silence_to_the_pause_note_is_an_answer() {
    let provider = script(serde_json::json!([
        { "agent": "helper", "text": "uncommitted answer" },
        { "usage": { "input": 100, "output": 2 } },
    ]));
    let mut s = session(provider.clone());
    s.agents = Agents::new(
        Arc::new(PoisonedFactory(Fixture { provider })),
        Registry::new(),
        vec![],
        Limits::default(),
    );
    s.agents.attach_root(s.root.inbox(), Some(&s.journal));
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    // Human input, not a request: nothing the root asked is answered, so the
    // pause reaches it as the runtime note.
    s.agents.from_human("helper", "first").unwrap();
    idle(&s.agents).await;
    s.agents.from_human("helper", "second").unwrap();
    idle(&s.agents).await;
    assert!(matches!(
        s.agents.entry("helper").unwrap().state,
        State::Paused(_)
    ));
    let pending = s.root.inbox().pending_users();
    assert_eq!(pending.len(), 1, "{pending:?}");
    assert!(
        pending[0].starts_with("Agent `helper` paused after"),
        "{pending:?}"
    );

    let (tx, _rx) = bruh_core::event::channel();
    assert!(
        s.root.run_pending(&tx).await.unwrap(),
        "the note ran a step"
    );

    assert_eq!(s.root.items().len(), 1, "{:?}", s.root.items());
}
