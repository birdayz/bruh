//! Offline shipped-CLI coverage of script control receipts and agent delivery.
use std::{path::Path, process::Stdio, time::Duration};

use bruh_core::{
    Item,
    session::{Loaded, SessionRecord},
    session_store::{SessionQuery, SessionStore},
};
use bruh_session_store::LocalStore;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

fn script(id: &str, source: &str) -> Value {
    json!({"calls":[{"id":id,"name":"script","args":json!({"source":source}).to_string()}]})
}

async fn run(home: &Path, fixture: Value, prompts: &str) -> (String, Loaded) {
    let path = home.join("provider.json");
    std::fs::write(&path, fixture.to_string()).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "sqlite-jsonl",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, &path)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(prompts.as_bytes()).await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("script control frontend timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let store = LocalStore::new(&home.join(".bruh")).unwrap();
    let loaded = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .into_iter()
        .map(|info| store.load(&info.path).unwrap())
        .find(|loaded| {
            loaded
                .items
                .iter()
                .any(|item| matches!(item, Item::ToolCall { id, .. } if id == "control-1"))
        })
        .expect("root journal with control script");
    (text, loaded)
}

fn result(loaded: &Loaded, call: &str) -> Value {
    let (output, is_error) = loaded
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == call => Some((output, is_error)),
            _ => None,
        })
        .expect("durable script result");
    assert!(!is_error, "{output}");
    // The scripts return JSON text, or a plain string read verbatim.
    serde_json::from_str(output).unwrap_or_else(|_| Value::String(output.to_string()))
}

#[tokio::test]
async fn selection_receipt_does_not_change_running_script_and_applies_next_idle_turn() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"models":["mock-2"],"efforts":["low","high"],"steps":[
        script("control-1", r#"
            import {models,self} from 'bruh';
            const before = await self.inspect({});
            const receipt = await models.select({provider:{type:'mock',name:'default'},model:'mock-2',effort:'high'});
            const after = await self.inspect({});
            export default JSON.stringify({before,receipt,after});
        "#),
        {"text":"first turn finished"},
        script("control-2", r#"
            import {self} from 'bruh';
            export default JSON.stringify(await self.inspect({}));
        "#),
        {"text":"second turn finished"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "first turn\nsecond turn\n").await;
    assert!(
        text.contains("first turn finished") && text.contains("second turn finished"),
        "{text}"
    );
    let first = result(&loaded, "control-1");
    let second = result(&loaded, "control-2");
    let (first, second) = (&first, &second);
    assert_eq!(
        first["before"]["settings"]["provider"],
        json!({"type":"mock","name":"default"}),
        "{first}"
    );
    assert_eq!(first["before"]["settings"]["model"], "mock-1", "{first}");
    assert_eq!(
        first["after"]["settings"], first["before"]["settings"],
        "{first}"
    );
    assert_eq!(first["receipt"]["status"], "queued");
    assert_eq!(first["receipt"]["applies"], "next_turn");
    assert!(first["receipt"]["action_id"].is_u64());
    assert_eq!(first["after"]["pending_actions"], 1);
    assert_eq!(
        second["settings"]["provider"],
        json!({"type":"mock","name":"default"}),
        "{second}"
    );
    assert_eq!(second["settings"]["model"], "mock-2", "{second}");
    assert_eq!(second["settings"]["effort"], "high");
    assert_eq!(second["pending_actions"], 0);
    // The provider tags its tool calls with the actual request model, independently
    // of self.inspect's settings projection.
    let models: Vec<_> = loaded
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ToolCall {
                opaque: Some(opaque),
                ..
            } => Some(opaque.model.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(models, ["mock-1", "mock-2"]);
}

#[tokio::test]
async fn a_script_names_its_own_session_once_the_turn_ends() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"steps":[
        script("control-1", r#"
            import {self} from 'bruh';
            return JSON.stringify(await self.name({name: 'Named by its agent'}));
        "#),
        {"text":"named"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "name yourself\n").await;
    assert!(text.contains("named"), "{text}");
    let receipt = result(&loaded, "control-1");
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["applies"], "next_turn");
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    let names: Vec<_> = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .into_iter()
        .map(|info| info.name)
        .collect();
    assert_eq!(names, [Some("Named by its agent".to_string())]);
}

#[tokio::test]
async fn context_compaction_commits_after_the_script_result_before_the_next_model_step() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"steps":[
        {"text":"old conversation material"},
        script("control-1", r#"
            import {context,self} from 'bruh';
            const receipt = await context.compact({});
            const duplicate = await tools.call('context.compact', {});
            return JSON.stringify({receipt, duplicate, pending: (await self.inspect({})).pending_actions});
        "#),
        {"text":"summary of earlier work", "usage":{"input":123,"output":15}},
        {"text":"continued with compacted context"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "old question\ncompact and continue\n").await;
    assert!(text.contains("continued with compacted context"), "{text}");
    let value = result(&loaded, "control-1");
    assert_eq!(value["receipt"]["status"], "queued");
    assert_eq!(value["receipt"]["applies"], "next_boundary");
    assert_eq!(value["receipt"], value["duplicate"]);
    assert_eq!(value["pending"], 1);

    let records = &loaded.records;
    let tool_result = records
        .iter()
        .position(|record| {
            matches!(record,
            SessionRecord::Item(Item::ToolResult { id, .. }) if id == "control-1")
        })
        .unwrap();
    let checkpoints: Vec<_> = records
        .iter()
        .enumerate()
        .filter_map(|(index, record)| match record {
            SessionRecord::Compacted(items) => Some((index, items)),
            _ => None,
        })
        .collect();
    assert_eq!(checkpoints.len(), 1, "{records:?}");
    let (compacted, history) = checkpoints[0];
    let continued = records
        .iter()
        .position(|record| matches!(record,
            SessionRecord::Item(Item::Message { text, .. }) if text == "continued with compacted context"))
        .unwrap();
    assert!(tool_result < compacted && compacted < continued);
    assert!(bruh_core::encode(history).is_unchanged());
    assert!(history.iter().any(|item| matches!(item,
        Item::Message { text, .. } if text.contains("summary of earlier work"))));
    assert!(history.contains(&Item::user("compact and continue")));
    assert!(history.iter().any(|item| matches!(item,
        Item::ToolResult { id, is_error: false, .. } if id == "control-1")));
    assert!(!history.contains(&Item::assistant("old conversation material")));
    assert!(records.iter().any(|record| matches!(record,
        SessionRecord::Item(Item::Message { text, .. }) if text == "old conversation material")));
    assert_eq!(
        records
            .iter()
            .filter(|record| matches!(record,
        SessionRecord::Auxiliary(call) if call.purpose == "compaction"))
            .count(),
        1
    );
    assert!(records.iter().any(|record| matches!(record,
        SessionRecord::AuxiliaryUsage(sample) if sample.usage.input == 123 && sample.usage.output == 15)));
    let trace = records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Execution(trace) if trace.call_id == "control-1" => Some(trace),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        trace
            .calls
            .iter()
            .filter(|call| call.name == "context.compact")
            .count(),
        2
    );
    assert!(trace.calls.iter().all(|call| !call.is_error));
}

#[tokio::test]
async fn context_compaction_of_a_short_first_exchange_is_a_noop() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"steps":[
        script("control-1", "return JSON.stringify(await context.compact({}))"),
        {"text":"continued without a summary request"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "compact the first exchange\n").await;
    assert!(
        text.contains("continued without a summary request"),
        "{text}"
    );
    assert_eq!(result(&loaded, "control-1")["status"], "queued");
    assert!(!loaded.records.iter().any(|record| matches!(
        record,
        SessionRecord::Compacted(_) | SessionRecord::Auxiliary(_)
    )));
}

#[tokio::test]
async fn unawaited_spawn_acknowledges_before_reply_and_reply_wakes_idle_root_after_eof() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"steps":[
        // An unawaited spawn queues the task without claiming its reply.
        script("control-1", r#"
            import {agents} from 'bruh';
            agents.spawn({name:'worker',task:'reply once',provider:{type:'mock',name:'default'}});
            return 'task queued for worker';
        "#),
        {"text":"root is idle now"},
        {"agent":"worker","delay_ms":500,"text":"child-reply-sentinel"},
        {"text":"root-awakened-synthesis"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "start child\n").await;
    let value = result(&loaded, "control-1");
    let acknowledgement = value.as_str().unwrap_or_else(|| panic!("{value}"));
    assert_eq!(acknowledgement, "task queued for worker");
    assert!(!acknowledgement.contains("child-reply-sentinel"));
    let messages: Vec<_> = loaded
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Message { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let idle = messages
        .iter()
        .position(|text| *text == "root is idle now")
        .expect("root ended initial turn");
    let reply = messages
        .iter()
        .position(|text| text.contains("child-reply-sentinel"))
        .expect("child reply delivered to root journal");
    let awake = messages
        .iter()
        .position(|text| *text == "root-awakened-synthesis")
        .expect("idle root resumed after reply");
    assert!(idle < reply && reply < awake, "{messages:?}");
    assert!(
        messages[reply].contains("[reply from worker to #1]"),
        "{}",
        messages[reply]
    );
    assert!(text.contains("root-awakened-synthesis"), "{text}");
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Execution(trace) if trace.call_id == "control-1" => Some(trace),
            _ => None,
        })
        .unwrap();
    assert_eq!(trace.calls.len(), 1);
    assert_eq!(trace.calls[0].name, "agents.spawn");
    assert!(!trace.calls[0].is_error);
}

#[tokio::test]
async fn a_script_awaits_an_agents_answer_which_is_journaled_with_it_not_as_a_reply() {
    let home = tempfile::tempdir().unwrap();
    let fixture = json!({"steps":[
        script("control-1", r#"
            const answer = await agents.spawn({name:'worker',task:'reply once',wait:true,provider:{type:'mock',name:'default'}});
            return JSON.stringify({answer, again: await agents.ask('worker', 'and again')});
        "#),
        {"agent":"worker","delay_ms":200,"text":"child-answer-sentinel"},
        {"agent":"worker","text":"second-answer-sentinel"},
        {"text":"root saw the answers"}
    ]});
    let (text, loaded) = run(home.path(), fixture, "start child\n").await;
    assert!(text.contains("root saw the answers"), "{text}");
    let value = result(&loaded, "control-1");
    assert_eq!(
        value,
        json!({"answer":"child-answer-sentinel","again":"second-answer-sentinel"}),
        "{value}"
    );
    let replies: Vec<_> = loaded
        .items
        .iter()
        .filter_map(|item| match item {
            // Any reply from the worker, whatever requests it names.
            Item::Message { text, .. }
                if text
                    .lines()
                    .next()
                    .and_then(bruh_agents::parse_reply_header)
                    .is_some_and(|reply| reply.from == "worker") =>
            {
                Some(text)
            }
            _ => None,
        })
        .collect();
    assert!(replies.is_empty(), "{replies:?}");
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            SessionRecord::Execution(trace) if trace.call_id == "control-1" => Some(trace),
            _ => None,
        })
        .unwrap();
    let names: Vec<_> = trace.calls.iter().map(|call| call.name.as_str()).collect();
    assert_eq!(names, ["agents.spawn", "agents.ask"]);
    assert!(trace.calls.iter().all(|call| !call.is_error));
    // The journal keeps what the ask sent and the answer the script took.
    let Some(bruh_core::tool::ToolPresentation::CodeExecution(execution)) = &trace.presentation
    else {
        panic!("the execution record keeps the presentation: {trace:?}")
    };
    let sent: Vec<_> = execution
        .messages
        .iter()
        .map(|m| {
            (
                m.to.clone(),
                m.request.as_str(),
                m.awaited,
                m.outcome.clone(),
            )
        })
        .collect();
    assert_eq!(
        sent,
        [(
            bruh_core::tool::MessageTarget::Agent("worker".into()),
            "2",
            true,
            Some(bruh_core::tool::MessageOutcome::answer(
                "second-answer-sentinel"
            )),
        )]
    );
}
