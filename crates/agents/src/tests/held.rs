//! A request waits for the background task its turn is waiting on
//! (`docs/specs/agents.md`, "A request waits for the task its turn waits on").
use super::*;
use bruh_core::durable::Durable;
use bruh_core::tool::{Async, Tool, ToolOut};

/// A build that runs until the test lets it finish.
struct Build(tokio::sync::watch::Sender<bool>);

#[async_trait]
impl Tool for Build {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> ToolOut {
        let mut finished = self.0.subscribe();
        ToolOut::deferred(async move {
            let _ = finished.wait_for(|finished| *finished).await;
            bruh_core::tool::Done::ok("built 34 files")
        })
    }
}

/// A registry with `build`, and the switch that finishes it.
pub(super) fn builds() -> (Registry, tokio::sync::watch::Sender<bool>) {
    let finish = tokio::sync::watch::channel(false).0;
    let registry = Registry::new();
    registry
        .register(
            Arc::new(Build(finish.clone())),
            bruh_core::ToolDef {
                name: "build".into(),
                description: "Builds in the background".into(),
                parameters: serde_json::json!({"type":"object"}),
                asyncness: Async::Always,
                concurrency: bruh_core::tool::Concurrency::Exclusive,
            },
        )
        .unwrap();
    (registry, finish)
}

fn start_build() -> serde_json::Value {
    serde_json::json!({ "agent": "worker", "calls": [
        { "id": "build", "name": "build", "args": "{}" }
    ] })
}

/// `tasks collect` of the build: `now` checks once, as a bounded wait that
/// ran out does.
fn collect(id: &str, now: bool) -> serde_json::Value {
    serde_json::json!({ "agent": "worker", "calls": [{
        "id": id, "name": "tasks",
        "args": serde_json::json!({ "action": "collect", "now": now }).to_string(),
        "future_id_from": "build"
    }] })
}

const FILLER: &str = "I'll wait for the completion notice.";

/// Poll until `condition`; only a hang becomes a failure.
async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// Until `name` is idle with its requests held for a task.
pub(super) async fn held(agents: &Agents, name: &str) -> Held {
    until("the request is held", || {
        agents
            .entry(name)
            .is_some_and(|entry| entry.state == State::Idle && entry.held.is_some())
    })
    .await;
    agents.entry(name).unwrap().held.unwrap()
}

/// The output of `name`'s tool call `id`, from its history.
fn result_of(agents: &Agents, name: &str, id: &str) -> String {
    agents
        .records(name)
        .unwrap()
        .iter()
        .find_map(|record| match record {
            SessionRecord::Item(Item::ToolResult {
                id: call, output, ..
            }) if call == id => Some(output.to_string()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {id}"))
}

fn fold(agents: &Agents, name: &str) -> Durable {
    let journal = agents.entry(name).unwrap().journal.unwrap();
    Durable::fold(&bruh_session_store::load(&journal).unwrap().records)
}

#[tokio::test]
async fn a_turn_that_ends_waiting_on_its_build_does_not_answer_until_the_build_is_in() {
    let (registry, finish) = builds();
    let s = session_with_registry(
        script(serde_json::json!([
            start_build(),
            collect("wait", true),
            { "agent": "worker", "text": FILLER },
            collect("collect", false),
            { "agent": "worker", "text": "Built and committed 34 files." },
        ])),
        registry,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let Sent::Request { id } = s.agents.send(ROOT, "worker", "build it").unwrap() else {
        panic!("a message to a child is a request");
    };

    let held = held(&s.agents, "worker").await;
    assert_eq!(held.requests, [id]);
    assert!(
        s.root.inbox().pending_users().is_empty(),
        "the filler is not the answer: {:?}",
        s.root.inbox().pending_users()
    );
    let entry = s.agents.entry("worker").unwrap();
    assert_eq!(entry.waiting, [ROOT]);
    assert_ne!(entry.last_reply.as_deref(), Some(FILLER));
    let listed = crate::tool::list(&s.agents, ROOT);
    assert!(
        listed.contains(&format!("waiting on task {} for request #{id}", held.task)),
        "{listed}"
    );
    // The hints said what ending the turn would mean.
    let receipt = result_of(&s.agents, "worker", "build");
    assert!(
        receipt.contains("Your answer to request #1 is sent when your turn ends"),
        "{receipt}"
    );
    assert!(receipt.contains(&held.task), "{receipt}");
    let pending = result_of(&s.agents, "worker", "wait");
    assert!(pending.contains("\"ready\":false"), "{pending}");
    assert!(
        pending.contains("Your answer to request #1 waits for it"),
        "{pending}"
    );
    let journaled = fold(&s.agents, "worker");
    assert_eq!(journaled.held.get("1"), Some(&held.task));

    finish.send_replace(true);
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from worker to #1]\nBuilt and committed 34 files."]
    );
    let entry = s.agents.entry("worker").unwrap();
    assert!(entry.held.is_none());
    assert!(entry.waiting.is_empty());
    assert_eq!(
        entry.last_reply.as_deref(),
        Some("Built and committed 34 files.")
    );
    let journaled = fold(&s.agents, "worker");
    assert!(journaled.owed.is_empty() && journaled.held.is_empty());
}

#[tokio::test]
async fn a_task_never_collected_does_not_hold_the_request() {
    let (registry, finish) = builds();
    let s = session_with_registry(
        script(serde_json::json!([
            start_build(),
            { "agent": "worker", "text": "Started the dev server." },
            { "agent": "worker", "text": "(it stopped)" },
        ])),
        registry,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "start the server").unwrap();
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from worker to #1]\nStarted the dev server."]
    );
    assert!(s.agents.entry("worker").unwrap().held.is_none());
    // Its notice later starts a turn that answers nobody.
    finish.send_replace(true);
    until("the notice's turn ran", || {
        s.agents.entry("worker").unwrap().turns == 2
    })
    .await;
    idle(&s.agents).await;
    assert_eq!(s.root.inbox().pending_users().len(), 1);
}

#[tokio::test]
async fn stopping_an_agent_holding_a_request_preserves_its_last_commentary() {
    struct Commentary(Arc<Mock>);
    #[async_trait]
    impl bruh_core::Provider for Commentary {
        fn name(&self) -> &str {
            "mock"
        }
        fn default_model(&self) -> &str {
            "mock-1"
        }
        fn is_final_message(&self, _: &str, item: &Item) -> bool {
            matches!(item, Item::Message { role: Role::Assistant, text, .. } if text != FILLER)
        }
        async fn stream(
            &self,
            req: bruh_core::provider::Request<'_>,
            tx: &bruh_core::EventTx,
        ) -> Result<bruh_core::Response> {
            self.0.stream(req, tx).await
        }
    }
    let (registry, finish) = builds();
    let s = session_with_registry(
        Arc::new(Commentary(script(serde_json::json!([
            start_build(),
            collect("wait", true),
            { "agent": "worker", "text": FILLER },
            { "agent": "worker", "text": "too late" },
        ])))),
        registry,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "build it").unwrap();
    held(&s.agents, "worker").await;
    s.agents.stop(Some(ROOT), "worker").unwrap();
    until("the stop is answered", || {
        !s.root.inbox().pending_users().is_empty()
    })
    .await;
    assert_eq!(
        s.root.inbox().pending_users(),
        [format!(
            "[reply from worker to #1]\nworker was stopped\n\nIts last message before that:\n{FILLER}"
        )]
    );
    let entry = s.agents.entry("worker").unwrap();
    assert!(entry.held.is_none() && entry.waiting.is_empty());
    until("the stop is recorded", || {
        fold(&s.agents, "worker").owed.is_empty()
    })
    .await;
    // The build's notice still runs a turn, which answers nobody.
    finish.send_replace(true);
    until("the notice's turn ran", || {
        s.agents.entry("worker").unwrap().turns == 2
    })
    .await;
    idle(&s.agents).await;
    assert_eq!(s.root.inbox().pending_users().len(), 1);
}

#[tokio::test]
async fn a_new_request_after_a_stop_does_not_inherit_the_stopped_turns_wait() {
    let (registry, finish) = builds();
    let s = session_with_registry(
        script(serde_json::json!([
            start_build(),
            collect("wait", true),
            { "agent": "worker", "text": FILLER },
            { "agent": "worker", "text": "The docs are fine." },
            { "agent": "worker", "text": "(build done)" },
        ])),
        registry,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "build it").unwrap();
    held(&s.agents, "worker").await;
    s.agents.stop(Some(ROOT), "worker").unwrap();
    until("the stop is answered", || {
        s.root.inbox().pending_users().len() == 1
    })
    .await;
    // The build is still running, waited on by the stopped turn; a request
    // whose turn never touches it is answered when that turn ends.
    s.agents.send(ROOT, "worker", "check the docs").unwrap();
    until("the second request is answered", || {
        s.root.inbox().pending_users().len() == 2
    })
    .await;
    assert_eq!(
        s.root.inbox().pending_users()[1],
        "[reply from worker to #2]\nThe docs are fine."
    );
    assert!(s.agents.entry("worker").unwrap().held.is_none());
    finish.send_replace(true);
    until("the notice's turn ran", || {
        s.agents.entry("worker").unwrap().turns == 3
    })
    .await;
    idle(&s.agents).await;
    assert_eq!(s.root.inbox().pending_users().len(), 2);
}

#[tokio::test]
async fn a_request_arriving_while_one_is_held_is_held_with_it() {
    let (registry, finish) = builds();
    let s = session_with_registry(
        script(serde_json::json!([
            start_build(),
            collect("wait", true),
            { "agent": "worker", "text": FILLER },
            { "agent": "worker", "text": "Noted; still building." },
            collect("collect", false),
            { "agent": "worker", "text": "Both done." },
        ])),
        registry,
    );
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    s.agents.send(ROOT, "worker", "build it").unwrap();
    let first = held(&s.agents, "worker").await;
    s.agents
        .send(ROOT, "worker", "and run the tests after")
        .unwrap();
    until("the second request is held too", || {
        let entry = s.agents.entry("worker").unwrap();
        entry.state == State::Idle
            && entry.turns == 2
            && entry
                .held
                .as_ref()
                .is_some_and(|held| held.requests.len() == 2)
    })
    .await;
    let both = s.agents.entry("worker").unwrap().held.unwrap();
    assert_eq!(both.task, first.task);
    assert_eq!(both.requests, [1, 2]);
    assert!(s.root.inbox().pending_users().is_empty());

    finish.send_replace(true);
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from worker to #1, #2]\nBoth done."]
    );
}

#[tokio::test]
async fn a_held_request_stays_held_across_a_restart_and_the_lost_task_wakes_it() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("sessions").join("root.jsonl");
    // A root with a model, whose inbox is where replies arrive.
    let root_agent = Agent::new(
        script(serde_json::json!([])),
        Registry::new(),
        ToolCtx {
            cwd: std::env::temp_dir(),
        },
    );
    let root = root_agent.inbox();
    let (registry, _finish) = builds();
    let first = Agents::new(
        Arc::new(Fixture {
            provider: script(serde_json::json!([
                start_build(),
                collect("wait", true),
                { "agent": "worker", "text": FILLER },
            ])),
        }),
        registry,
        Vec::new(),
        Limits::default(),
    );
    first.attach_root(root.clone(), Some(&journal));
    first.create(ROOT, create_request("worker")).await.unwrap();
    first.send(ROOT, "worker", "build it").unwrap();
    let held_before = held(&first, "worker").await;
    until("the hold is journaled", || {
        fold(&first, "worker").held.contains_key("1")
    })
    .await;
    first.suspend(Duration::from_secs(5)).await;
    assert!(root.pending_users().is_empty());

    let (registry, _finish) = builds();
    let second = Agents::new(
        Arc::new(Fixture {
            provider: script(serde_json::json!([
                { "agent": "worker", "text": "The build was lost in a restart; rerun it." },
            ])),
        }),
        registry,
        Vec::new(),
        Limits::default(),
    );
    second.attach_root(root.clone(), Some(&journal));
    let (restored, failed) = second.restore().await;
    assert_eq!(restored, ["worker"], "{failed:?}");
    idle(&second).await;
    assert_eq!(
        root.pending_users(),
        ["[reply from worker to #1]\nThe build was lost in a restart; rerun it."],
        "answered once, by the turn the lost task's notice started (held for {})",
        held_before.task
    );
    until("the reply is recorded", || {
        let fold = fold(&second, "worker");
        fold.owed.is_empty() && fold.held.is_empty()
    })
    .await;
}

/// Builds every agent as `Fixture` does and keeps the task table of the last
/// one, so a test can act as that agent's own background script.
struct Capturing {
    provider: Arc<dyn bruh_core::Provider>,
    tasks: std::sync::Mutex<BTreeMap<String, bruh_core::task::Tasks>>,
}

impl Capturing {
    fn tasks(&self, name: &str) -> bruh_core::task::Tasks {
        self.tasks.lock().unwrap()[name].clone()
    }
}

/// `session_with_registry`, building agents with [`Capturing`].
fn capturing_session(
    provider: Arc<dyn bruh_core::Provider>,
    base: Registry,
) -> (super::Session, Arc<Capturing>) {
    let dir = tempfile::tempdir().unwrap();
    let script_tool = Arc::new(bruh_script::TypeScriptTool::default());
    let _ = base.register(script_tool.clone(), script_tool.definition());
    let factory = Arc::new(Capturing {
        provider: provider.clone(),
        tasks: Default::default(),
    });
    let agents = Agents::new(
        factory.clone(),
        base.clone(),
        vec!["tasks".into()],
        Limits::default(),
    );
    agents.register_tools(&base, ROOT).unwrap();
    let root = Agent::new(
        provider,
        base,
        ToolCtx {
            cwd: dir.path().into(),
        },
    )
    .with_system("base prompt");
    let journal = dir.path().join("sessions").join("root.jsonl");
    agents.attach_root(root.inbox(), Some(&journal));
    (
        super::Session {
            agents,
            root,
            _dir: dir,
            journal,
        },
        factory,
    )
}

#[async_trait]
impl Factory for Capturing {
    async fn build(&self, build: crate::Build) -> Result<Agent> {
        let agent = Agent::new(
            self.provider.clone(),
            build.tools,
            ToolCtx {
                cwd: build.spec.cwd.clone(),
            },
        )
        .with_system(format!("base prompt\n\n{}", build.preamble));
        self.tasks
            .lock()
            .unwrap()
            .insert(build.spec.name.clone(), agent.tasks().clone());
        Ok(agent)
    }
    fn create_journal(&self, path: &Path, meta: &Meta) -> Result<Box<dyn SessionWriter>> {
        bruh_session_store::create_unlisted(path, meta)
    }
    fn open_journal(&self, path: &Path) -> Result<(Box<dyn SessionWriter>, Vec<SessionRecord>)> {
        let (writer, loaded) = bruh_session_store::open_unlisted(path)?;
        Ok((writer, loaded.records))
    }
    fn providers(&self) -> Option<bruh_core::provider::Providers> {
        let mut providers = bruh_core::provider::Providers::new();
        providers.register(self.provider.clone());
        Some(providers)
    }
}

/// #112: the task a request is held for is cancelled outside a turn (by the
/// agent's own background script). The cancellation wake releases the saved
/// answer, even after an unrelated silent note turn re-held it.
#[tokio::test]
async fn cancellation_wakes_a_held_request_and_releases_its_saved_answer() {
    silent_rehold(false).await;
}

#[tokio::test]
async fn a_request_joining_a_silent_rehold_does_not_inherit_the_saved_answer() {
    silent_rehold(true).await;
}

async fn silent_rehold(add_request: bool) {
    struct QuietFollowup(Arc<Mock>);
    #[async_trait]
    impl bruh_core::Provider for QuietFollowup {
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
            if req.items.iter().any(|item| matches!(item,
                Item::Message { role: Role::User, text, .. } if text.ends_with("\ncheck something else")
            )) {
                // An absent mock step fails a request. A committed blank
                // answer instead ends the turn normally.
                return Ok(bruh_core::Response {
                    items: vec![Item::assistant("")],
                    usage: Default::default(),
                    ttft: None,
                });
            }
            self.0.stream(req, tx).await
        }
    }

    let (registry, _finish) = builds();
    let (s, factory) = capturing_session(
        Arc::new(QuietFollowup(script(serde_json::json!([
            start_build(),
            collect("wait", true),
            { "agent": "worker", "text": FILLER },
            { "agent": "worker" },
            { "agent": "worker" },
        ])))),
        registry,
    );
    let (agents, root) = (&s.agents, s.root.inbox());
    agents.create(ROOT, create_request("worker")).await.unwrap();
    agents.send(ROOT, "worker", "build it").unwrap();
    let held = held(agents, "worker").await;
    let tasks = factory.tasks("worker");
    let id = tasks.parse_public_id(&held.task).unwrap();
    let worker = inbox_of(&agents.shared.table.lock().unwrap(), "worker").unwrap();
    let mut note = PluginInput::runtime("[note from observer]\nNo answer needed.", Vec::new());
    note.origin = Some(MessageOrigin::Agent);
    note.answer_optional = true;
    let mut replies = vec![format!("[reply from worker to #1]\n{FILLER}")];
    if add_request {
        let Sent::Request { id } = agents.send(ROOT, "worker", "check something else").unwrap()
        else {
            panic!("expected a follow-up request");
        };
        replies.push(format!("[reply from worker to #{id}]\n(no reply)"));
    } else {
        worker.push_plugin(note);
    }
    until("the silent note turn re-holds the request", || {
        let entry = agents.entry("worker").unwrap();
        entry.turns == 2 && entry.state == State::Idle && entry.held.is_some()
    })
    .await;
    assert!(root.pending_users().is_empty());
    assert!(tasks.cancel(id));
    assert!(!worker.is_empty(), "cancellation must queue a wake");
    until("the held request is answered", || {
        !root.pending_users().is_empty()
    })
    .await;
    idle(agents).await;
    assert_eq!(root.pending_users(), replies);
    assert!(agents.entry("worker").unwrap().held.is_none());
    let accepted = if add_request {
        "check something else"
    } else {
        "No answer needed."
    };
    assert!(
        agents
            .records("worker")
            .unwrap()
            .iter()
            .any(|record| matches!(record,
        SessionRecord::Item(Item::Message { text, .. }) if text.contains(accepted)))
    );
}

/// #112: the hold covers a descendant's result passed uphill too. A lead that
/// got its digger's reply and ends its turn waiting on its own build does not
/// send its waiting message to its creator; the turn the build's notice starts
/// sends the real result.
#[tokio::test]
async fn a_result_passed_uphill_waits_for_the_task_its_turn_waits_on() {
    let (registry, finish) = builds();
    let lead = |value: serde_json::Value| {
        let mut value = value;
        value["agent"] = "lead".into();
        value
    };
    let provider = Arc::new(super::GatedDigger {
        inner: script(serde_json::json!([
            { "agent": "lead", "calls": [super::call("delegate", serde_json::json!({
                "action": "create", "name": "digger", "task": "find the bug" }))] },
            { "agent": "lead", "text": "Delegated; waiting for results." },
            { "agent": "digger", "text": "Found the bug." },
            lead(start_build()),
            lead(collect("wait", true)),
            { "agent": "lead", "text": FILLER },
            { "agent": "lead", "text": "The build is still running." },
            lead(collect("collect", false)),
            { "agent": "lead", "text": "The fix is ready." },
        ])),
        release: Notify::new(),
    });
    let s = session_with_registry(provider.clone(), registry);
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents.send(ROOT, "lead", "fix it").unwrap();
    until("lead answered the request", || {
        s.agents.entry("lead").unwrap().turns == 1
    })
    .await;
    provider.release.notify_one();
    until("lead waits on its build", || {
        let entry = s.agents.entry("lead").unwrap();
        entry.turns == 2 && entry.state == State::Idle
    })
    .await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from lead to #1]\nDelegated; waiting for results."],
        "the waiting message is not the result"
    );
    assert!(matches!(
        s.agents.send("digger", "lead", "one more detail").unwrap(),
        Sent::Note
    ));
    until("the note's turn ends before the build finishes", || {
        let entry = s.agents.entry("lead").unwrap();
        entry.turns == 3 && entry.state == State::Idle
    })
    .await;
    assert_eq!(s.root.inbox().pending_users().len(), 1);
    finish.send(true).unwrap();
    until("the result goes uphill", || {
        s.root.inbox().pending_users().len() == 2
    })
    .await;
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        [
            "[reply from lead to #1]\nDelegated; waiting for results.",
            "[reply from lead]\nThe fix is ready.",
        ]
    );
}

#[tokio::test]
async fn a_request_number_already_replied_to_is_not_reused_after_restart() {
    let s = session(script(serde_json::json!([])));
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    let journal = s.agents.entry("worker").unwrap().journal.unwrap();
    s.agents.suspend(Duration::from_secs(5)).await;
    // Legacy Stop could acknowledge an unread request without any request
    // Item or accepted fact. The replied number alone must advance allocation.
    let (mut writer, _) = bruh_session_store::open_unlisted(&journal).unwrap();
    writer
        .append_records(&[SessionRecord::Durable(bruh_core::durable::Fact::Replied {
            id: "41".into(),
        })])
        .unwrap();
    drop(writer);
    let restored = Agents::new(
        Arc::new(Fixture {
            provider: script(serde_json::json!([
                { "agent": "worker", "text": "Handled after restart." },
            ])),
        }),
        Registry::new(),
        Vec::new(),
        Limits::default(),
    );
    restored.attach_root(s.root.inbox(), Some(&s.journal));
    let (reopened, failed) = restored.restore().await;
    assert_eq!(reopened, ["worker"], "{failed:?}");
    let Sent::Request { id } = restored.send(ROOT, "worker", "try again").unwrap() else {
        panic!("expected a request");
    };
    assert_eq!(id, 42);
    idle(&restored).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from worker to #42]\nHandled after restart."]
    );
}

/// Cancellation wakes the owner and releases the saved uphill result.
#[tokio::test]
async fn cancellation_wakes_a_held_forward_and_releases_its_saved_result() {
    settle_held_forward(ForwardEnd::CancelAfterNote).await;
}

/// Even an answer to the creator does not replace a prior forward when the
/// new answer is blank. The request and the forward carry different text.
#[tokio::test]
async fn a_creators_blank_answer_does_not_consume_a_held_forward() {
    settle_held_forward(ForwardEnd::Creator("")).await;
}

#[tokio::test]
async fn stopping_a_forward_only_agent_unblocks_the_drain_without_stopping_its_task() {
    settle_held_forward(ForwardEnd::Stop).await;
}

#[tokio::test]
async fn owner_drop_unblocks_a_forward_only_agent() {
    settle_held_forward(ForwardEnd::OwnerDrop).await;
}

#[tokio::test]
async fn stop_after_core_returns_still_settles_a_held_forward() {
    settle_held_forward(ForwardEnd::StopWhileSettling).await;
}

#[tokio::test]
async fn stop_after_a_completion_wake_still_settles_the_forward_as_stopped() {
    settle_held_forward(ForwardEnd::StopDuringRelease).await;
}

#[tokio::test]
async fn a_creators_answer_with_same_text_is_not_forwarded_twice() {
    settle_held_forward(ForwardEnd::Creator("The fix is ready.")).await;
}

#[tokio::test]
async fn late_stop_before_committing_the_first_hold_answers_the_request() {
    late_stop_of_numbered_request(false).await;
}

#[tokio::test]
async fn late_stop_during_a_completion_wake_answers_the_held_request() {
    late_stop_of_numbered_request(true).await;
}

async fn late_stop_of_numbered_request(on_completion: bool) {
    let (registry, finish) = builds();
    let mut steps = vec![
        start_build(),
        collect("wait", true),
        serde_json::json!({"agent": "worker", "text": FILLER}),
    ];
    if on_completion {
        steps.push(serde_json::json!({"agent": "worker", "text": "The build is ready."}));
    }
    steps.push(serde_json::json!({"agent": "worker", "text": "Handled the next request."}));
    let s = session_with_registry(script(steps.into()), registry);
    s.agents
        .create(ROOT, create_request("worker"))
        .await
        .unwrap();
    if on_completion {
        s.agents.send(ROOT, "worker", "build it").unwrap();
        held(&s.agents, "worker").await;
        until("the hold is journaled", || {
            !fold(&s.agents, "worker").held.is_empty()
        })
        .await;
    }
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    *s.agents.shared.settlement_gate.lock().unwrap() = Some(SettlementGate {
        name: "worker".into(),
        entered: entered.clone(),
        release: release.clone(),
    });
    if on_completion {
        finish.send(true).unwrap();
    } else {
        s.agents.send(ROOT, "worker", "build it").unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    s.agents.stop(Some(ROOT), "worker").unwrap();
    s.agents.send(ROOT, "worker", "next request").unwrap();
    release.notify_one();
    until("both numbered requests are answered", || {
        s.root.inbox().pending_users().len() >= 2
    })
    .await;
    idle(&s.agents).await;
    let replies = s.root.inbox().pending_users();
    assert_eq!(replies.len(), 2);
    assert!(
        replies[0].starts_with("[reply from worker to #1]\nworker was stopped"),
        "{replies:?}"
    );
    assert_eq!(
        replies[1],
        "[reply from worker to #2]\nHandled the next request."
    );
    assert!(s.agents.entry("worker").unwrap().held.is_none());
    until("no durable request or hold remains", || {
        let state = fold(&s.agents, "worker");
        state.owed.is_empty() && state.held.is_empty()
    })
    .await;
}

#[tokio::test]
async fn deleting_a_forward_only_agent_notifies_its_creator() {
    settle_held_forward(ForwardEnd::Delete).await;
}

#[tokio::test]
async fn stopping_a_running_cancellation_wake_preserves_a_later_request() {
    settle_held_forward(ForwardEnd::StopCancellationWake { stop_idle: false }).await;
}

#[tokio::test]
async fn idle_stop_preserves_a_request_queued_before_publication() {
    settle_held_forward(ForwardEnd::StopCancellationWake { stop_idle: true }).await;
}

#[derive(Clone, Copy)]
enum ForwardEnd {
    StopCancellationWake { stop_idle: bool },
    CancelAfterNote,
    Delete,
    Creator(&'static str),
    Stop,
    OwnerDrop,
    StopWhileSettling,
    StopDuringRelease,
}

async fn settle_held_forward(end: ForwardEnd) {
    struct Followup(super::GatedDigger, &'static str);
    #[async_trait]
    impl bruh_core::Provider for Followup {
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
            if req.items.iter().any(|item| {
                matches!(item,
                Item::Message { role: Role::User, text, .. } if text.ends_with("\nIs it ready?"))
            }) {
                return Ok(bruh_core::Response {
                    items: vec![Item::assistant(self.1)],
                    usage: Default::default(),
                    ttft: None,
                });
            }
            self.0.stream(req, tx).await
        }
    }

    let (registry, finish) = builds();
    let lead = |value: serde_json::Value| {
        let mut value = value;
        value["agent"] = "lead".into();
        value
    };
    let followup = match end {
        ForwardEnd::Creator(text) => text,
        ForwardEnd::Stop
        | ForwardEnd::OwnerDrop
        | ForwardEnd::StopWhileSettling
        | ForwardEnd::StopDuringRelease
        | ForwardEnd::StopCancellationWake { .. } => "Ready after the old stop.",
        _ => "",
    };
    let provider = Arc::new(Followup(
        super::GatedDigger {
            inner: script(serde_json::json!([
                { "agent": "lead", "calls": [super::call("delegate", serde_json::json!({
                    "action": "create", "name": "digger", "task": "find the bug" }))] },
                { "agent": "lead", "text": "Delegated; waiting for results." },
                { "agent": "digger", "text": "Found the bug." },
                lead(start_build()),
                lead(collect("wait", true)),
                { "agent": "lead", "text": "The bug is found; building the fix." },
                { "agent": "lead", "text": "Noted." },
                { "agent": "lead" },
            ])),
            release: Notify::new(),
        },
        followup,
    ));
    let (s, factory) = capturing_session(provider.clone(), registry);
    s.agents.create(ROOT, create_request("lead")).await.unwrap();
    s.agents.send(ROOT, "lead", "fix it").unwrap();
    until("lead answered the request", || {
        s.agents.entry("lead").unwrap().turns == 1
    })
    .await;
    provider.0.release.notify_one();
    until("lead waits on its build", || {
        let entry = s.agents.entry("lead").unwrap();
        entry.turns == 2 && entry.state == State::Idle
    })
    .await;
    assert_eq!(s.root.inbox().pending_users().len(), 1);
    assert!(
        s.agents.has_pending_turns(),
        "a held forward keeps the run open"
    );
    let result = result_of(&s.agents, "lead", "build");
    let receipt: serde_json::Value =
        serde_json::from_str(result.split("\n\n").next().unwrap()).unwrap();
    let task = receipt["future_id"].as_str().expect("the build's receipt");
    let tasks = factory.tasks("lead");
    let mut replies = vec!["[reply from lead to #1]\nDelegated; waiting for results.".to_owned()];
    let id = tasks.parse_public_id(task).unwrap();
    let saved = "The bug is found; building the fix.";
    let turn = match end {
        ForwardEnd::Delete => {
            s.agents.delete(Some(ROOT), "lead").unwrap();
            replies.push(
                "[reply from lead]
lead was deleted"
                    .into(),
            );
            assert_eq!(s.root.inbox().pending_users(), replies);
            return;
        }
        ForwardEnd::Stop
        | ForwardEnd::OwnerDrop
        | ForwardEnd::StopWhileSettling
        | ForwardEnd::StopDuringRelease
        | ForwardEnd::StopCancellationWake { .. } => {
            let stop_late = matches!(
                end,
                ForwardEnd::StopWhileSettling | ForwardEnd::StopDuringRelease
            );
            let stop_idle = matches!(end, ForwardEnd::StopCancellationWake { stop_idle: true });
            let release = if matches!(end, ForwardEnd::StopCancellationWake { .. }) {
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                let gate = if stop_idle {
                    &s.agents.shared.before_running_gate
                } else {
                    &s.agents.shared.running_gate
                };
                *gate.lock().unwrap() = Some(SettlementGate {
                    name: "lead".into(),
                    entered: entered.clone(),
                    release: release.clone(),
                });
                assert!(tasks.cancel(id));
                tokio::time::timeout(Duration::from_secs(30), entered.notified())
                    .await
                    .expect("the cancellation wake never reached the gate");
                assert_eq!(
                    s.agents.entry("lead").unwrap().state,
                    if stop_idle {
                        State::Idle
                    } else {
                        State::Running
                    },
                );
                Some(release)
            } else if stop_late {
                let entered = Arc::new(Notify::new());
                let release = Arc::new(Notify::new());
                *s.agents.shared.settlement_gate.lock().unwrap() = Some(SettlementGate {
                    name: "lead".into(),
                    entered: entered.clone(),
                    release: release.clone(),
                });
                if matches!(end, ForwardEnd::StopDuringRelease) {
                    finish.send(true).unwrap();
                } else {
                    assert!(matches!(
                        s.agents.send("digger", "lead", "fyi").unwrap(),
                        Sent::Note
                    ));
                }
                tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                assert_eq!(s.agents.entry("lead").unwrap().state, State::Running);
                Some(release)
            } else {
                None
            };
            let inside_cutoff = if stop_idle {
                let Sent::Request { id } = s.agents.send(ROOT, "lead", "already queued").unwrap()
                else {
                    panic!("expected a numbered request");
                };
                Some(id)
            } else {
                None
            };
            if matches!(end, ForwardEnd::OwnerDrop) {
                drop(s.agents.own(ROOT, "lead").unwrap());
            } else {
                s.agents.stop(Some(ROOT), "lead").unwrap();
            }
            // Queue before the driver can observe Stop (and, for the late
            // case, before it settles the stopped turn at all).
            let Sent::Request { id: next } = s.agents.send(ROOT, "lead", "Is it ready?").unwrap()
            else {
                panic!("expected a fresh request");
            };
            let release_was_gated = release.is_some();
            if let Some(release) = release {
                release.notify_one();
            }
            until(
                "the stopped forward and the fresh answer both arrive",
                || {
                    s.root.inbox().pending_users().len() >= 3 + usize::from(stop_idle)
                        && !s.agents.has_pending_turns()
                },
            )
            .await;
            if matches!(
                end,
                ForwardEnd::StopDuringRelease | ForwardEnd::StopCancellationWake { .. }
            ) {
                assert_ne!(tasks.state(id), Some(bruh_core::task::State::Running));
            } else {
                assert_eq!(tasks.state(id), Some(bruh_core::task::State::Running));
            }
            assert_eq!(
                s.agents.entry("lead").unwrap().turns,
                if release_was_gated { 4 } else { 3 }
            );
            if let Some(id) = inside_cutoff {
                replies.push(format!("[reply from lead to #{id}]\nlead was stopped"));
            }
            replies.push(format!(
                "[reply from lead]\nlead was stopped\n\nIts last message before that:\n{saved}"
            ));
            replies.push(format!(
                "[reply from lead to #{next}]\nReady after the old stop."
            ));
            assert_eq!(s.root.inbox().pending_users(), replies);
            return;
        }
        ForwardEnd::Creator(text) => {
            assert!(tasks.cancel(id));
            let Sent::Request { id } = s.agents.send(ROOT, "lead", "Is it ready?").unwrap() else {
                panic!("a creator's message to its child is a request");
            };
            let answer = if text.is_empty() { "(no reply)" } else { text };
            replies.push(format!("[reply from lead to #{id}]\n{answer}"));
            if text.is_empty() {
                replies.push(format!("[reply from lead]\n{saved}"));
            }
            3
        }
        ForwardEnd::CancelAfterNote => {
            assert!(matches!(
                s.agents.send("digger", "lead", "fyi").unwrap(),
                Sent::Note
            ));
            until("lead answers the note while still waiting", || {
                let entry = s.agents.entry("lead").unwrap();
                entry.turns == 3 && entry.state == State::Idle
            })
            .await;
            assert_eq!(s.root.inbox().pending_users().len(), 1);
            assert!(s.agents.has_pending_turns());
            replies.push(format!("[reply from lead]\n{saved}"));
            assert!(tasks.cancel(id));
            let lead = inbox_of(&s.agents.shared.table.lock().unwrap(), "lead").unwrap();
            assert!(!lead.is_empty(), "cancellation must queue a wake");
            4
        }
    };
    until("the held forward goes uphill", || {
        s.agents.entry("lead").unwrap().turns >= turn
    })
    .await;
    idle(&s.agents).await;
    assert_eq!(s.root.inbox().pending_users(), replies);
}
