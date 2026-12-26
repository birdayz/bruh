use super::*;
use bruh_core::stop::{StopDecision, StopPolicy, StopProposal, StopSnapshot};
use tokio::sync::{broadcast, mpsc};

const CANDIDATE: &str = "Committed work before the joining input.";
const CONTINUED: &str = "Completed the continuing turn.";

struct CandidateGate {
    checking: Arc<Notify>,
    first: bool,
}

#[async_trait]
impl StopPolicy for CandidateGate {
    fn enabled(&self, _: &[SessionRecord]) -> Result<bool> {
        Ok(true)
    }

    async fn check(
        &mut self,
        snapshot: StopSnapshot,
        _: &mut dyn bruh_core::InterceptorCx,
    ) -> Result<StopProposal> {
        if self.first
            && snapshot.conversation.items.last().is_some_and(|item| {
                matches!(
                    item, Item::Message { role: Role::Assistant, text, .. } if text == CANDIDATE
                )
            })
        {
            self.first = false;
            self.checking.notify_one();
            // Incoming input cancels this check after the candidate has committed.
            std::future::pending::<()>().await;
        }
        Ok(StopProposal {
            records: Vec::new(),
            decision: StopDecision::Finish,
            message: "finished".into(),
        })
    }

    fn pause(&self, _: &[SessionRecord], _: &str) -> Result<Vec<bruh_core::PluginRecord>> {
        Ok(Vec::new())
    }
}

struct CandidateFactory {
    inner: Fixture,
    checking: Arc<Notify>,
}

#[async_trait]
impl Factory for CandidateFactory {
    async fn build(&self, build: Build) -> Result<Agent> {
        let helper = build.spec.name == "helper";
        let agent = self.inner.build(build).await?;
        if helper {
            agent.with_plugin("candidate-gate", |host| {
                host.stop_policy(CandidateGate {
                    checking: self.checking.clone(),
                    first: true,
                })
            })
        } else {
            Ok(agent)
        }
    }

    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        self.inner.create_journal(path, meta)
    }

    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        self.inner.open_journal(path)
    }
}

struct CandidateSession {
    session: Session,
    provider: Arc<awaits::Gated>,
    entered: mpsc::UnboundedReceiver<String>,
    events: broadcast::Receiver<(String, Arc<Event>)>,
    checking: Arc<Notify>,
}

impl CandidateSession {
    fn new(steps: serde_json::Value) -> Self {
        Self::with_tools(steps, Registry::new(), Vec::new())
    }

    fn with_tools(steps: serde_json::Value, registry: Registry, tools: Vec<String>) -> Self {
        let (provider, entered) = awaits::Gated::new(steps, &["helper"]);
        let checking = Arc::new(Notify::new());
        let agents = Agents::new(
            Arc::new(CandidateFactory {
                inner: Fixture {
                    provider: provider.clone(),
                },
                checking: checking.clone(),
            }),
            registry,
            tools,
            Limits {
                depth: 3,
                ..Limits::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let root = Agent::new(
            provider.clone(),
            Registry::new(),
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        let journal = dir.path().join("sessions").join("root.jsonl");
        agents.attach_root(root.inbox(), Some(&journal));
        let events = agents.events();
        Self {
            session: Session {
                agents,
                root,
                _dir: dir,
                journal,
            },
            provider,
            entered,
            events,
            checking,
        }
    }

    async fn observe(&mut self, predicate: impl Fn(&Event) -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let (name, event) = self.events.recv().await.expect("agent events remain live");
                if name == "helper" && predicate(&event) {
                    break;
                }
            }
        })
        .await
        .expect("helper never emitted the committed event");
    }

    async fn start(&mut self) -> Answer {
        let agents = &self.session.agents;
        agents.create(ROOT, create_request("lead")).await.unwrap();
        agents
            .create("lead", create_request("helper"))
            .await
            .unwrap();
        let first = agents.ask(ROOT, "helper", "first").unwrap();
        self.start_candidate().await;
        self.running();
        first
    }

    async fn start_candidate(&mut self) {
        awaits::entered(&mut self.entered, "helper").await;
        self.provider.open("helper");
        self.observe(
            |event| matches!(event, Event::FinalResponse { text: Some(text) } if text == CANDIDATE),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(10), self.checking.notified())
            .await
            .expect("helper never checked its committed candidate");
    }

    async fn continuing(&mut self, input: &str) {
        self.observe_joining(input).await;
        self.running();
    }

    async fn observe_joining(&mut self, input: &str) {
        awaits::entered(&mut self.entered, "helper").await;
        self.observe(|event| {
            matches!(event, Event::Item(Item::Message {
                role: Role::User,
                origin: Some(MessageOrigin::Agent),
                text,
                ..
            }) if text == input)
        })
        .await;
    }

    async fn send_descendant_reply(&self) -> (u64, String) {
        self.session
            .agents
            .create("helper", create_request("digger"))
            .await
            .unwrap();
        let Sent::Request { id } = self
            .session
            .agents
            .send("helper", "digger", "find the detail")
            .unwrap()
        else {
            panic!("the descendant receives a request");
        };
        (
            id,
            format!("[reply from digger to #{id}]\nFound the missing detail."),
        )
    }

    async fn finish_inherited_request(&mut self, id: u64) {
        self.start_candidate().await;
        let (_, reply) = self.send_descendant_reply().await;
        self.observe_joining(&reply).await;
        self.provider.open("helper");
        idle(&self.session.agents).await;

        assert_eq!(
            self.session.root.inbox().pending_users(),
            [format!("[reply from helper to #{id}]\n{CANDIDATE}")]
        );
        let entry = self.session.agents.entry("helper").unwrap();
        assert!(entry.waiting.is_empty());
        assert_eq!(entry.last_reply.as_deref(), Some(CANDIDATE));
    }

    fn running(&self) {
        let entry = self.session.agents.entry("helper").unwrap();
        assert!(matches!(entry.state, State::Running), "{entry:?}");
        assert_eq!(entry.turns, 0, "the candidate must not settle the turn");
        assert!(self.session.root.inbox().pending_users().is_empty());
    }

    async fn settled(&self) {
        idle(&self.session.agents).await;
        let entry = self.session.agents.entry("helper").unwrap();
        assert_eq!(entry.turns, 1);
        assert!(entry.waiting.is_empty(), "{entry:?}");
        assert!(matches!(entry.state, State::Idle), "{entry:?}");
        assert_eq!(self.session.agents.entry("lead").unwrap().turns, 0);
    }

    fn history(&self, name: &str) -> Vec<String> {
        said(&self.session.agents.entry(name).unwrap().journal.unwrap())
    }
}

#[tokio::test]
async fn joining_requests_deliver_the_continuing_final_once_to_each_requester() {
    let mut s = CandidateSession::new(serde_json::json!([
        { "agent": "helper", "text": CANDIDATE },
        { "agent": "helper", "text": CONTINUED },
    ]));
    let first = s.start().await;
    let first_id = first.request();
    let Sent::Request { id: second_id } = s.session.agents.send(ROOT, "helper", "second").unwrap()
    else {
        panic!("the joining message is a request");
    };
    let third = s.session.agents.ask("lead", "helper", "third").unwrap();
    let third_id = third.request();
    assert_ne!(first_id, second_id);
    assert_ne!(second_id, third_id);
    assert_ne!(first_id, third_id);
    let third_input = format!("[request #{third_id} from lead]\nthird");
    s.continuing(&third_input).await;
    assert_eq!(
        s.session.agents.entry("helper").unwrap().waiting,
        ["lead", "root"]
    );
    s.provider.open("helper");
    let (first, third) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first, third)
    })
    .await
    .expect("joined requests never received their answers");
    assert_eq!(first.unwrap(), CONTINUED);
    assert_eq!(third.unwrap(), CONTINUED);
    s.settled().await;
    assert_eq!(
        s.session.root.inbox().pending_users(),
        [format!("[reply from helper to #2]\n{CONTINUED}")]
    );
    assert_eq!(
        s.session
            .agents
            .entry("helper")
            .unwrap()
            .last_reply
            .as_deref(),
        Some(CONTINUED)
    );
    assert_eq!(
        s.history("helper"),
        [
            format!("[request #{first_id} from root]\nfirst"),
            CANDIDATE.into(),
            format!("[request #{second_id} from root]\nsecond"),
            third_input,
            CONTINUED.into(),
        ]
    );
}

#[tokio::test]
async fn stop_answers_a_joined_request_but_preserves_the_next_unread_request() {
    let mut s = CandidateSession::new(serde_json::json!([
        { "agent": "helper", "text": CANDIDATE },
        { "agent": "helper", "text": "Served the unread request." },
    ]));
    let first = s.start().await;
    let second = s.session.agents.ask("lead", "helper", "second").unwrap();
    let second_input = format!("[request #{} from lead]\nsecond", second.request());
    s.continuing(&second_input).await;
    let Sent::Request { id: third } = s.session.agents.send(ROOT, "helper", "third").unwrap()
    else {
        panic!("expected a numbered request");
    };
    s.session.agents.stop(Some(ROOT), "helper").unwrap();
    let (first, second) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(first, second)
    })
    .await
    .expect("joined requests never received their stop outcomes");
    let expected = format!("helper was stopped\n\nIts last message before that:\n{CANDIDATE}");
    assert_eq!(first.unwrap_err().0, expected);
    assert_eq!(second.unwrap_err().0, expected);
    // Let the new turn through; the cancelled continuation never reached the mock.
    s.provider.open("helper");
    idle(&s.session.agents).await;
    assert_eq!(
        s.session.root.inbox().pending_users(),
        [format!(
            "[reply from helper to #{third}]\nServed the unread request."
        )]
    );
    assert_eq!(s.session.agents.entry("helper").unwrap().turns, 2);
}

#[tokio::test]
async fn a_request_joining_a_failing_turn_keeps_committed_partial_work() {
    let mut s = CandidateSession::new(serde_json::json!([
        { "agent": "helper", "text": CANDIDATE },
        { "agent": "helper", "error": "continuation failed" },
    ]));
    let first = s.start().await;
    let first_id = first.request();
    let second = s.session.agents.ask("lead", "helper", "second").unwrap();
    let second_id = second.request();
    assert_ne!(first_id, second_id);
    let second_input = format!("[request #{second_id} from lead]\nsecond");
    s.continuing(&second_input).await;
    assert_eq!(s.session.agents.entry("helper").unwrap().waiting.len(), 2);
    s.provider.open("helper");
    let (first, second) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(first, second)
    })
    .await
    .expect("joined requests never received their failure");
    let first = first.unwrap_err().0;
    assert_eq!(second.unwrap_err().0, first);
    assert!(first.starts_with("helper failed:"), "{first}");
    assert!(first.contains("continuation failed"), "{first}");
    assert!(
        first.ends_with(&format!("\n\nIts last message before that:\n{CANDIDATE}")),
        "{first}"
    );
    s.settled().await;
    assert!(s.session.root.inbox().pending_users().is_empty());
    assert!(
        s.session
            .agents
            .entry("helper")
            .unwrap()
            .last_reply
            .is_none()
    );
    assert_eq!(
        s.history("helper"),
        [
            format!("[request #{first_id} from root]\nfirst"),
            CANDIDATE.into(),
            second_input,
        ]
    );
}

#[tokio::test]
async fn a_descendant_reply_joins_the_running_turn_before_its_final_delivery() {
    descendant_reply_joins(Some(CONTINUED)).await;
}

#[tokio::test]
async fn silence_to_a_joined_descendant_reply_keeps_the_answer_already_given() {
    descendant_reply_joins(None).await;
}

#[tokio::test]
async fn silence_to_a_joined_reply_keeps_the_answer_to_a_held_request() {
    let (registry, finish) = held::builds();
    let mut s = CandidateSession::with_tools(
        serde_json::json!([
            { "agent": "helper", "calls": [{"id": "build", "name": "build", "args": "{}"}] },
            { "agent": "helper", "calls": [{
                "id": "wait", "name": "tasks",
                "args": serde_json::json!({"action": "collect", "now": true}).to_string(),
                "future_id_from": "build"
            }] },
            { "agent": "helper", "text": "Waiting for the build." },
            { "agent": "helper", "text": CANDIDATE },
            { "agent": "digger", "text": "Found the missing detail." },
            { "agent": "helper", "usage": {"input": 100, "output": 2} },
        ]),
        registry,
        vec!["tasks".into()],
    );
    s.session
        .agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let Sent::Request { id } = s.session.agents.send(ROOT, "helper", "first").unwrap() else {
        panic!("the original message is a request");
    };
    for _ in 0..3 {
        awaits::entered(&mut s.entered, "helper").await;
        s.provider.open("helper");
    }
    let held = held::held(&s.session.agents, "helper").await;
    assert!(s.session.root.inbox().is_empty());
    assert_eq!(held.requests, [id]);

    finish.send_replace(true);
    s.finish_inherited_request(id).await;
}

#[tokio::test]
async fn silence_to_a_joined_reply_keeps_the_answer_to_a_carried_request() {
    let mut before = CandidateSession::new(serde_json::json!([]));
    before
        .session
        .agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let Sent::Request { id } = before.session.agents.send(ROOT, "helper", "first").unwrap() else {
        panic!("the original message is a request");
    };
    // The request is accepted before the provider starts. Suspend in that
    // round trip, so the new executor inherits an accepted, unanswered request.
    awaits::entered(&mut before.entered, "helper").await;
    before.session.agents.suspend(Duration::from_secs(5)).await;
    assert!(before.session.root.inbox().is_empty());

    let mut after = CandidateSession::new(serde_json::json!([
        { "agent": "helper", "text": CANDIDATE },
        { "agent": "digger", "text": "Found the missing detail." },
        { "agent": "helper", "usage": {"input": 100, "output": 2} },
    ]));
    after
        .session
        .agents
        .attach_root(after.session.root.inbox(), Some(&before.session.journal));
    let (restored, failed) = after.session.agents.restore().await;
    assert_eq!(restored, ["helper"], "{failed:?}");
    after.finish_inherited_request(id).await;
}

async fn descendant_reply_joins(continued: Option<&str>) {
    let step = match continued {
        Some(text) => serde_json::json!({"agent": "helper", "text": text}),
        None => serde_json::json!({"agent": "helper", "usage": {"input": 100, "output": 2}}),
    };
    let mut s = CandidateSession::new(serde_json::json!([
        { "agent": "helper", "text": CANDIDATE },
        { "agent": "digger", "text": "Found the missing detail." },
        step,
    ]));
    let first = s.start().await;
    let first_id = first.request();
    let (digger_id, reply) = s.send_descendant_reply().await;
    s.continuing(&reply).await;
    s.provider.open("helper");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), first)
            .await
            .expect("the resumed turn never answered")
            .unwrap(),
        continued.unwrap_or(CANDIDATE)
    );
    s.settled().await;
    assert!(s.session.root.inbox().pending_users().is_empty());
    let digger = s.session.agents.entry("digger").unwrap();
    assert_eq!(digger.turns, 1);
    assert!(digger.waiting.is_empty());
    let mut history = vec![
        format!("[request #{first_id} from root]\nfirst"),
        CANDIDATE.into(),
        reply,
    ];
    history.extend(continued.map(str::to_owned));
    assert_eq!(s.history("helper"), history);
    assert_eq!(
        s.history("digger"),
        [
            format!("[request #{digger_id} from helper]\nfind the detail"),
            "Found the missing detail.".into(),
        ]
    );
}
