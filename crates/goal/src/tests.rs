use super::*;
use bruh_core::event::{self, Event, EventTx};
use bruh_core::item::MessageOrigin;
use bruh_core::plugin::Commands;
use bruh_core::provider::{Instance, ProviderId};
use bruh_core::{
    Agent, AuxiliaryRequest, Inbox, Provider, Registry, Request, Response, ToolCtx, Usage,
};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
enum Step {
    Reply(Vec<Item>),
    Queue(String, Vec<Item>),
    Pending,
    Held(Arc<Hold>, Vec<Item>),
    Fail,
}
fn answer(text: &str) -> Step {
    Step::Reply(vec![Item::assistant(text)])
}
fn verdict(status: &str) -> Step {
    answer(&serde_json::json!({"status":status, "reason":"Observed evidence", "next_step": if status == "continue" { "Run the missing test" } else { "" }}).to_string())
}
fn calls() -> Step {
    Step::Reply(vec![
        Item::assistant("working"),
        Item::ToolCall {
            id: "test-call".into(),
            name: "missing-tool".into(),
            args: "{}".into(),
            opaque: None,
        },
    ])
}
struct Scripted {
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<AuxiliaryRequest>>,
    input: Mutex<Option<(Inbox, Commands)>>,
    schema: bool,
    waiting: tokio::sync::Notify,
}
#[async_trait]
impl Provider for Scripted {
    fn name(&self) -> &str {
        "script"
    }
    fn default_model(&self) -> &str {
        "test-model"
    }
    fn supports_json_schema(&self) -> bool {
        self.schema
    }
    async fn stream(&self, req: Request<'_>, tx: &EventTx) -> Result<Response> {
        self.validate_output(&req.output)?;
        let checking = req.output.json_schema.is_some();
        self.seen.lock().unwrap().push(AuxiliaryRequest {
            model: Some(req.model.into()),
            system: req.system.into(),
            items: req.items.to_vec(),
            tools: req.tools.to_vec(),
            effort: req.effort.map(String::from),
            output: req.output.clone(),
            ..Default::default()
        });
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected provider request");
        let items = match step {
            Step::Reply(items) => items,
            Step::Queue(text, items) => {
                let input = self.input.lock().unwrap();
                let (inbox, commands) = input.as_ref().unwrap();
                if let Some(output) = commands.prepare(&text)? {
                    if let Some(input) = output.input {
                        inbox.push_plugin(input);
                    }
                    if let Some(control) = output.control {
                        inbox.push_control(control);
                    }
                } else {
                    inbox.push_user(text);
                }
                items
            }
            Step::Held(hold, items) => {
                hold.wait().await;
                items
            }
            Step::Pending => {
                self.waiting.notify_one();
                std::future::pending().await
            }
            Step::Fail => anyhow::bail!("incomplete provider response"),
        };
        for item in &items {
            if let Item::Message { text, .. } = item {
                let _ = tx.send(Event::TextDelta(text.clone()));
            }
        }
        Ok(Response {
            items,
            usage: Usage {
                input: if checking { 900 } else { 100 },
                output: 10,
                ..Default::default()
            },
            ttft: None,
        })
    }
}
fn setup(steps: Vec<Step>, schema: bool) -> (Agent, Arc<Scripted>) {
    let provider = Arc::new(Scripted {
        steps: Mutex::new(steps.into()),
        seen: Mutex::default(),
        input: Mutex::default(),
        schema,
        waiting: tokio::sync::Notify::new(),
    });
    let agent = Agent::new(
        provider.clone(),
        Registry::new(),
        ToolCtx { cwd: ".".into() },
    )
    .with_system("test system")
    .with_plugin("goal", install)
    .unwrap();
    *provider.input.lock().unwrap() = Some((agent.inbox(), agent.commands()));
    (agent, provider)
}
fn goal(agent: &Agent) -> Goal {
    Projection::from_log(agent.records()).unwrap().0.unwrap()
}
fn drain(mut rx: bruh_core::EventRx) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn no_goal_adds_no_requests_and_inspect_clear_do_not_start_work() {
    let (mut agent, provider) = setup(vec![answer("done")], true);
    let (tx, rx) = event::channel();
    agent.run(":goal", &tx).await.unwrap();
    agent.run(":goal clear", &tx).await.unwrap();
    assert!(provider.seen.lock().unwrap().is_empty());
    assert!(agent.items().is_empty());
    agent.run("ordinary question", &tx).await.unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 1);
    assert_eq!(
        drain(rx)
            .iter()
            .filter(|e| matches!(e, Event::TurnEnd))
            .count(),
        1
    );
}

#[tokio::test]
async fn achieved_uses_private_strict_request_and_latches_without_replacing_context_usage() {
    let (mut agent, provider) = setup(
        vec![answer("done"), verdict("achieved"), answer("later")],
        true,
    );
    let (tx, rx) = event::channel();
    agent.run(":goal pass tests", &tx).await.unwrap();
    assert_eq!(goal(&agent).status, Status::Achieved);
    assert_eq!(agent.human_turns(), 0);
    assert_eq!(agent.cost().context, 100);
    assert_eq!(agent.cost().output, 20);
    {
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].output.tool_choice, ToolChoice::None);
        assert_eq!(
            seen[1].output.json_schema.as_ref().unwrap().name,
            "goal_check"
        );
        assert!(seen[1].effort.is_none());
        assert_eq!(seen[1].system, seen[0].system);
        assert_eq!(&seen[1].items[..seen[0].items.len()], seen[0].items);
        assert!(matches!(
            seen[1].items.last(),
            Some(Item::Message {
                role: Role::User,
                ..
            })
        ));
    }
    let events = drain(rx);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::TurnEnd))
            .count(),
        1
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Phase(bruh_core::state::Phase::CheckingStop)))
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::TextDelta(text) if text.contains("next_step")))
    );
    assert!(
        !agent
            .items()
            .iter()
            .any(|item| matches!(item, Item::Message {text,..} if text.contains("next_step")))
    );
    agent.run("another question", &tx).await.unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn checker_diagnostics_retain_named_provider_identity() {
    let (mut agent, provider) = setup(vec![answer("done"), verdict("achieved")], true);
    agent
        .switch_provider(Arc::new(Instance::new("account-1".into(), provider)))
        .unwrap();
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    let call = agent
        .records()
        .iter()
        .find_map(|record| match record {
            SessionRecord::Auxiliary(call) if call.purpose == "goal_check" => Some(call),
            _ => None,
        })
        .expect("the goal checker recorded its provider call");
    assert_eq!(call.provider, ProviderId::new("script", "account-1"));
    assert_eq!(
        serde_json::to_value(call).unwrap()["provider"],
        serde_json::json!({"type": "script", "name": "account-1"})
    );
}

#[derive(Default)]
struct Journal {
    batches: Arc<Mutex<Vec<Vec<SessionRecord>>>>,
    reject_check: bool,
}
impl bruh_core::session::SessionWriter for Journal {
    fn path(&self) -> &Path {
        Path::new("goal-test-session")
    }
    fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
        if self.reject_check
            && records
                .iter()
                .any(|r| matches!(r, SessionRecord::Plugin(p) if p.payload["event"] == "checked"))
        {
            anyhow::bail!("injected journal failure");
        }
        self.batches.lock().unwrap().push(records.to_vec());
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn continuation_is_atomic_runtime_input_and_reenters_tools_before_next_check() {
    let (agent, provider) = setup(
        vec![
            answer("done"),
            verdict("continue"),
            calls(),
            answer("fixed"),
            verdict("achieved"),
        ],
        true,
    );
    let journal = Journal::default();
    let batches = journal.batches.clone();
    let mut agent = agent.with_session(Box::new(journal));
    let (tx, rx) = event::channel();
    agent.run(":goal pass tests", &tx).await.unwrap();
    assert_eq!(goal(&agent).continuations, 1);
    assert_eq!(goal(&agent).status, Status::Achieved);
    assert_eq!(agent.human_turns(), 0);
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 5);
    assert!(seen[2].output.json_schema.is_none());
    assert!(
        seen[3]
            .items
            .iter()
            .any(|item| matches!(item, Item::ToolResult { is_error: true, .. }))
    );
    let batches = batches.lock().unwrap();
    assert!(batches.iter().any(|batch| {
        batch.iter().any(|r| matches!(r, SessionRecord::Plugin(p) if p.payload["event"] == "checked" && p.payload["continuations"] == 1)) &&
        batch.iter().any(|r| matches!(r, SessionRecord::Item(Item::Message {origin:Some(MessageOrigin::Runtime),..})))
    }));
    assert_eq!(
        drain(rx)
            .iter()
            .filter(|e| matches!(e, Event::TurnEnd))
            .count(),
        1
    );
}

#[tokio::test]
async fn limit_allows_five_continuations_and_one_last_evaluation() {
    for success in [false, true] {
        let mut steps = Vec::new();
        for _ in 0..5 {
            steps.extend([answer("done"), verdict("continue")]);
        }
        steps.extend([
            answer("last"),
            verdict(if success { "achieved" } else { "continue" }),
        ]);
        let (mut agent, provider) = setup(steps, true);
        agent
            .run(":goal pass tests", &event::channel().0)
            .await
            .unwrap();
        assert_eq!(provider.seen.lock().unwrap().len(), 12);
        let goal = goal(&agent);
        assert_eq!(goal.continuations, 5);
        assert_eq!(
            goal.status,
            if success {
                Status::Achieved
            } else {
                Status::Paused
            }
        );
        if !success {
            assert!(goal.reason.contains("continuation_limit"));
        }
    }
}

#[tokio::test]
async fn bad_checker_output_and_errors_pause_without_continuation() {
    for check in [answer("not JSON"), calls(), verdict("blocked"), Step::Fail] {
        let (mut agent, provider) = setup(vec![answer("done"), check, answer("ordinary")], true);
        agent
            .run(":goal pass tests", &event::channel().0)
            .await
            .unwrap();
        assert_eq!(goal(&agent).status, Status::Paused);
        assert_eq!(goal(&agent).continuations, 0);
        assert_eq!(provider.seen.lock().unwrap().len(), 2);
        agent
            .run("ordinary question", &event::channel().0)
            .await
            .unwrap();
        assert_eq!(provider.seen.lock().unwrap().len(), 3);
        assert_eq!(goal(&agent).status, Status::Paused);
    }
    let (mut agent, provider) = setup(vec![answer("done")], false);
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 1);
    assert!(goal(&agent).reason.contains("JSON Schema"));
}

#[tokio::test]
async fn failed_main_response_never_checks_and_explicit_resume_resets_budget() {
    let (mut agent, provider) = setup(
        vec![Step::Fail, answer("resumed"), verdict("achieved")],
        true,
    );
    assert!(
        agent
            .run(":goal pass tests", &event::channel().0)
            .await
            .is_err()
    );
    assert_eq!(provider.seen.lock().unwrap().len(), 1);
    assert_eq!(goal(&agent).status, Status::Paused);
    agent
        .run(":goal resume", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(goal(&agent).status, Status::Achieved);
    assert_eq!(agent.human_turns(), 0);
}

#[tokio::test]
async fn clear_and_human_input_during_evaluation_discard_verdict_but_keep_usage() {
    for clear in [true, false] {
        let reply = match verdict("continue") {
            Step::Reply(items) => items,
            _ => unreachable!(),
        };
        let mut steps = vec![
            answer("old"),
            Step::Queue(
                if clear {
                    ":goal clear"
                } else {
                    "user correction"
                }
                .into(),
                reply,
            ),
        ];
        if !clear {
            steps.extend([answer("corrected"), verdict("achieved")]);
        }
        let (mut agent, provider) = setup(steps, true);
        agent
            .run(":goal pass tests", &event::channel().0)
            .await
            .unwrap();
        assert!(!agent.items().iter().any(|item| matches!(
            item,
            Item::Message {
                origin: Some(MessageOrigin::Runtime),
                ..
            }
        )));
        assert_eq!(agent.cost().output, if clear { 20 } else { 40 });
        assert_eq!(
            provider.seen.lock().unwrap().len(),
            if clear { 2 } else { 4 }
        );
        if clear {
            assert!(Projection::from_log(agent.records()).unwrap().0.is_none());
        } else {
            assert_eq!(goal(&agent).continuations, 0);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn checker_deadline_pauses_and_records_failed_auxiliary_diagnostic() {
    let (mut agent, provider) = setup(vec![answer("done"), Step::Pending], true);
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    assert!(goal(&agent).reason.contains("timed out"));
    assert!(agent.records().iter().any(
        |record| matches!(record, SessionRecord::Auxiliary(call) if call.purpose == "goal_check")
    ));
    assert_eq!(agent.cost().output, 10);
}

#[tokio::test]
async fn cancellation_drops_checker_and_recovery_requires_explicit_resume() {
    let (mut agent, provider) = setup(vec![answer("done"), Step::Pending], true);
    let (tx, _) = event::channel();
    {
        let run = agent.run(":goal pass tests", &tx);
        tokio::pin!(run);
        tokio::select! {
            _ = provider.waiting.notified() => {},
            result = &mut run => panic!("finished unexpectedly: {result:?}"),
        }
    }
    let crashed = agent.records().to_vec();
    agent.interrupt("user interrupted").unwrap();
    assert_eq!(agent.phase(), bruh_core::state::Phase::Idle);
    assert_eq!(goal(&agent).status, Status::Paused);
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    let (mut recovered, recovered_provider) = setup(vec![], true);
    recovered.resume(crashed).unwrap();
    assert_eq!(goal(&recovered).status, Status::Paused);
    assert!(goal(&recovered).reason.contains("restored"));
    assert!(!recovered.run_pending(&tx).await.unwrap());
    assert!(recovered_provider.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_journal_acceptance_cannot_apply_verdict_or_continue() {
    let (agent, provider) = setup(vec![answer("done"), verdict("continue")], true);
    let mut agent = agent.with_session(Box::new(Journal {
        reject_check: true,
        ..Default::default()
    }));
    let error = agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("injected journal failure"));
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    assert_eq!(goal(&agent).continuations, 0);
    assert_eq!(goal(&agent).status, Status::Active);
    assert!(!agent.items().iter().any(|item| matches!(
        item,
        Item::Message {
            origin: Some(MessageOrigin::Runtime),
            ..
        }
    )));
}

#[test]
fn strict_verdict_validation_and_command_bounds() {
    for text in [
        r#"{"status":"achieved","reason":"yes","next_step":"","extra":true}"#,
        r#"{"status":"achieved","reason":"yes"}"#,
        r#"{"status":"continue","reason":"missing","next_step":" "}"#,
        r#"{"status":"blocked","reason":"missing","next_step":"do it"}"#,
        r#"{"status":"achieved","reason":" ","next_step":""}"#,
        r#"{"status":"maybe","reason":"yes","next_step":""}"#,
        "```json\n{}\n```",
        "{} trailing",
    ] {
        assert!(Verdict::parse(&[Item::assistant(text)]).is_err(), "{text}");
    }
    assert!(command(&"x".repeat(MAX_GOAL + 1), &[]).is_err());
    assert!(command("set", &[]).is_err());
    assert!(command("  set  ", &[]).is_err());
    assert!(command("resume", &[]).is_err());
    assert!(command("  resume  ", &[]).is_err());
    assert!(command("set clear", &[]).unwrap().control.is_some());
    assert!(command("  set\tclear  ", &[]).unwrap().control.is_some());
    let cleared = command("  clear", &[]).unwrap().control.unwrap();
    assert!(!cleared.wake);
    assert_eq!(cleared.records[0].payload["event"], "clear");
    let inspected = command("   ", &[]).unwrap();
    assert!(inspected.control.is_none());
    assert_eq!(inspected.message, "No goal is set.");
}

#[tokio::test]
async fn extra_whitespace_before_clear_or_resume_does_not_set_a_goal() {
    let (mut agent, provider) = setup(vec![answer("blocked"), verdict("blocked")], true);
    let (tx, _) = event::channel();
    agent.run(":goal  clear", &tx).await.unwrap();
    assert!(provider.seen.lock().unwrap().is_empty());
    assert!(Projection::from_log(agent.records()).unwrap().0.is_none());

    agent.run(":goal pass tests", &tx).await.unwrap();
    assert_eq!(goal(&agent).status, Status::Paused);
    provider
        .steps
        .lock()
        .unwrap()
        .extend([answer("resumed"), verdict("achieved")]);
    agent.run(":goal  resume", &tx).await.unwrap();
    assert_eq!(goal(&agent).status, Status::Achieved);
    assert_eq!(goal(&agent).text, "pass tests");

    agent.run(":goal  clear", &tx).await.unwrap();
    assert!(Projection::from_log(agent.records()).unwrap().0.is_none());
    assert_eq!(provider.seen.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn replacement_during_check_cannot_complete_the_old_goal() {
    let reply = match verdict("achieved") {
        Step::Reply(items) => items,
        _ => unreachable!(),
    };
    let (mut agent, provider) = setup(
        vec![
            answer("old"),
            Step::Queue(":goal new criterion".into(), reply),
            answer("new"),
            verdict("achieved"),
        ],
        true,
    );
    agent
        .run(":goal old criterion", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 4);
    assert_eq!(goal(&agent).text, "new criterion");
    assert_eq!(goal(&agent).status, Status::Achieved);
    assert_eq!(agent.human_turns(), 0);
    assert_eq!(
        agent
            .records()
            .iter()
            .filter(|r| matches!(r, SessionRecord::Plugin(p) if p.payload["event"] == "checked"))
            .count(),
        1
    );
}

struct SmallCheckpoint;
#[async_trait]
impl bruh_core::Compactor for SmallCheckpoint {
    async fn compact(
        &mut self,
        history: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        let human = history
            .iter()
            .rev()
            .find(|item| item.is_human_input())
            .unwrap()
            .clone();
        let mut out = vec![
            Item::user_from("checkpoint", Some(MessageOrigin::Compaction)),
            human,
        ];
        out.extend_from_slice(&history[history.len() - 2..]);
        Ok(Some(out))
    }
}

#[tokio::test]
async fn compaction_and_replay_preserve_goal_count_and_human_instruction() {
    let (agent, _) = setup(
        vec![
            answer("older"),
            answer("done"),
            verdict("continue"),
            answer("needs input"),
            verdict("blocked"),
        ],
        true,
    );
    let mut agent = agent
        .with_plugin("checkpoint", |host| host.compactor(SmallCheckpoint))
        .unwrap();
    let (tx, _) = event::channel();
    agent.run("older instruction", &tx).await.unwrap();
    agent.run(":goal pass tests", &tx).await.unwrap();
    assert_eq!(goal(&agent).continuations, 1);
    agent.compact(&tx).await.unwrap();
    assert_eq!(
        agent
            .items()
            .iter()
            .filter(|item| item.is_human_input())
            .count(),
        1
    );
    assert!(
        matches!(&agent.items()[1], Item::Message {text, origin:None, ..} if text == "older instruction")
    );
    assert!(agent.context_items().unwrap().iter().any(
        |item| matches!(item, Item::Message {text,..} if text.contains("Session goal (paused)"))
    ));
    let records = agent.records().to_vec();
    let (mut recovered, provider) = setup(vec![answer("resumed"), verdict("achieved")], true);
    recovered.resume(records.clone()).unwrap();
    assert_eq!(recovered.records(), records);
    assert_eq!(goal(&recovered).continuations, 1);
    assert_eq!(goal(&recovered).status, Status::Paused);
    assert_eq!(recovered.cost().context, 100);
    assert_eq!(recovered.cost().output, 50);
    assert!(!recovered.run_pending(&tx).await.unwrap());
    recovered.run(":goal resume", &tx).await.unwrap();
    assert_eq!(goal(&recovered).continuations, 0);
    assert_eq!(goal(&recovered).status, Status::Achieved);
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    assert_eq!(recovered.human_turns(), 1);
}

struct CaptureGate(Arc<Mutex<Vec<String>>>);
#[async_trait]
impl bruh_core::ToolGate for CaptureGate {
    async fn check(&self, call: &bruh_core::ToolGateCall) -> Result<bruh_core::GateDecision> {
        self.0.lock().unwrap().push(call.user_request.clone());
        Ok(bruh_core::GateDecision::Deny {
            reason: "not authorized".into(),
        })
    }
}
#[tokio::test]
async fn continuation_obeys_tool_gates_and_feedback_is_not_human_authority() {
    let tool_call = Step::Reply(vec![Item::ToolCall {
        id: "sleep-call".into(),
        name: "sleep".into(),
        args: r#"{"ms":0}"#.into(),
        opaque: None,
    }]);
    let (agent, _) = setup(
        vec![
            answer("done"),
            verdict("continue"),
            tool_call,
            answer("blocked"),
            verdict("blocked"),
        ],
        true,
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut agent = agent
        .with_plugin("gated", |host| {
            host.tool(
                Arc::new(bruh_core::mock::Sleep),
                bruh_core::mock::Sleep.definition(),
            )?;
            host.tool_gate(CaptureGate(seen.clone()));
            Ok(())
        })
        .unwrap();
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["pass tests"]);
    assert!(agent.items().iter().any(|item| matches!(
        item,
        Item::ToolResult {
            synthetic: Some(bruh_core::Synthetic::NeverRan),
            ..
        }
    )));
    assert_eq!(goal(&agent).status, Status::Paused);
}

struct Fabricated;
#[async_trait]
impl bruh_core::ModelInterceptor for Fabricated {
    async fn intercept(
        &mut self,
        _: bruh_core::ModelCall,
        _: &mut dyn bruh_core::ModelNext,
        _: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        Ok(Response {
            items: vec![Item::assistant("done by middleware")],
            usage: Usage::default(),
            ttft: None,
        })
    }
}
#[tokio::test]
async fn middleware_cannot_bypass_the_stop_check_by_returning_early() {
    let (agent, provider) = setup(vec![verdict("achieved")], true);
    let mut agent = agent
        .with_plugin("fabricated", |host| {
            host.model_interceptor(Fabricated);
            Ok(())
        })
        .unwrap();
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 1);
    assert_eq!(goal(&agent).status, Status::Achieved);
}

#[test]
fn duplicate_stop_policy_and_stale_prepared_resume_are_rejected() {
    let (agent, _) = setup(vec![], true);
    assert!(
        agent
            .with_plugin("duplicate", |host| host.stop_policy(Policy))
            .is_err()
    );
    let mut projection = Projection::default();
    projection
        .apply(
            &SessionRecord::Plugin(
                Fact::Set {
                    text: "old".into(),
                    limit: 5,
                }
                .record(),
            ),
            1,
        )
        .unwrap();
    projection
        .apply(
            &SessionRecord::Plugin(
                Fact::Paused {
                    id: 1,
                    reason: "blocked".into(),
                }
                .record(),
            ),
            2,
        )
        .unwrap();
    projection
        .apply(
            &SessionRecord::Plugin(
                Fact::Set {
                    text: "replacement".into(),
                    limit: 5,
                }
                .record(),
            ),
            3,
        )
        .unwrap();
    assert!(
        projection
            .apply(&SessionRecord::Plugin(Fact::Resume { id: 1 }.record()), 4)
            .is_err()
    );
    assert_eq!(projection.0.as_ref().unwrap().text, "replacement");
}

#[tokio::test(start_paused = true)]
async fn immediate_clear_cancels_a_pending_check_without_waiting_for_its_deadline() {
    let (mut agent, provider) = setup(vec![answer("done"), Step::Pending], true);
    let inbox = agent.inbox();
    let commands = agent.commands();
    let (tx, _) = event::channel();
    let start = tokio::time::Instant::now();
    let (result, ()) = tokio::join!(agent.run(":goal pass tests", &tx), async {
        provider.waiting.notified().await;
        inbox.push_control(
            commands
                .prepare(":goal clear")
                .unwrap()
                .unwrap()
                .control
                .unwrap(),
        );
    });
    result.unwrap();
    assert_eq!(start.elapsed(), std::time::Duration::ZERO);
    assert!(Projection::from_log(agent.records()).unwrap().0.is_none());
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn crash_after_accepted_feedback_does_not_replay_the_continuation() {
    let (mut agent, provider) = setup(
        vec![answer("done"), verdict("continue"), Step::Pending],
        true,
    );
    let (tx, _) = event::channel();
    {
        let run = agent.run(":goal pass tests", &tx);
        tokio::pin!(run);
        tokio::select! {
            _ = provider.waiting.notified() => {},
            result = &mut run => panic!("unexpected completion: {result:?}"),
        }
    }
    assert_eq!(goal(&agent).continuations, 1);
    let (mut restored, provider) = setup(vec![], true);
    restored.resume(agent.records().to_vec()).unwrap();
    assert_eq!(goal(&restored).continuations, 1);
    assert_eq!(goal(&restored).status, Status::Paused);
    assert!(!restored.run_pending(&tx).await.unwrap());
    assert!(provider.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn published_goal_status_and_chat_outcome_follow_accepted_checks_not_prose() {
    use bruh_core::stop::StopOutcome;
    for (check, state, outcome) in [
        (
            verdict("achieved"),
            PluginStatusState::Completed,
            StopOutcome::Completed,
        ),
        (
            verdict("blocked"),
            PluginStatusState::Blocked,
            StopOutcome::Paused,
        ),
        (
            answer("invalid JSON"),
            PluginStatusState::Failed,
            StopOutcome::Failed,
        ),
    ] {
        let (mut agent, _) = setup(vec![answer("I completed everything!"), check], true);
        let commands = agent.commands();
        assert!(commands.statuses().is_empty());
        let (tx, rx) = event::channel();
        agent.run(":goal pass tests", &tx).await.unwrap();
        assert_eq!(
            commands.statuses(),
            [PluginStatus {
                label: "goal".into(),
                description: "pass tests".into(),
                state,
            }]
        );
        let events = drain(rx);
        assert_eq!(events.iter().filter(|event| matches!(event, Event::StopEvaluated { outcome: got, .. } if *got == outcome)).count(), 1);
        let checked = events
            .iter()
            .position(|event| matches!(event, Event::StopEvaluated { .. }))
            .unwrap();
        let end = events
            .iter()
            .position(|event| matches!(event, Event::TurnEnd))
            .unwrap();
        assert!(checked < end);
        let saved = agent.records().to_vec();
        agent.run(":goal clear", &tx).await.unwrap();
        assert!(commands.statuses().is_empty());
        agent.resume(saved).unwrap();
        assert_eq!(commands.statuses()[0].state, state);
        let (tx, rx) = event::channel();
        assert!(!agent.run_pending(&tx).await.unwrap());
        assert!(
            !drain(rx)
                .iter()
                .any(|event| matches!(event, Event::StopEvaluated { .. })),
            "replay announced an old check"
        );
    }
}

#[tokio::test]
async fn pending_check_and_user_interruption_do_not_publish_completed_or_failed() {
    let (mut agent, provider) = setup(vec![answer("completed"), Step::Pending], true);
    let commands = agent.commands();
    let (tx, rx) = event::channel();
    {
        let run = agent.run(":goal pass tests", &tx);
        tokio::pin!(run);
        tokio::select! {
            _ = provider.waiting.notified() => {},
            result = &mut run => panic!("unexpected completion: {result:?}"),
        }
        assert_eq!(commands.statuses()[0].state, PluginStatusState::Working);
    }
    agent.interrupt("interrupted by the user").unwrap();
    assert_eq!(commands.statuses()[0].state, PluginStatusState::Paused);
    assert!(
        !drain(rx)
            .iter()
            .any(|e| matches!(e, Event::StopEvaluated { .. }))
    );
}

#[derive(Default)]
struct Hold {
    started: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl Hold {
    async fn wait(&self) {
        self.started.notify_one();
        self.release.notified().await;
    }
}

fn control(inbox: &Inbox, commands: &Commands, line: &str) {
    let output = commands.prepare(line).unwrap().unwrap();
    assert!(output.input.is_none(), "control became conversation input");
    assert!(
        output.message.is_empty(),
        "acknowledgment preceded acceptance"
    );
    inbox.push_control(output.control.unwrap());
}

async fn status_is(commands: &Commands, description: Option<&str>) {
    let mut changes = commands.subscribe();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let statuses = commands.statuses();
            if statuses.first().map(|status| status.description.as_str()) == description {
                break;
            }
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("goal control waited for model work to finish");
}

#[tokio::test]
async fn controls_commit_during_provider_work_and_coalesce_without_chat_injection() {
    for clear in [false, true] {
        let hold = Arc::new(Hold::default());
        let mut steps = vec![Step::Held(
            hold.clone(),
            vec![Item::assistant("original answer")],
        )];
        if !clear {
            steps.extend([answer("new goal answer"), verdict("achieved")]);
        }
        let (agent, provider) = setup(steps, true);
        let journal = Journal::default();
        let batches = journal.batches.clone();
        let mut agent = agent.with_session(Box::new(journal));
        let inbox = agent.inbox();
        let commands = agent.commands();
        let tx = event::channel().0;
        let (result, ()) = tokio::join!(agent.run("original request", &tx), async {
            hold.started.notified().await;
            control(&inbox, &commands, ":goal first criterion");
            status_is(&commands, Some("first criterion")).await;
            assert!(inbox.pending().is_empty());
            assert!(inbox.pending_users().is_empty());
            assert_eq!(provider.seen.lock().unwrap().len(), 1);
            assert!(batches.lock().unwrap().iter().any(|batch| {
                matches!(batch.as_slice(), [SessionRecord::Plugin(p)] if p.payload["text"] == "first criterion")
            }), "badge preceded the journal commit");
            control(&inbox, &commands, ":goal final criterion");
            status_is(&commands, Some("final criterion")).await;
            if clear {
                control(&inbox, &commands, ":goal clear");
                status_is(&commands, None).await;
            }
            hold.release.notify_one();
        });
        result.unwrap();
        assert_eq!(agent.human_turns(), 1);
        assert_eq!(
            agent
                .items()
                .iter()
                .filter(|item| matches!(
                    item,
                    Item::Message {
                        role: Role::User,
                        ..
                    }
                ))
                .count(),
            1
        );
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), if clear { 1 } else { 3 });
        assert!(!seen[0].items.iter().any(
            |item| matches!(item, Item::Message { text, .. } if text.contains("Session goal"))
        ));
        if !clear {
            assert_eq!(goal(&agent).status, Status::Achieved);
            assert!(seen[1].items.iter().any(|item| matches!(item, Item::Message { text, .. } if text.contains("final criterion"))));
            assert!(!seen[1].items.iter().any(|item| matches!(item, Item::Message { text, .. } if text.contains("first criterion"))));
            // The wakeup has no new input: the goal it carries must follow the
            // answer it arrived during, or the request ends in an assistant
            // prefill, which Anthropic models reject.
            let texts: Vec<_> = seen[1]
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Message { role, text, .. } => Some((*role, text.as_str())),
                    _ => None,
                })
                .collect();
            assert!(
                matches!(texts.as_slice(), [.., (Role::Assistant, "original answer"), (Role::User, goal)] if goal.contains("final criterion")),
                "{texts:?}"
            );
        }
    }
}

#[tokio::test]
async fn resetting_the_same_goal_during_a_request_wakes_with_it_after_the_answer() {
    let hold = Arc::new(Hold::default());
    let (mut agent, provider) = setup(
        vec![
            Step::Held(hold.clone(), vec![Item::assistant("first answer")]),
            answer("second answer"),
            verdict("achieved"),
        ],
        true,
    );
    let inbox = agent.inbox();
    let commands = agent.commands();
    let tx = event::channel().0;
    let (result, ()) = tokio::join!(agent.run(":goal same criterion", &tx), async {
        hold.started.notified().await;
        // Unchanged context text keeps its anchor, before the pending answer.
        control(&inbox, &commands, ":goal same criterion");
        hold.release.notify_one();
    });
    result.unwrap();
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(
        matches!(seen[1].items.as_slice(), [.., Item::Message { role: Role::Assistant, text: answer, .. }, Item::Message { role: Role::User, text: goal, .. }]
            if answer == "first answer" && goal.contains("same criterion")),
        "{:?}",
        seen[1].items
    );
    assert_eq!(goal(&agent).status, Status::Achieved);
}

struct HeldTool(Arc<Hold>);
#[async_trait]
impl bruh_core::tool::Tool for HeldTool {
    async fn run(&self, _: serde_json::Value, _: &ToolCtx) -> bruh_core::tool::ToolOut {
        self.0.wait().await;
        bruh_core::tool::ToolOut::Done(bruh_core::tool::Done::ok("tool finished normally"))
    }
}

#[tokio::test]
async fn controls_overtake_queued_actions_but_do_not_interrupt_tools_or_split_their_results() {
    let hold = Arc::new(Hold::default());
    let (agent, provider) = setup(
        vec![
            Step::Reply(vec![Item::ToolCall {
                id: "held".into(),
                name: "held".into(),
                args: "{}".into(),
                opaque: None,
            }]),
            answer("new goal done"),
            verdict("achieved"),
        ],
        true,
    );
    let mut agent = agent
        .with_plugin("held", |host| {
            host.tool(
                Arc::new(HeldTool(hold.clone())),
                bruh_core::tool::ToolDef {
                    name: "held".into(),
                    description: "test fixture".into(),
                    parameters: serde_json::json!({"type":"object"}),
                    asyncness: Default::default(),
                    concurrency: Default::default(),
                    doc: None,
                },
            )
        })
        .unwrap();
    let commands = agent.commands();
    let inbox = agent.inbox();
    let tx = event::channel().0;
    let (result, ()) = tokio::join!(agent.run(":goal old goal", &tx), async {
        hold.started.notified().await;
        inbox.push_action(bruh_core::action::Action::Effort(None));
        control(&inbox, &commands, ":goal replacement");
        status_is(&commands, Some("replacement")).await;
        assert_eq!(provider.seen.lock().unwrap().len(), 1);
        assert_eq!(inbox.pending().len(), 1, "control appeared as queued chat");
        hold.release.notify_one();
    });
    result.unwrap();
    let seen = provider.seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    let items = &seen[1].items;
    let result = items.iter().position(|item| matches!(item, Item::ToolResult { output, is_error: false, .. } if output == "tool finished normally")).unwrap();
    let context = items.iter().position(|item| matches!(item, Item::Message { text, .. } if text.contains("Session goal (active):\nreplacement"))).unwrap();
    assert!(result < context, "goal context split an open tool exchange");
    assert_eq!(agent.human_turns(), 0);
}

struct HeldMiddleware {
    hold: Arc<Hold>,
    after_leaf: bool,
    held: bool,
}
#[async_trait]
impl bruh_core::ModelInterceptor for HeldMiddleware {
    async fn intercept(
        &mut self,
        call: bruh_core::ModelCall,
        next: &mut dyn bruh_core::ModelNext,
        _: &mut dyn InterceptorCx,
    ) -> Result<Response> {
        if self.held {
            return next.run(call).await;
        }
        self.held = true;
        if self.after_leaf {
            let response = next.run(call).await?;
            self.hold.wait().await;
            Ok(response)
        } else {
            self.hold.wait().await;
            next.run(call).await
        }
    }
}

#[tokio::test]
async fn controls_are_immediate_even_outside_the_provider_leaf() {
    for after_leaf in [false, true] {
        let hold = Arc::new(Hold::default());
        let mut steps = vec![answer("first answer")];
        if after_leaf {
            steps.push(answer("updated answer"));
        }
        steps.push(verdict("achieved"));
        let (agent, provider) = setup(steps, true);
        let mut agent = agent
            .with_plugin("held", |host| {
                host.model_interceptor(HeldMiddleware {
                    hold: hold.clone(),
                    after_leaf,
                    held: false,
                });
                Ok(())
            })
            .unwrap();
        let inbox = agent.inbox();
        let commands = agent.commands();
        let tx = event::channel().0;
        let (result, ()) = tokio::join!(agent.run("initial request", &tx), async {
            hold.started.notified().await;
            control(&inbox, &commands, ":goal updated");
            status_is(&commands, Some("updated")).await;
            assert_eq!(provider.seen.lock().unwrap().len(), usize::from(after_leaf));
            hold.release.notify_one();
        });
        result.unwrap();
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), if after_leaf { 3 } else { 2 });
        let main = &seen[usize::from(after_leaf)];
        assert!(main.items.iter().any(|item| matches!(item, Item::Message { text, .. } if text.contains("Session goal (active):\nupdated"))));
        assert_eq!(goal(&agent).status, Status::Achieved);
        assert_eq!(agent.cost().steps, if after_leaf { 3 } else { 2 });
    }
}

struct HeldCompactor(Arc<Hold>);
#[async_trait]
impl bruh_core::Compactor for HeldCompactor {
    async fn compact(
        &mut self,
        _: &[Item],
        _: &mut dyn InterceptorCx,
    ) -> Result<Option<Vec<Item>>> {
        self.0.wait().await;
        Ok(None)
    }
}

#[tokio::test]
async fn controls_commit_during_manual_compaction_and_clear_withdraws_the_wakeup() {
    let hold = Arc::new(Hold::default());
    let (agent, provider) = setup(vec![answer("first")], true);
    let mut agent = agent
        .with_plugin("held", |host| host.compactor(HeldCompactor(hold.clone())))
        .unwrap();
    let tx = event::channel().0;
    agent.run("original request", &tx).await.unwrap();
    let commands = agent.commands();
    let inbox = agent.inbox();
    let (result, ()) = tokio::join!(agent.compact(&tx), async {
        hold.started.notified().await;
        control(&inbox, &commands, ":goal new goal");
        status_is(&commands, Some("new goal")).await;
        control(&inbox, &commands, ":goal clear");
        status_is(&commands, None).await;
        assert_eq!(provider.seen.lock().unwrap().len(), 1);
        hold.release.notify_one();
    });
    result.unwrap();
    assert!(!agent.run_pending(&tx).await.unwrap());
    assert_eq!(agent.human_turns(), 1);
}

#[tokio::test]
async fn stale_controls_cannot_mutate_or_wake_a_new_session() {
    let (mut agent, provider) = setup(vec![], true);
    let control = agent
        .commands()
        .prepare(":goal old session")
        .unwrap()
        .unwrap()
        .control
        .unwrap();
    agent.resume(vec![]).unwrap();
    agent.inbox().push_control(control);
    assert!(!agent.run_pending(&event::channel().0).await.unwrap());
    assert!(agent.records().is_empty());
    assert!(agent.commands().statuses().is_empty());
    assert!(provider.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_control_keeps_the_live_goal_and_cannot_wake_work() {
    let hold = Arc::new(Hold::default());
    let (mut agent, provider) = setup(
        vec![
            Step::Held(hold.clone(), vec![Item::assistant("done")]),
            verdict("achieved"),
        ],
        true,
    );
    let inbox = agent.inbox();
    let commands = agent.commands();
    let (tx, mut rx) = event::channel();
    let (result, ()) = tokio::join!(agent.run(":goal original", &tx), async {
        hold.started.notified().await;
        let mut bad = commands
            .prepare(":goal invalid")
            .unwrap()
            .unwrap()
            .control
            .unwrap();
        bad.records[0].payload["limit"] = serde_json::json!(0);
        inbox.push_control(bad);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(event) = rx.recv().await {
                if matches!(event, Event::Error(ref text) if text.contains("control rejected")) {
                    return;
                }
            }
            panic!("missing rejection");
        })
        .await
        .unwrap();
        assert_eq!(commands.statuses()[0].description, "original");
        assert_eq!(provider.seen.lock().unwrap().len(), 1);
        hold.release.notify_one();
    });
    result.unwrap();
    assert_eq!(provider.seen.lock().unwrap().len(), 2);
    assert_eq!(goal(&agent).text, "original");
}

#[tokio::test]
async fn failed_control_write_cannot_publish_status_acknowledge_or_start_work() {
    struct Refuse;
    impl bruh_core::session::SessionWriter for Refuse {
        fn path(&self) -> &Path {
            Path::new("refused-goal-session")
        }
        fn append_records(&mut self, _: &[SessionRecord]) -> Result<()> {
            anyhow::bail!("control write failed")
        }
        fn sync(&mut self) -> Result<()> {
            Ok(())
        }
    }
    let (agent, provider) = setup(vec![], true);
    let mut agent = agent.with_session(Box::new(Refuse));
    let (tx, rx) = event::channel();
    assert!(agent.run(":goal not saved", &tx).await.is_err());
    assert!(agent.records().is_empty());
    assert!(agent.commands().statuses().is_empty());
    assert!(provider.seen.lock().unwrap().is_empty());
    assert!(
        !drain(rx)
            .iter()
            .any(|event| matches!(event, Event::Notice { .. }))
    );
}

#[tokio::test]
async fn later_human_input_outranks_goal_intent_and_checker_feedback_for_tool_gates() {
    let (agent, _) = setup(
        vec![
            Step::Queue(
                "Do not change any files".into(),
                vec![Item::assistant("first answer")],
            ),
            answer("second answer"),
            verdict("continue"),
            Step::Reply(vec![Item::ToolCall {
                id: "sleep".into(),
                name: "sleep".into(),
                args: r#"{"ms":0}"#.into(),
                opaque: None,
            }]),
            answer("blocked"),
            verdict("blocked"),
        ],
        true,
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut agent = agent
        .with_plugin("gated", |host| {
            host.tool(
                Arc::new(bruh_core::mock::Sleep),
                bruh_core::mock::Sleep.definition(),
            )?;
            host.tool_gate(CaptureGate(seen.clone()));
            Ok(())
        })
        .unwrap();
    agent
        .run(":goal pass tests", &event::channel().0)
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["Do not change any files"]);
    assert_eq!(agent.human_turns(), 1);
}

#[tokio::test]
async fn resuming_a_goal_preserves_later_human_restrictions_for_tool_gates() {
    let (agent, _) = setup(
        vec![
            answer("blocked"),
            verdict("blocked"),
            answer("restriction accepted"),
            Step::Reply(vec![Item::ToolCall {
                id: "sleep".into(),
                name: "sleep".into(),
                args: r#"{"ms":0}"#.into(),
                opaque: None,
            }]),
            answer("still blocked"),
            verdict("blocked"),
        ],
        true,
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut agent = agent
        .with_plugin("gated", |host| {
            host.tool(
                Arc::new(bruh_core::mock::Sleep),
                bruh_core::mock::Sleep.definition(),
            )?;
            host.tool_gate(CaptureGate(seen.clone()));
            Ok(())
        })
        .unwrap();
    let tx = event::channel().0;
    agent.run(":goal pass tests", &tx).await.unwrap();
    agent.run("Do not change any files", &tx).await.unwrap();
    agent.run(":goal resume", &tx).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), ["Do not change any files"]);
    assert_eq!(agent.human_turns(), 1);
}
