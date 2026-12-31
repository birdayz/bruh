//! Scripts awaiting agents, end to end: the root runs the real `script` tool
//! on mock providers, and its agents answer from the same script of steps.
use super::awaits::{Gated, entered};
use super::*;
use bruh_core::task::State as TaskState;

/// A root with `script`, its `agents` tool and the nested operations behind
/// a script's `agents.spawn` and `agents.ask`.
fn scripted(provider: Arc<Gated>, limits: bruh_script::Limits) -> Session {
    let dir = tempfile::tempdir().unwrap();
    let base = Registry::new();
    let script_tool = Arc::new(bruh_script::TypeScriptTool::new(limits));
    base.register(script_tool.clone(), script_tool.definition())
        .unwrap();
    let agents = Agents::new(
        Arc::new(Fixture {
            provider: provider.clone(),
        }),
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
    Session {
        agents,
        root,
        _dir: dir,
        journal,
    }
}

/// The root's call running `source` as a script.
fn run_script(id: &str, source: &str, background: bool) -> serde_json::Value {
    serde_json::json!({
        "calls": [{
            "id": id,
            "name": "script",
            "args": serde_json::json!({ "source": source, "background": background }).to_string(),
        }]
    })
}

/// The root's call collecting the background script `id` started.
fn collect(id: &str, from: &str) -> serde_json::Value {
    serde_json::json!({
        "calls": [{
            "id": id,
            "name": "tasks",
            "args": r#"{"action":"collect"}"#,
            "future_id_from": from,
        }]
    })
}

fn result_of(agent: &Agent, call: &str) -> serde_json::Value {
    let output = agent
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult { id, output, .. } if id == call => Some(output.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call}"));
    // A collected result ends with its task's duration.
    let body = output.split("\n\nTask duration:").next().unwrap();
    serde_json::from_str(body).unwrap_or_else(|_| serde_json::Value::String(body.to_owned()))
}

/// The script's own value: a string as the model reads it, anything else
/// parsed from its JSON.
fn script_value(agent: &Agent, call: &str) -> serde_json::Value {
    let is_error = agent
        .items()
        .iter()
        .any(|item| matches!(item, Item::ToolResult { id, is_error: true, .. } if id == call));
    let value = result_of(agent, call);
    assert!(!is_error, "script failed: {value}");
    value
}

/// The background script's task, from the receipt its call returned.
fn task_of(s: &Session, call: &str) -> u64 {
    let receipt = result_of(&s.root, call);
    s.root
        .tasks()
        .parse_public_id(receipt["future_id"].as_str().expect("a receipt"))
        .unwrap()
}

async fn finished(s: &Session, task: u64) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while matches!(
            s.root.tasks().state(task),
            Some(TaskState::Queued | TaskState::Running)
        ) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the script never finished");
}

fn agent_messages(items: &[Item], prefix: &str) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match item {
            Item::Message {
                text,
                origin: Some(MessageOrigin::Agent),
                ..
            } if text.starts_with(prefix) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The number root's request to `name` got, read from `name`'s journal:
/// concurrent spawns are numbered in whichever order they reached the table.
fn requested(s: &Session, name: &str) -> u64 {
    let journal = s.agents.entry(name).unwrap().journal.expect("a journal");
    bruh_session_store::load(&journal)
        .unwrap()
        .items
        .iter()
        .find_map(|item| match item {
            Item::Message { text, .. } => text
                .strip_prefix("[request #")
                .and_then(|rest| rest.split_once(" from root]"))
                .and_then(|(id, _)| id.parse().ok()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no request to {name}"))
}

fn replies_anywhere(s: &Session) -> Vec<String> {
    let mut replies = agent_messages(s.root.items(), "[reply");
    replies.extend(
        s.root
            .inbox()
            .pending_users()
            .into_iter()
            .filter(|text| text.starts_with("[reply")),
    );
    replies
}

#[tokio::test]
async fn a_child_replies_before_its_background_script_finishes() {
    let mut launch = run_script(
        "bg",
        "return await agents.spawn({name: 'leaf', wait: true, task: 'Work.'});",
        true,
    );
    launch["agent"] = serde_json::json!("helper");
    let (provider, mut rounds) = Gated::new(
        serde_json::json!([
            launch,
            {"agent": "helper", "text": "Delegated."},
            {"agent": "leaf", "text": "Finished."},
            {"agent": "helper", "text": "Saw the completion."},
        ]),
        &["leaf"],
    );
    let s = scripted(provider.clone(), bruh_script::Limits::default());
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    let reply = s.agents.ask(ROOT, "helper", "Delegate this.").unwrap();
    entered(&mut rounds, "leaf").await;
    // The test releases the leaf *after* the answer: if the watcher needs
    // the background script to drop its event sender, none can progress.
    let answer = tokio::time::timeout(Duration::from_secs(10), reply).await;
    let mut changes = s.agents.subscribe();
    provider.open("leaf");
    assert_eq!(
        answer.expect("child waited for background work").unwrap(),
        "Delegated."
    );
    // Closing a turn's event stream must not cancel the detached script:
    // its completion wakes the helper for a new turn.
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.agents.entry("helper").unwrap().last_reply.as_deref() != Some("Saw the completion.")
        {
            changes.changed().await.unwrap();
        }
    })
    .await
    .expect("background completion never reached the helper");
}

#[tokio::test]
async fn an_awaited_answer_resolves_the_script_once_and_never_reaches_the_inbox() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "return await agents.spawn({name: 'helper', wait: true, task: 'What is it?'});",
                true,
            ),
            { "text": "Started; I will collect it." },
            { "agent": "helper", "text": "It is the answer." },
            collect("c1", "s1"),
            { "text": "done" },
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(script_value(&s.root, "c1"), "It is the answer.");
    assert!(
        replies_anywhere(&s).is_empty(),
        "{:?}",
        replies_anywhere(&s)
    );
    assert_eq!(
        s.agents.entry("helper").unwrap().last_reply.as_deref(),
        Some("It is the answer.")
    );
}

#[tokio::test]
async fn nested_collection_acknowledges_the_staged_reply_only_when_its_result_commits() {
    struct CheckingWriter {
        writer: bruh_core::session_store::DeferredWriter,
        key: Arc<Mutex<Option<String>>>,
        reject: bool,
    }
    impl SessionWriter for CheckingWriter {
        fn path(&self) -> &Path { self.writer.path() }
        fn sync(&mut self) -> Result<()> { self.writer.sync() }
        fn durable_inbox(&self) -> Option<Arc<dyn bruh_core::session::DurableInbox>> { self.writer.durable_inbox() }
        fn set_working(&mut self, working: bool) -> Result<()> { self.writer.set_working(working) }
        fn prepare_working(&mut self) -> Result<()> { self.writer.prepare_working() }
        fn append_records(&mut self, records: &[SessionRecord]) -> Result<()> {
            if records.iter().any(|r| matches!(r, SessionRecord::Item(Item::ToolResult{ id, is_error: false, .. }) if id == "s2")) {
                let expected = self.key.lock().unwrap();
                let expected = expected.as_ref().expect("the staged key was recorded before collection");
                assert!(records.iter().any(|r| matches!(r,
                    SessionRecord::Durable(bruh_core::durable::Fact::InputAccepted { ids }) if ids.contains(expected)
                )), "nested collection must commit its exact staged reply key in the result batch");
                if self.reject { anyhow::bail!("injected collection append failure"); }
            }
            self.writer.append_records(records)
        }
    }
    for (collect, commit) in [(false, false), (true, false), (true, true)] {
        let (provider, _) = Gated::new(
            serde_json::json!([
                run_script("s1", "return await agents.spawn({name: 'helper', wait: true, task: 'answer'});", true),
                {"text": "waiting"},
                {"agent": "helper", "text": "Durable answer."},
                run_script("s2", "const all = await tools.call('tasks', {action: 'list'}); return await tasks.collect(all[0].id);", false),
                {"text": "collected"},
            ]),
            &[],
        );
        let mut s = scripted(provider.clone(), bruh_script::Limits::default());
        std::fs::create_dir_all(s.journal.parent().unwrap()).unwrap();
        let store = Arc::new(bruh_session_store::JsonlStore::new(s._dir.path()).unwrap());
        let meta = Meta {
            provider: bruh_core::Provider::id(&*provider),
            model: "mock-1".into(),
            cwd: s._dir.path().display().to_string(),
        };
        let (writer, _) = bruh_core::session_store::deferred(store, s.journal.clone(), meta);
        let inbox = writer.durable_inbox().unwrap();
        let key = Arc::new(Mutex::new(None));
        s.root = s.root.with_session(Box::new(CheckingWriter { writer, key: key.clone(), reject: !commit }));
        s.agents.attach_root(s.root.inbox(), Some(&s.journal));
        let (tx, _rx) = bruh_core::event::channel();
        s.root.run("go", &tx).await.unwrap();
        finished(&s, task_of(&s, "s1")).await;
        idle(&s.agents).await;
        let accepted = |root: &Agent| {
            bruh_core::durable::Durable::fold(root.records())
                .accepted
                .iter()
                .any(|id| id.starts_with("agent-reply:"))
        };
        assert!(
            !accepted(&s.root),
            "the task receipt cannot acknowledge a reply"
        );
        let staged = inbox.list().unwrap();
        assert_eq!(staged.len(), 1);
        *key.lock().unwrap() = Some(staged[0].id.clone());
        if collect {
            let result = s.root.run_pending(&tx).await;
            if commit {
                result.unwrap();
                assert_eq!(script_value(&s.root, "s2"), "Durable answer.");
                assert!(accepted(&s.root));
            } else {
                assert!(format!("{:#}", result.unwrap_err()).contains("injected collection append failure"));
                assert!(!accepted(&s.root));
            }
        }
        s.agents.suspend(Duration::from_secs(5)).await;
        let journal = s.journal.clone();
        drop(s.root);
        let (writer, loaded) = bruh_session_store::open_unlisted(&journal).unwrap();
        let mut root = Agent::new(
            provider,
            Registry::new(),
            ToolCtx {
                cwd: s._dir.path().into(),
            },
        )
        .with_session(writer);
        root.recover(loaded.records).unwrap();
        let expected = if commit {
            Vec::new()
        } else {
            vec!["[reply from helper to #1]\nDurable answer."]
        };
        let replies: Vec<_> = root.inbox().pending_users().into_iter()
            .filter(|text| text.starts_with("[reply from helper")).collect();
        assert_eq!(replies, expected);
    }
}

#[tokio::test]
async fn a_spawned_task_settles_once_queued_and_its_answer_reaches_the_inbox() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "return await agents.spawn({name: 'helper', task: 'Take your time.'});",
                false,
            ),
            { "text": "Queued; the reply will wake me." },
            { "agent": "helper", "text": "Finished after all." },
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    entered(&mut entered_rx, "helper").await;
    // The foreground script settled while the helper's turn is still held.
    let value = script_value(&s.root, "s1");
    let text = value.as_str().unwrap();
    assert!(text.starts_with("Created helper ("), "{text}");
    assert!(
        text.ends_with("Request #1 queued for helper. Its final reply will arrive in your inbox."),
        "{text}"
    );
    assert_eq!(s.agents.entry("helper").unwrap().state, State::Running);
    provider.open("helper");
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1]\nFinished after all."]
    );
}

#[tokio::test]
async fn waiting_on_a_spawn_needs_a_task() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "try { await agents.spawn({name: 'helper', wait: true}); return 'spawned'; } \
                 catch (error) { return error.message + ' / ' + (await agents.list()); }",
                false,
            ),
            { "text": "done" },
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let value = script_value(&s.root, "s1");
    let text = value.as_str().unwrap();
    assert!(text.contains("wait: true needs a task"), "{text}");
    assert!(text.contains("No agents"), "{text}");
}

#[tokio::test]
async fn a_script_that_ends_first_leaves_the_answer_in_the_inbox() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "agents.spawn({name: 'helper', wait: true, task: 'Take your time.'}); return 'not waiting';",
                false,
            ),
            { "text": "It runs on its own." },
            { "agent": "helper", "text": "Finished after all." },
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    assert_eq!(script_value(&s.root, "s1"), "not waiting");
    entered(&mut entered_rx, "helper").await;
    provider.open("helper");
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        ["[reply from helper to #1]\nFinished after all."]
    );
}

#[tokio::test]
async fn an_unawaited_spawn_keeps_fast_success_and_failure_for_the_inbox() {
    for failed in [false, true] {
        let helper = if failed {
            serde_json::json!({"agent": "helper", "error": "deliberate failure"})
        } else {
            serde_json::json!({"agent": "helper", "text": "Finished first."})
        };
        let (provider, mut entered_rx) = Gated::new(
            serde_json::json!([
                run_script(
                    "s1",
                    "agents.spawn({name: 'helper', wait: true, task: 'Finish first.'});\
                     return await agents.spawn({name: 'blocker', wait: true, task: 'Wait.'});",
                    true,
                ),
                {"text": "Waiting."},
                helper,
                {"agent": "blocker", "text": "Blocker finished."},
                collect("c1", "s1"),
                {"text": "done"},
            ]),
            &["helper", "blocker"],
        );
        let mut s = scripted(provider.clone(), bruh_script::Limits::default());
        let (tx, _rx) = bruh_core::event::channel();
        s.root.run("go", &tx).await.unwrap();
        let task = task_of(&s, "s1");
        let mut waiting: BTreeSet<String> = ["helper".into(), "blocker".into()].into();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !waiting.is_empty() {
                waiting.remove(&entered_rx.recv().await.unwrap());
            }
        })
        .await
        .expect("both agents start, including the unobserved spawn");
        let mut changed = s.agents.subscribe();
        provider.open("helper");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let helper = s.agents.entry("helper").unwrap();
                if helper.state != State::Running && helper.waiting.is_empty() {
                    break;
                }
                changed.changed().await.unwrap();
            }
        })
        .await
        .expect("the helper finishes while the script is still awaiting the blocker");
        assert_eq!(s.root.tasks().state(task), Some(TaskState::Running));
        assert!(
            replies_anywhere(&s).is_empty(),
            "held until the script ends"
        );
        provider.open("blocker");
        finished(&s, task).await;
        idle(&s.agents).await;
        let replies = replies_anywhere(&s);
        assert_eq!(replies.len(), 1, "{replies:?}");
        assert!(
            replies[0].starts_with(&format!(
                "[reply from helper to #{}]\n",
                requested(&s, "helper")
            )),
            "{replies:?}"
        );
        assert!(
            replies[0].contains(if failed {
                "deliberate failure"
            } else {
                "Finished first."
            }),
            "{replies:?}"
        );
        s.root.run_pending(&tx).await.unwrap();
        assert_eq!(script_value(&s.root, "c1"), "Blocker finished.");
        assert_eq!(replies_anywhere(&s).len(), 1, "no duplicate inbox delivery");
    }
}

#[tokio::test]
async fn a_finished_spawn_can_be_awaited_later_and_repeatedly_without_an_inbox_reply() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "const helper = agents.spawn({name: 'helper', wait: true, task: 'Finish first.'});\
                 await agents.spawn({name: 'blocker', wait: true, task: 'Wait.'});\
                 const concurrent = await Promise.all([helper, helper, helper.then(x => x)]);\
                 return JSON.stringify({concurrent, again: await helper});",
                true,
            ),
            {"text": "Waiting."},
            {"agent": "helper", "text": "Stored answer."},
            {"agent": "blocker", "text": "Blocker finished."},
            collect("c1", "s1"),
            {"text": "done"},
        ]),
        &["blocker"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    entered(&mut entered_rx, "blocker").await;
    let mut changed = s.agents.subscribe();
    tokio::time::timeout(Duration::from_secs(10), async {
        while s
            .agents
            .entry("helper")
            .and_then(|entry| entry.last_reply)
            .as_deref()
            != Some("Stored answer.")
        {
            changed.changed().await.unwrap();
        }
    })
    .await
    .expect("the helper finishes before its result is observed");
    assert_eq!(s.root.tasks().state(task), Some(TaskState::Running));
    assert!(replies_anywhere(&s).is_empty());
    provider.open("blocker");
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(
        script_value(&s.root, "c1"),
        serde_json::json!({
            "concurrent": ["Stored answer.", "Stored answer.", "Stored answer."],
            "again": "Stored answer.",
        })
    );
    assert_eq!(s.agents.entry("helper").unwrap().turns, 1);
    assert!(replies_anywhere(&s).is_empty());
}

#[tokio::test]
async fn cancelling_the_script_stops_the_agents_it_created() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "agents.spawn({name: 'one', wait: true, task: 'Work.'});\
                 return await agents.spawn({name: 'two', wait: true, task: 'Work.'});",
                true,
            ),
            { "text": "Waiting." },
        ]),
        &["one", "two"],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    // Both turns are in flight.
    let mut waiting: BTreeSet<String> = ["one".into(), "two".into()].into();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !waiting.is_empty() {
            waiting.remove(&entered_rx.recv().await.unwrap());
        }
    })
    .await
    .expect("both agents start");
    assert!(s.root.tasks().cancel(task));
    idle(&s.agents).await;
    let mut replies = s.root.inbox().pending_users();
    replies.sort();
    let mut expected = ["one", "two"].map(|name| {
        format!(
            "[reply from {name} to #{}]\n{name} was stopped",
            requested(&s, name)
        )
    });
    expected.sort();
    assert_eq!(replies, expected);
    for name in ["one", "two"] {
        let entry = s.agents.entry(name).unwrap();
        assert_eq!(entry.state, State::Idle, "{name}");
        assert!(entry.waiting.is_empty(), "{name}");
    }
}

#[tokio::test]
async fn failed_and_deleted_agents_reject_the_script() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "const out = [];\
                 for (const name of ['failing', 'doomed']) {\
                   try { out.push(await agents.spawn({name, wait: true, task: 'Work.'})); }\
                   catch (error) { out.push('rejected: ' + error.message); }\
                 }\
                 return JSON.stringify(out);",
                true,
            ),
            { "text": "Waiting." },
            { "agent": "failing", "error": "deliberate failure" },
            collect("c1", "s1"),
            { "text": "done" },
        ]),
        &["doomed"],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    entered(&mut entered_rx, "doomed").await;
    s.agents.delete(Some(ROOT), "doomed").unwrap();
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    let value = script_value(&s.root, "c1");
    let out: Vec<&str> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(out[0].starts_with("rejected: failing failed:"), "{out:?}");
    assert!(out[0].contains("deliberate failure"), "{out:?}");
    assert_eq!(out[1], "rejected: doomed was deleted");
    assert!(
        replies_anywhere(&s).is_empty(),
        "{:?}",
        replies_anywhere(&s)
    );
}

#[tokio::test]
async fn promise_all_over_several_agents_and_asking_one_again() {
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "const names = ['a', 'b', 'c'];\
                 const first = await Promise.all(names.map(name => agents.spawn({name, wait: true, task: 'Your name?'})));\
                 const again = await agents.ask('b', 'Once more?');\
                 await agents.delete('c');\
                 return JSON.stringify({first, again});",
                true,
            ),
            { "text": "Waiting." },
            { "agent": "a", "text": "I am a." },
            { "agent": "b", "text": "I am b." },
            { "agent": "c", "text": "I am c." },
            { "agent": "b", "text": "Still b." },
            collect("c1", "s1"),
            { "text": "done" },
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(
        script_value(&s.root, "c1"),
        serde_json::json!({
            "first": ["I am a.", "I am b.", "I am c."],
            "again": "Still b.",
        })
    );
    assert!(s.agents.entry("c").is_none(), "deleted by name");
    assert!(
        replies_anywhere(&s).is_empty(),
        "{:?}",
        replies_anywhere(&s)
    );
}

#[tokio::test]
async fn a_timed_handoff_returns_the_script_receipt_and_keeps_its_awaited_answer() {
    let args = serde_json::json!({
        "source": "return await agents.spawn({name: 'helper', wait: true, task: 'Work.'});",
        "background_after_ms": 20,
        "timeout_ms": 30000,
    });
    let (provider, mut rounds) = Gated::new(
        serde_json::json!([
            {"calls": [{"id": "fg", "name": "script", "args": args.to_string()}]},
            {"text": "Waiting."},
            {"agent": "helper", "text": "Work done."},
            collect("c1", "fg"),
            {"text": "done"},
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    tokio::time::timeout(Duration::from_secs(10), s.root.run("go", &tx))
        .await
        .expect("foreground did not hand off")
        .unwrap();
    let task = task_of(&s, "fg");
    entered(&mut rounds, "helper").await;
    provider.open("helper");
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(script_value(&s.root, "c1"), "Work done.");
    assert!(replies_anywhere(&s).is_empty());
}

#[tokio::test]
async fn timed_handoff_during_bash_and_job_result_preserves_the_script_continuation() {
    use bruh_core::event::{Event, NestedState};
    use serde_json::json;

    for (nested, expression) in [
        ("bash", "await bash(cmd)"),
        ("tasks", "await (await bash.start(cmd)).result()"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let registry = bruh_core::tools::builtin();
        let tool = Arc::new(bruh_script::TypeScriptTool::default());
        registry.register(tool.clone(), tool.definition()).unwrap();
        let source = format!(
            "const cmd = 'touch ready; while [ ! -f release ]; do sleep 0.02; done; printf done; exit 7';
             const r = {expression}; return 'continued:' + r.exitCode + ':' + r.stdout;"
        );
        let args = json!({"source": source, "background_after_ms": 60000});
        let steps = json!({"steps":[
            {"calls":[{"id":"fg", "name":"script", "args":args.to_string()}]},
            collect("collected", "fg"), {"text":"done"}
        ]});
        let provider = Mock::new(serde_json::from_value(steps).unwrap());
        let mut agent = Agent::new(
            Arc::new(provider),
            registry,
            ToolCtx {
                cwd: dir.path().into(),
            },
        );
        let (tx, mut rx) = bruh_core::event::channel();
        let gate = async {
            loop {
                if let Event::NestedCall {
                    name,
                    state: NestedState::Started,
                    ..
                } = rx.recv().await.unwrap()
                    && name == nested
                {
                    break;
                }
            }
            while !dir.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Neither interpreter startup nor command launch can consume the wait.
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(61)).await;
            tokio::time::resume();
            loop {
                if let Event::ToolEnd { id, output, .. } = rx.recv().await.unwrap()
                    && id == "fg"
                {
                    assert!(output.contains("foreground wait ended"), "{output}");
                    break;
                }
            }
            std::fs::write(dir.path().join("release"), "go").unwrap();
        };
        tokio::time::timeout(Duration::from_secs(90), async {
            let (run, ()) = tokio::join!(agent.run("go", &tx), gate);
            run.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(script_value(&agent, "collected"), "continued:7:done");
        agent.tasks().shutdown(bruh_core::process::GRACE).await;
    }
}

#[tokio::test]
async fn the_real_script_deadline_is_not_restarted_by_timed_handoff() {
    let args = serde_json::json!({
        "source": "await sleep(60000); return 'too late';",
        "background_after_ms": 4000,
        "timeout_ms": 6000,
    });
    let (provider, _) = Gated::new(
        serde_json::json!([
            {"calls": [{"id": "fg", "name": "script", "args": args.to_string()}]},
            collect("collected", "fg"), {"text": "done"},
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    // The engine uses real time. A restarted budget would need at least 10 s.
    tokio::time::timeout(Duration::from_secs(9), s.root.run("go", &tx))
        .await
        .expect("the original six-second deadline must still apply")
        .unwrap();
    let receipt = result_of(&s.root, "fg");
    assert!(receipt["future_id"].is_string(), "{receipt}");
    let error = result_of(&s.root, "collected");
    assert!(
        error
            .to_string()
            .contains("script wall time limit exceeded"),
        "{error}"
    );
}

#[tokio::test]
async fn a_background_script_awaits_longer_than_the_foreground_default() {
    // Without `timeout_ms` the foreground script gets 10 s and the background
    // script gets 60 s. The foreground budget includes interpreter startup,
    // which can take seconds under load. It must leave time for the spawn to
    // finish, or the timeout cancels the spawn instead of releasing the agent.
    let wall_time = Duration::from_secs(10);
    let limits = bruh_script::Limits {
        wall_time,
        background_wall_time: Duration::from_secs(60),
        ..Default::default()
    };
    let source = "return await agents.spawn({name: NAME, wait: true, task: 'Slowly.'});";
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script("fg", &source.replace("NAME", "'quick'"), false),
            run_script("bg", &source.replace("NAME", "'slow'"), true),
            { "text": "Waiting." },
            { "agent": "quick", "text": "Too late for the script." },
            { "agent": "slow", "text": "Worth the wait." },
            collect("c1", "bg"),
            { "text": "done" },
        ]),
        &["quick", "slow"],
    );
    let mut s = scripted(provider.clone(), limits);
    let (tx, _rx) = bruh_core::event::channel();
    let ran = std::time::Instant::now();
    s.root.run("go", &tx).await.unwrap();
    // The foreground script ran its whole limit, no less, before hitting it;
    // its agent was let go.
    let foreground = ran.elapsed();
    eprintln!("foreground script stopped after {foreground:?} (limit {wall_time:?})");
    // At least its limit, and nowhere near the background limit (60 s): a
    // foreground script given that one would also pass the first check.
    assert!(
        foreground >= wall_time && foreground < wall_time * 3,
        "{foreground:?}"
    );
    let fg = result_of(&s.root, "fg");
    assert!(
        fg.as_str()
            .is_some_and(|error| error.contains("wall time limit exceeded")),
        "{fg}"
    );
    // The background script started after the foreground one ended, so
    // before this moment. Waiting another 10 s puts it past the foreground
    // default but still within its own 60 s budget.
    let started_by = std::time::Instant::now();
    let task = task_of(&s, "bg");
    entered(&mut entered_rx, "slow").await;
    tokio::time::sleep_until((started_by + wall_time + Duration::from_millis(500)).into()).await;
    assert_eq!(s.root.tasks().state(task), Some(TaskState::Running));
    provider.open("slow");
    provider.open("quick");
    finished(&s, task).await;
    idle(&s.agents).await;
    assert_eq!(
        s.root.inbox().pending_users(),
        [format!(
            "[reply from quick to #{}]\nToo late for the script.",
            requested(&s, "quick")
        )],
        "the abandoned answer goes to the inbox, the awaited one does not"
    );
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(script_value(&s.root, "c1"), "Worth the wait.");
}

#[tokio::test]
async fn a_childs_note_reaches_the_parent_while_its_script_awaits_the_child() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "return await agents.spawn({name: 'helper', wait: true, task: 'Build it.'});",
                true,
            ),
            { "text": "Waiting for the helper." },
            {
                "agent": "helper",
                "calls": [{
                    "id": "question",
                    "name": "script",
                    "args": serde_json::json!({"source": "return await agents.send('root', 'Owned or borrowed?');"}).to_string()
                }],
            },
            { "text": "Borrowed; it will hear from me." },
            { "agent": "helper", "text": "Built with borrowed strings." },
            collect("c1", "s1"),
            { "text": "done" },
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    // The helper's first round trip asks its creator.
    entered(&mut entered_rx, "helper").await;
    provider.open("helper");
    let inbox = s.root.inbox();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !inbox
            .pending_users()
            .iter()
            .any(|text| text.starts_with("[note from helper]"))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the note never reached the root");
    // The script still awaits; the root handles the note meanwhile.
    assert_eq!(s.root.tasks().state(task), Some(TaskState::Running));
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(
        agent_messages(s.root.items(), "[note from helper]"),
        ["[note from helper]\nOwned or borrowed?"]
    );
    entered(&mut entered_rx, "helper").await;
    provider.open("helper");
    finished(&s, task).await;
    idle(&s.agents).await;
    s.root.run_pending(&tx).await.unwrap();
    assert_eq!(script_value(&s.root, "c1"), "Built with borrowed strings.");
    assert!(
        replies_anywhere(&s).is_empty(),
        "{:?}",
        replies_anywhere(&s)
    );
}

#[tokio::test]
async fn spawn_send_list_models_and_stop_operate_directly_in_the_agents_namespace() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "agents.spawn({name: 'worker', wait: true, task: 'Start working.'});\
                 const idle = await agents.spawn({name: 'spare'});\
                 const sent = await agents.send('spare', 'Second job.');\
                 const listed = await agents.list();\
                 const models = await agents.models({provider:{type:'mock',name:'default'}});\
                 const stopped = await agents.stop('spare');\
                 const deleted = await agents.delete('spare');\
                 return JSON.stringify({idle, sent, listed, models, stopped, deleted});",
                true,
            ),
            { "text": "Spawned in background." },
            { "agent": "worker", "text": "Worker finished in background." },
            collect("c1", "s1"),
            { "text": "done" },
        ]),
        &["worker", "spare"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    let task = task_of(&s, "s1");
    finished(&s, task).await;
    s.root.run_pending(&tx).await.unwrap();
    let v = script_value(&s.root, "c1");
    assert!(
        v["idle"]
            .as_str()
            .unwrap()
            .contains("Created spare (mock/default/mock-1). It is idle"),
        "{v}"
    );
    assert!(
        v["sent"]
            .as_str()
            .unwrap()
            .strip_prefix("Request #")
            .and_then(|value| value.split_once(" queued for spare"))
            .is_some_and(|(id, _)| id.parse::<u64>().is_ok()),
        "{v}"
    );
    assert!(v["listed"].as_str().unwrap().contains("worker —"), "{v}");
    assert!(
        v["models"]
            .as_str()
            .unwrap()
            .contains("mock/default/mock-1"),
        "{v}"
    );
    assert!(
        v["stopped"]
            .as_str()
            .unwrap()
            .contains("Stopping spare's turn"),
        "{v}"
    );
    assert!(
        v["stopped"]
            .as_str()
            .unwrap()
            .contains("Unread requests queued after the turn was marked Running (or after Stop if it came first) stay queued."),
        "{v}"
    );
    assert_eq!(v["deleted"], "Deleted spare.");
    entered(&mut entered_rx, "worker").await;
    provider.open("worker");
    idle(&s.agents).await;
    let pending = s.root.inbox().pending_users();
    assert!(
        pending
            .iter()
            .any(|m| m == "[reply from worker to #1]\nWorker finished in background."),
        "{pending:?}"
    );
}

/// What a script's `agents.ask` and `agents.send` sent is in its
/// presentation, in call order: an asked request with the answer the script
/// took, a failed one with why, a sent one as queued, whose reply then reaches
/// the inbox naming the request it answers; and a child's note to its creator
/// in the child's. An execution record keeps them as they were.
#[tokio::test]
async fn a_scripts_messages_are_presented_with_what_came_back() {
    let mut note = run_script(
        "h1",
        "await agents.send({to: 'root', message: 'FYI root'}); return 'sent';",
        false,
    );
    note["agent"] = serde_json::json!("helper");
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "await agents.spawn({name: 'helper'}); await agents.spawn({name: 'failer'}); \
                 const answer = await agents.ask('helper', 'What is it?'); \
                 let failure = null; \
                 try { await agents.ask('failer', 'Try this.'); } catch (e) { failure = e.message; } \
                 await agents.send({to: 'helper', message: 'Also this.'}); \
                 return JSON.stringify({answer, failure});",
                false,
            ),
            { "agent": "helper", "text": "It is the answer." },
            { "agent": "failer", "error": "deliberate failure" },
            { "text": "done" },
            note,
            { "agent": "helper", "text": "Noted." },
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    idle(&s.agents).await;
    let value = script_value(&s.root, "s1");
    assert_eq!(value["answer"], "It is the answer.");
    let failure = value["failure"]
        .as_str()
        .expect("the ask failed")
        .to_owned();
    assert!(failure.contains("deliberate failure"), "{failure}");
    let messages = |agent: &bruh_core::Agent, call: &str| {
        let presentation = agent
            .items()
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id, presentation, ..
                } if id == call => presentation.clone(),
                _ => None,
            })
            .expect("a presentation");
        let bruh_core::tool::ToolPresentation::CodeExecution(execution) = presentation else {
            panic!("a code execution")
        };
        execution
    };
    let execution = messages(&s.root, "s1");
    use bruh_core::tool::{MessageKind, MessageOutcome, MessageTarget};
    let seen: Vec<_> = execution
        .messages
        .iter()
        .map(|m| {
            (
                m.to.clone(),
                m.kind,
                m.request.as_str(),
                m.body.as_str(),
                m.awaited,
                m.outcome.clone(),
            )
        })
        .collect();
    let to = |name: &str| MessageTarget::Agent(name.into());
    assert_eq!(
        seen,
        [
            (
                to("helper"),
                MessageKind::Request,
                "1",
                "What is it?",
                true,
                Some(MessageOutcome::answer("It is the answer.")),
            ),
            (
                to("failer"),
                MessageKind::Request,
                "2",
                "Try this.",
                true,
                Some(MessageOutcome::failure(&failure)),
            ),
            (
                to("helper"),
                MessageKind::Request,
                "3",
                "Also this.",
                false,
                None
            ),
        ]
    );
    // The child's note to its creator: a note, numbered by nobody, as its
    // journal keeps it with the execution and gives it back.
    let journal = s
        .agents
        .entry("helper")
        .unwrap()
        .journal
        .expect("a journal");
    let loaded = bruh_session_store::load(&journal).unwrap();
    let child = loaded
        .records
        .iter()
        .find_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) if trace.call_id == "h1" => {
                trace.presentation.clone()
            }
            _ => None,
        })
        .expect("the execution record keeps the presentation");
    let bruh_core::tool::ToolPresentation::CodeExecution(child) = child else {
        panic!("a code execution")
    };
    let notes: Vec<_> = child
        .messages
        .iter()
        .map(|m| (m.to.clone(), m.kind, m.request.as_str(), m.awaited))
        .collect();
    assert_eq!(notes, [(to("root"), MessageKind::Note, "", false)]);
    let mut inbox = replies_anywhere(&s);
    inbox.extend(agent_messages(s.root.items(), "[note from helper]"));
    inbox.extend(
        s.root
            .inbox()
            .pending_users()
            .into_iter()
            .filter(|text| text.starts_with("[note")),
    );
    inbox.sort();
    assert_eq!(
        inbox,
        [
            "[note from helper]\nFYI root",
            "[reply from helper to #3]\nNoted."
        ]
    );
    // No handoff ticket goes with a message.
    let journaled = serde_json::to_string(&execution.messages).unwrap();
    assert!(!journaled.contains("handoff"), "{journaled}");
}

/// A script that ends before taking its ask's answer: the card shows the
/// request awaited and without an outcome, and the answer reaches the inbox
/// once, naming that request.
#[tokio::test]
async fn an_ask_the_script_never_took_is_shown_queued_and_answered_in_the_inbox() {
    let (provider, mut entered_rx) = Gated::new(
        serde_json::json!([
            run_script(
                "s1",
                "await agents.spawn({name: 'helper'}); \
                 const pending = agents.ask('helper', 'Later?'); \
                 pending.catch(() => {}); \
                 await new Promise((resolve) => setTimeout(resolve, 300)); \
                 return 'ended';",
                false,
            ),
            { "text": "done" },
            { "agent": "helper", "text": "Later answer." },
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    let (tx, _rx) = bruh_core::event::channel();
    s.root.run("go", &tx).await.unwrap();
    assert_eq!(script_value(&s.root, "s1"), "ended");
    entered(&mut entered_rx, "helper").await;
    provider.open("helper");
    idle(&s.agents).await;
    let presentation = s
        .root
        .items()
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id, presentation, ..
            } if id == "s1" => presentation.clone(),
            _ => None,
        })
        .expect("a presentation");
    let bruh_core::tool::ToolPresentation::CodeExecution(execution) = presentation else {
        panic!("a code execution")
    };
    let seen: Vec<_> = execution
        .messages
        .iter()
        .map(|m| {
            (
                m.request.as_str(),
                m.body.as_str(),
                m.awaited,
                m.outcome.clone(),
            )
        })
        .collect();
    assert_eq!(seen, [("1", "Later?", true, None)]);
    assert_eq!(
        replies_anywhere(&s),
        ["[reply from helper to #1]\nLater answer."]
    );
}

/// Session messages for a real script: `note…` is sent, `forever` is sent
/// and its wait never ends.
struct Peers;
#[async_trait::async_trait]
impl bruh_core::execution::Host for Peers {
    fn operations(&self) -> Vec<bruh_core::execution::Operation> {
        vec![bruh_core::execution::Operation {
            name: "sessions.ask".into(),
            description: "Ask a peer session.".into(),
            input_schema: serde_json::json!({"type":"object","properties":{"body":{"type":"string"}},"required":["body"]}),
            output_schema: Some(serde_json::json!({})),
            mcp: None,
        }]
    }
    async fn call(&self, _: &str, _: serde_json::Value) -> Result<serde_json::Value, String> {
        unreachable!("called through call_with_effects")
    }
    async fn call_with_effects(
        &self,
        _: &str,
        args: serde_json::Value,
    ) -> (
        Result<serde_json::Value, String>,
        Vec<bruh_core::execution::HostEffect>,
    ) {
        use bruh_core::execution::HostEffect;
        use bruh_core::tool::{MessageKind, MessageSent, MessageTarget};
        let body = args["body"].as_str().unwrap();
        let to = MessageTarget::Session {
            id: "s0123456789ab".into(),
            title: String::new(),
        };
        if body.starts_with("note") {
            let sent = MessageSent::new(to, MessageKind::Note, String::new(), body);
            return (
                Ok(serde_json::json!("queued")),
                vec![HostEffect::Message(sent)],
            );
        }
        std::future::pending::<()>().await;
        unreachable!()
    }
}

/// Through the real script tool: a script over the limit lists the first
/// sixteen messages and counts the rest; one whose deadline ends it while an
/// ask waits shows what settled before, in its failed result (the ask left
/// waiting never settled: a known limit, it has no card).
#[tokio::test]
async fn a_real_scripts_presentation_lists_and_counts_and_survives_a_timeout() {
    let timed = |id: &str, source: &str| {
        serde_json::json!({
            "calls": [{
                "id": id,
                "name": "script",
                // Room for the realm to start on a loaded machine; the ask
                // waits forever, so the deadline is what ends it.
                "args": serde_json::json!({ "source": source, "timeout_ms": 5000 }).to_string(),
            }]
        })
    };
    let (provider, _entered) = Gated::new(
        serde_json::json!([
            run_script(
                "many",
                "for (let i = 0; i < 18; i++) await sessions.ask({body: 'note' + String(i).padStart(2, '0')}); \
                 return 'sent';",
                false,
            ),
            timed(
                "late",
                "await sessions.ask({body: 'note'}); await sessions.ask({body: 'forever'}); return 'never';",
            ),
            { "text": "done" },
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    s.root.set_execution_host(Arc::new(Peers));
    let (tx, _rx) = bruh_core::event::channel();
    tokio::time::timeout(Duration::from_secs(60), s.root.run("go", &tx))
        .await
        .expect("the deadline ends the script")
        .unwrap();
    let execution = |call: &str| {
        let presentation = s
            .root
            .items()
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id, presentation, ..
                } if id == call => presentation.clone(),
                _ => None,
            })
            .expect("a presentation");
        let bruh_core::tool::ToolPresentation::CodeExecution(execution) = presentation else {
            panic!("a code execution")
        };
        execution
    };
    let many = execution("many");
    let bodies: Vec<_> = many.messages.iter().map(|m| m.body.clone()).collect();
    assert_eq!(
        bodies,
        (0..16).map(|i| format!("note{i:02}")).collect::<Vec<_>>()
    );
    assert_eq!(many.messages_omitted, 2);
    let late = execution("late");
    assert!(
        late.error
            .as_deref()
            .is_some_and(|e| e.contains("wall time")),
        "{:?}",
        late.error
    );
    let seen: Vec<_> = late
        .messages
        .iter()
        .map(|m| {
            (
                m.body.as_str(),
                m.request.as_str(),
                m.awaited,
                m.outcome.clone(),
            )
        })
        .collect();
    assert_eq!(seen, [("note", "", false, None)]);
}

/// Exercise the real interpreter and agent handoff, not just the handoff
/// table: a timeout or exception after taking an answer must not lose it.
#[tokio::test]
async fn a_script_that_throws_or_times_out_after_taking_a_reply_delivers_it() {
    for (ending, expected) in [
        (
            "throw new Error('after taking the answer');",
            "after taking the answer",
        ),
        (
            "await new Promise(resolve => setTimeout(resolve, 60000));",
            "wall time limit exceeded",
        ),
    ] {
        let source = format!(
            "const reply = await agents.ask('helper', 'What is it?'); \
             if (reply !== 'The answer.') throw new Error('unexpected answer'); \
             console.log('took-answer'); {ending}"
        );
        let call = serde_json::json!({"calls": [{
            "id": "taking", "name": "script",
            "args": serde_json::json!({"source": source, "timeout_ms": 10000}).to_string(),
        }]});
        let (provider, _rounds) = Gated::new(
            serde_json::json!([
                call,
                {"agent": "helper", "text": "The answer."},
                {"text": "Received."},
            ]),
            &[],
        );
        let mut s = scripted(provider, bruh_script::Limits::default());
        s.agents
            .create(ROOT, create_request("helper"))
            .await
            .unwrap();
        let (tx, _rx) = bruh_core::event::channel();
        s.root.run("Find out.", &tx).await.unwrap();
        let result = result_of(&s.root, "taking");
        assert!(
            result.as_str().is_some_and(|text| text.contains("took-answer")),
            "script did not take the answer: {result}"
        );
        assert!(
            result.as_str().is_some_and(|text| text.contains(expected)),
            "{result}"
        );
        assert_eq!(
            replies_anywhere(&s),
            ["[reply from helper to #1]\nThe answer."]
        );
    }
}

#[tokio::test]
async fn cancelling_a_background_script_after_it_takes_a_reply_delivers_it() {
    let (provider, _) = Gated::new(
        serde_json::json!([
            run_script("taking", "const reply = await agents.ask('helper', 'What is it?');\
                if (reply !== 'The answer.') throw new Error('unexpected answer');\
                await agents.spawn({name: 'took-answer'});\
                await new Promise(resolve => setTimeout(resolve, 60000));", true),
            {"agent": "helper", "text": "The answer."},
            {"text": "Pending."},
        ]),
        &[],
    );
    let mut s = scripted(provider, bruh_script::Limits::default());
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.root
        .run("Find out.", &bruh_core::event::channel().0)
        .await
        .unwrap();
    let task = task_of(&s, "taking");
    tokio::time::timeout(Duration::from_secs(10), async {
        while s.agents.entry("took-answer").is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the script did not take the answer");
    assert!(replies_anywhere(&s).is_empty());
    assert!(s.root.tasks().cancel(task));
    tokio::time::timeout(Duration::from_secs(10), async {
        while replies_anywhere(&s).is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the answer was not delivered on cancellation");
    assert_eq!(
        replies_anywhere(&s),
        ["[reply from helper to #1]\nThe answer."]
    );
}

#[tokio::test]
async fn a_taken_answer_cannot_reach_a_replacement_requester() {
    let (provider, _) = Gated::new(
        serde_json::json!([
            {"agent": "helper", "text": "The answer."},
        ]),
        &[],
    );
    let s = scripted(provider, bruh_script::Limits::default());
    s.agents
        .create(ROOT, create_request("requester"))
        .await
        .unwrap();
    s.agents
        .create("requester", create_request("helper"))
        .await
        .unwrap();
    let handoffs = bruh_core::execution::Handoffs::new();
    let answer = s.agents.ask("requester", "helper", "What is it?").unwrap();
    let ticket = crate::script::hand_over(&handoffs, answer).unwrap();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        std::future::poll_fn(|cx| handoffs.poll(ticket, cx)),
    )
    .await
    .unwrap();
    assert_eq!(result, Some(Ok("The answer.".into())));
    s.agents.delete(Some(ROOT), "requester").unwrap();
    s.agents
        .create(ROOT, create_request("requester"))
        .await
        .unwrap();
    let replacement = inbox_of(&s.agents.shared.table.lock().unwrap(), "requester").unwrap();
    handoffs.cancel();
    assert!(replacement.pending_users().is_empty());
}

#[tokio::test]
async fn provisional_reply_overflow_preserves_script_logs_and_exact_replies() {
    let answer = "x".repeat(600 * 1024);
    let (provider, _) = Gated::new(
        serde_json::json!([
            run_script("taking", "console.log('before overflow');\
                await agents.ask('helper', 'First?');\
                try { await agents.ask('helper', 'Second?'); } catch {}\
                return 'should not return';", true),
            {"text": "Waiting."},
            {"agent": "helper", "text": answer},
            {"agent": "helper", "text": answer},
        ]),
        &["helper"],
    );
    let mut s = scripted(provider.clone(), bruh_script::Limits::default());
    s.agents
        .create(ROOT, create_request("helper"))
        .await
        .unwrap();
    s.root
        .run("Find out.", &bruh_core::event::channel().0)
        .await
        .unwrap();
    let task = task_of(&s, "taking");
    provider.open("helper");
    provider.open("helper");
    finished(&s, task).await;
    let result = s.root.tasks().take(task).expect("script result");
    assert!(result.is_error);
    assert!(result.text.contains("before overflow"), "{}", result.text);
    assert!(
        result.text.contains("provisional answer limit exceeded"),
        "{}",
        result.text
    );
    let mut replies = replies_anywhere(&s);
    replies.sort_unstable();
    assert_eq!(replies.len(), 2);
    for (i, reply) in replies.iter().enumerate() {
        let (header, text) = reply.split_once('\n').unwrap();
        assert_eq!(header, format!("[reply from helper to #{}]", i + 1));
        assert!(text == answer, "reply lost or truncated");
    }
}
