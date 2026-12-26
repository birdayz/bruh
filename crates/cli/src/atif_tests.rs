use std::path::Path;

use serde_json::{Value, json};

use super::{emit, export, write};

const HEADER: &str = r#"{"format":"bruh-session","version":3,"meta":{"provider":{"type":"openai-compat","name":"hlb"},"model":"org/Model-1","cwd":"/work"}}"#;

fn journal(dir: &Path, name: &str, records: &[Value], tail: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let mut text = format!("{HEADER}\n");
    for record in records {
        text.push_str(&record.to_string());
        text.push('\n');
    }
    text.push_str(tail);
    std::fs::write(&path, text).unwrap();
    path
}

fn item(data: Value) -> Value {
    json!({"kind": "item", "data": data})
}

fn usage(input: u64, cached: u64, output: u64) -> Value {
    json!({"kind": "usage", "data": {"input": input, "cached_input": cached, "cache_write": 0, "output": output, "reasoning": 3, "elapsed_ms": 1200}})
}

fn steps(value: &Value) -> &Vec<Value> {
    value["steps"].as_array().unwrap()
}

#[test]
fn a_round_trip_is_one_agent_step_with_its_calls_results_nested_calls_and_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "fix the bug"})),
            item(json!({"type": "reasoning", "text": "look first"})),
            item(json!({"type": "message", "role": "assistant", "text": "Looking."})),
            item(
                json!({"type": "tool_call", "id": "c1", "name": "script", "args": "{\"source\":\"await bash('ls')\"}"}),
            ),
            usage(100, 40, 20),
            json!({"kind": "execution", "data": {"call_id": "c1", "calls": [{"name": "bash", "arguments": "{\"cmd\":\"ls\"}", "result": "a b", "is_error": false, "elapsed_ms": 5}]}}),
            item(json!({"type": "tool_result", "id": "c1", "output": "a b", "is_error": false})),
            item(json!({"type": "message", "role": "assistant", "text": "Done."})),
            usage(150, 100, 10),
        ],
        "",
    );
    let t = export(&path).unwrap();
    assert_eq!(t["schema_version"], "ATIF-v1.7");
    assert_eq!(t["session_id"], "s");
    assert_eq!(t["agent"]["name"], "bruh");
    assert_eq!(t["agent"]["model_name"], "org/Model-1");
    assert_eq!(t["agent"]["extra"]["provider"], "openai-compat/hlb");
    assert!(t.get("subagent_trajectories").is_none());
    assert!(t.get("extra").is_none_or(|e| e.get("partial").is_none()));
    let s = steps(&t);
    assert_eq!(s.len(), 3);
    for (i, step) in s.iter().enumerate() {
        assert_eq!(step["step_id"], json!(i + 1));
    }
    assert_eq!(
        s[0],
        json!({"step_id": 1, "source": "user", "message": "fix the bug"})
    );
    let agent = &s[1];
    assert_eq!(agent["source"], "agent");
    assert_eq!(agent["model_name"], "org/Model-1");
    assert_eq!(agent["message"], "Looking.");
    assert_eq!(agent["reasoning_content"], "look first");
    assert_eq!(agent["llm_call_count"], 1);
    assert_eq!(
        agent["tool_calls"],
        json!([{"tool_call_id": "c1", "function_name": "script", "arguments": {"source": "await bash('ls')"}}])
    );
    let result = &agent["observation"]["results"][0];
    assert_eq!(result["source_call_id"], "c1");
    assert_eq!(result["content"], "a b");
    assert_eq!(result["extra"]["is_error"], false);
    assert_eq!(
        result["extra"]["nested_calls"],
        json!([{"name": "bash", "arguments": {"cmd": "ls"}, "result": "a b", "is_error": false, "elapsed_ms": 5}])
    );
    assert_eq!(agent["metrics"]["prompt_tokens"], 100);
    assert_eq!(agent["metrics"]["cached_tokens"], 40);
    assert_eq!(agent["metrics"]["completion_tokens"], 20);
    assert_eq!(agent["metrics"]["extra"]["elapsed_ms"], 1200);
    assert_eq!(s[2]["message"], "Done.");
    assert!(s[2].get("tool_calls").is_none() && s[2].get("reasoning_content").is_none());
    let f = &t["final_metrics"];
    assert_eq!(
        (
            f["total_prompt_tokens"].clone(),
            f["total_cached_tokens"].clone()
        ),
        (json!(250), json!(140))
    );
    assert_eq!(
        (
            f["total_completion_tokens"].clone(),
            f["total_steps"].clone()
        ),
        (json!(30), json!(3))
    );
}

#[test]
fn origins_map_to_user_and_system_steps_and_a_compaction_carries_its_summary() {
    let dir = tempfile::tempdir().unwrap();
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "task"})),
            item(json!({"type": "message", "role": "assistant", "text": "working"})),
            usage(10, 0, 1),
            json!({"kind": "compacted", "data": [
                {"type": "message", "role": "user", "text": "task"},
                {"type": "message", "role": "user", "text": "Summary: did X", "origin": "compaction"}
            ]}),
            item(
                json!({"type": "message", "role": "user", "text": "[note from a]", "origin": "agent"}),
            ),
            item(json!({"type": "message", "role": "user", "text": "notice", "origin": "runtime"})),
        ],
        "",
    );
    let t = export(&path).unwrap();
    let s = steps(&t);
    assert_eq!(s.len(), 5);
    assert_eq!(s[2]["source"], "system");
    assert_eq!(s[2]["message"], "Summary: did X");
    assert_eq!(s[2]["extra"], json!({"compaction": true, "items_kept": 2}));
    assert_eq!(s[3]["source"], "user");
    assert_eq!(s[3]["extra"], json!({"origin": "agent"}));
    assert_eq!(s[4]["source"], "system");
    assert!(s[4].get("extra").is_none());
}

#[test]
fn a_cut_off_run_exports_through_its_last_complete_record_without_a_partial_mark() {
    let dir = tempfile::tempdir().unwrap();
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "task"})),
            item(json!({"type": "tool_call", "id": "c1", "name": "bash", "args": "not json"})),
            item(json!({"type": "tool_call", "id": "c2", "name": "bash", "args": "[1]"})),
        ],
        r#"{"kind":"usage","data":{"inp"#,
    );
    let t = export(&path).unwrap();
    let s = steps(&t);
    assert_eq!(s.len(), 2);
    assert_eq!(s[1]["source"], "agent");
    assert!(s[1].get("metrics").is_none());
    assert!(s[1].get("observation").is_none());
    assert_eq!(
        s[1]["tool_calls"][0]["arguments"],
        json!({"raw": "not json"})
    );
    assert_eq!(s[1]["tool_calls"][1]["arguments"], json!({"value": [1]}));
    assert!(t.get("extra").is_none());
}

#[test]
fn agents_the_session_created_are_embedded_with_unique_ids_and_unreadable_ones_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let root = journal(
        dir.path(),
        "s.jsonl",
        &[item(
            json!({"type": "message", "role": "user", "text": "task"}),
        )],
        "",
    );
    let agents = dir.path().join("agents").join("s");
    std::fs::create_dir_all(&agents).unwrap();
    journal(
        &agents,
        "helper-2.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "[request #1 from root] look"})),
            item(json!({"type": "message", "role": "assistant", "text": "found it"})),
            usage(5, 0, 2),
        ],
        "",
    );
    let spec = |name: &str, created: u64, journal: &str| {
        json!({"name": name, "parent": "root", "provider": {"type": "openai-compat", "name": "hlb"},
               "model": "org/Model-1", "cwd": "/work", "journal": journal, "created": created})
    };
    std::fs::write(
        agents.join("agents.json"),
        serde_json::to_vec(&json!([
            spec("missing", 3, "/elsewhere/missing-3.jsonl"),
            spec("helper", 2, "/sandbox/logs/bruh/agents/s/helper-2.jsonl"),
        ]))
        .unwrap(),
    )
    .unwrap();
    let t = export(&root).unwrap();
    let subs = t["subagent_trajectories"].as_array().unwrap();
    assert_eq!(subs.len(), 1);
    let sub = &subs[0];
    assert_eq!(sub["trajectory_id"], "helper-2");
    assert_eq!(sub["session_id"], "s");
    assert_eq!(
        sub["extra"],
        json!({"name": "helper", "parent": "root", "created": 2})
    );
    assert_eq!(sub["schema_version"], "ATIF-v1.7");
    assert_eq!(steps(sub).len(), 2);
    assert_eq!(steps(sub)[1]["message"], "found it");
}

#[test]
fn an_empty_journal_still_has_one_step_and_a_broken_one_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let empty = journal(dir.path(), "e.jsonl", &[], "");
    assert_eq!(steps(&export(&empty).unwrap()).len(), 1);
    let broken = dir.path().join("b.jsonl");
    std::fs::write(&broken, "not a journal\n").unwrap();
    assert!(export(&broken).is_err());
    assert!(export(&dir.path().join("absent.jsonl")).is_err());
}

#[test]
fn write_replaces_the_target_in_one_step() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("trajectory.json");
    std::fs::write(&out, "old").unwrap();
    write(&out, &json!({"a": 1})).unwrap();
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap(),
        json!({"a": 1})
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

/// The core writes a result, then its execution record. Ids may repeat across
/// round trips; each result keeps its own nested calls.
#[test]
fn execution_records_pair_with_results_in_journal_order_even_when_ids_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let exec = |cmd: &str, omitted: usize| {
        json!({"kind": "execution", "data": {"call_id": "call_0",
            "calls": [{"name": "bash", "arguments": json!({"cmd": cmd}).to_string(), "result": cmd, "is_error": false}],
            "omitted": {"calls": omitted, "failed": 0}}})
    };
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "task"})),
            item(
                json!({"type": "tool_call", "id": "call_0", "name": "script", "args": "{\"source\":\"a\"}"}),
            ),
            usage(10, 0, 1),
            item(
                json!({"type": "tool_result", "id": "call_0", "output": "first", "is_error": false,
                        "elapsed": {"secs": 1, "nanos": 500000000}, "synthetic": "may_have_run"}),
            ),
            exec("curl one", 0),
            item(
                json!({"type": "tool_call", "id": "call_0", "name": "script", "args": "{\"source\":\"b\"}"}),
            ),
            json!({"kind": "usage", "data": {"input": 20, "cached_input": 5, "cache_write": 0, "output": 2, "reasoning": 0, "elapsed_ms": 30, "ttft_ms": 7}}),
            json!({"kind": "auxiliary_usage", "data": {"input": 300, "cached_input": 0, "cache_write": 0, "output": 4, "reasoning": 0}}),
            item(
                json!({"type": "tool_result", "id": "call_0", "output": "second", "is_error": true}),
            ),
            exec("cat two", 3),
        ],
        "",
    );
    let t = export(&path).unwrap();
    let s = steps(&t);
    assert_eq!(s.len(), 3);
    let first = &s[1]["observation"]["results"][0];
    let second = &s[2]["observation"]["results"][0];
    assert_eq!(first["content"], "first");
    assert_eq!(
        first["extra"]["nested_calls"][0]["arguments"],
        json!({"cmd": "curl one"})
    );
    assert!(first["extra"].get("omitted_calls").is_none());
    assert_eq!(first["extra"]["elapsed_ms"], 1500);
    assert_eq!(first["extra"]["synthetic"], "may_have_run");
    assert_eq!(second["content"], "second");
    assert_eq!(second["extra"]["is_error"], true);
    assert_eq!(
        second["extra"]["nested_calls"][0]["arguments"],
        json!({"cmd": "cat two"})
    );
    assert_eq!(second["extra"]["omitted_calls"], 3);
    assert_eq!(s[2]["metrics"]["extra"]["ttft_ms"], 7);
    let f = &t["final_metrics"];
    assert_eq!(f["total_prompt_tokens"], 30);
    assert_eq!(f["extra"]["auxiliary_calls"], 1);
    assert_eq!(f["extra"]["auxiliary_prompt_tokens"], 300);
    assert_eq!(f["extra"]["auxiliary_completion_tokens"], 4);
}

#[test]
fn a_compaction_without_a_summary_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "task"})),
            json!({"kind": "compacted", "data": [{"type": "message", "role": "user", "text": "task"}]}),
        ],
        "",
    );
    let t = export(&path).unwrap();
    assert_eq!(steps(&t)[1]["message"], "context compacted");
    assert_eq!(
        steps(&t)[1]["extra"],
        json!({"compaction": true, "items_kept": 1})
    );
}

fn agent_journal(agents: &Path, file: &str, reply: &str) {
    journal(
        agents,
        file,
        &[
            item(json!({"type": "message", "role": "user", "text": "[request #1 from root] go"})),
            item(json!({"type": "message", "role": "assistant", "text": reply})),
            usage(5, 0, 2),
        ],
        "",
    );
}

#[test]
fn subagents_come_in_creation_order_whatever_the_manifest_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = journal(
        dir.path(),
        "s.jsonl",
        &[item(
            json!({"type": "message", "role": "user", "text": "task"}),
        )],
        "",
    );
    let agents = dir.path().join("agents").join("s");
    std::fs::create_dir_all(&agents).unwrap();
    agent_journal(&agents, "late-9.jsonl", "late");
    agent_journal(&agents, "early-4.jsonl", "early");
    let spec = |name: &str, created: u64| {
        json!({"name": name, "parent": "root", "provider": {"type": "openai-compat", "name": "hlb"},
               "model": "org/Model-1", "cwd": "/work", "journal": format!("{name}-{created}.jsonl"), "created": created})
    };
    std::fs::write(
        agents.join("agents.json"),
        serde_json::to_vec(&json!([spec("late", 9), spec("early", 4)])).unwrap(),
    )
    .unwrap();
    let t = export(&root).unwrap();
    let ids: Vec<&str> = t["subagent_trajectories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["trajectory_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["early-4", "late-9"]);
}

#[test]
fn an_unreadable_agents_manifest_leaves_the_agents_out_and_still_exports_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = journal(
        dir.path(),
        "s.jsonl",
        &[item(
            json!({"type": "message", "role": "user", "text": "task"}),
        )],
        "",
    );
    let agents = dir.path().join("agents").join("s");
    std::fs::create_dir_all(&agents).unwrap();
    agent_journal(&agents, "a-1.jsonl", "hi");
    std::fs::write(agents.join("agents.json"), "{not json").unwrap();
    let t = export(&root).unwrap();
    assert!(t.get("subagent_trajectories").is_none());
    assert_eq!(steps(&t).len(), 1);
}

#[test]
fn emit_writes_stdout_without_out_and_only_the_file_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[item(
            json!({"type": "message", "role": "user", "text": "task"}),
        )],
        "",
    );
    let mut stdout = Vec::new();
    emit(&path, None, &mut stdout).unwrap();
    let printed: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(printed, export(&path).unwrap());
    assert!(stdout.ends_with(b"\n"));

    let out = dir.path().join("trajectory.json");
    let mut stdout = Vec::new();
    emit(&path, Some(&out), &mut stdout).unwrap();
    assert!(stdout.is_empty());
    let written: Value = serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
    assert_eq!(written, printed);

    let mut stdout = Vec::new();
    assert!(emit(&dir.path().join("absent.jsonl"), Some(&out), &mut stdout).is_err());
    assert_eq!(
        serde_json::from_slice::<Value>(&std::fs::read(&out).unwrap()).unwrap(),
        printed
    );
}

/// A script running across agent boundaries writes its receipt, then one
/// cumulative snapshot per boundary: the last one is what it did. A later
/// round trip reusing the id gets only its own record.
#[test]
fn later_snapshots_of_a_call_supersede_earlier_ones_and_never_leak_to_a_reused_id() {
    let dir = tempfile::tempdir().unwrap();
    let exec = |cmds: &[&str], omitted: usize| {
        let calls: Vec<Value> = cmds
            .iter()
            .map(|c| json!({"name": "bash", "arguments": json!({"cmd": c}).to_string(), "result": "", "is_error": false}))
            .collect();
        json!({"kind": "execution", "data": {"call_id": "call_0", "calls": calls,
            "omitted": {"calls": omitted, "failed": 0}}})
    };
    let path = journal(
        dir.path(),
        "s.jsonl",
        &[
            item(json!({"type": "message", "role": "user", "text": "task"})),
            item(json!({"type": "tool_call", "id": "call_0", "name": "script", "args": "{}"})),
            usage(10, 0, 1),
            item(
                json!({"type": "tool_result", "id": "call_0", "output": "receipt", "is_error": false}),
            ),
            exec(&["make"], 2),
            exec(&["make", "git clone upstream"], 0),
            item(json!({"type": "tool_call", "id": "call_0", "name": "script", "args": "{}"})),
            usage(10, 0, 1),
            item(
                json!({"type": "tool_result", "id": "call_0", "output": "later", "is_error": false}),
            ),
        ],
        "",
    );
    let t = export(&path).unwrap();
    let s = steps(&t);
    let receipt = &s[1]["observation"]["results"][0]["extra"];
    let cmds: Vec<&str> = receipt["nested_calls"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["arguments"]["cmd"].as_str().unwrap())
        .collect();
    assert_eq!(cmds, ["make", "git clone upstream"]);
    assert!(receipt.get("omitted_calls").is_none());
    let later = &s[2]["observation"]["results"][0]["extra"];
    assert!(later.get("nested_calls").is_none(), "{later}");
}
