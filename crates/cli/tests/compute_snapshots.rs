//! Script-only compute tool with a stateful offline Docker fixture; no network.
use bruh_core::{Item, session::SessionRecord};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

#[test]
fn snapshot_actions_round_trip_through_the_tool_api() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let docker = bin.join("docker");
    std::fs::write(
        &docker,
        include_str!("../../compute-docker/tests/fixtures/docker.py"),
    )
    .unwrap();
    std::fs::set_permissions(docker, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir(dir.path().join(".bruh")).unwrap();
    std::fs::write(
        dir.path().join(".bruh/config.yaml"),
        "computer_providers:\n  fixture:\n    docker: {context: fixture, image: image}\n",
    )
    .unwrap();
    // Fixture's first commit is sha256("1"); the model normally reads this ID
    // from snapshot/list_snapshots before supplying it to subsequent calls.
    let snapshot = "sha256:6b86b273ff34fce19d6b804eff5a3f5747ada4eaa22f1d49c01e52ddb7875b4b";
    let actions = vec![
        json!({"action":"providers"}),
        json!({"action":"create","computer":"source","provider":"fixture","filesystem":{"type":"image"}}),
        json!({"action":"snapshot","computer":"source","snapshot":"base"}),
        json!({"action":"snapshot","computer":"source","snapshot":"base"}),
        json!({"action":"list_snapshots","provider":"fixture"}),
        json!({"action":"create","computer":"clone","provider":"fixture","snapshot":snapshot}),
        json!({"action":"inspect","computer":"clone"}),
        json!({"action":"create","computer":"clone","provider":"fixture"}),
        json!({"action":"delete_snapshot","provider":"fixture","snapshot":snapshot}),
        json!({"action":"create","computer":"clone","provider":"fixture","filesystem":{"type":"volume"}}),
        json!({"action":"snapshot","computer":"local","snapshot":"not-managed"}),
        json!({"action":"delete","computer":"clone"}),
        json!({"action":"delete","computer":"source"}),
        json!({"action":"list_snapshots","provider":"fixture"}),
        json!({"action":"delete_snapshot","provider":"fixture","snapshot":snapshot}),
        json!({"action":"delete_snapshot","provider":"fixture","snapshot":snapshot}),
        json!({"action":"list_snapshots","provider":"fixture"}),
        json!({"action":"create","computer":"sized","provider":"fixture","cpu_millis":2500,"memory_bytes":67108864}),
        json!({"action":"create","computer":"sized","provider":"fixture","cpu_millis":2500}),
        json!({"action":"create","computer":"sized","provider":"fixture","cpu_millis":1000}),
        json!({"action":"delete","computer":"sized"}),
        // Nested schema validation rejects this before provisioning anything.
        json!({"action":"create","computer":"invalid","provider":"fixture","memory_bytes":0}),
    ];
    let mut steps: Vec<_> = actions
        .iter()
        .enumerate()
        .map(|(i, args)| {
            let mut args = args.clone();
            let action = args.as_object_mut().unwrap().remove("action").unwrap();
            json!({"calls":[{
                "id":format!("c{i}"),
                "name":"script",
                "args":json!({
                    "source":format!("return JSON.stringify(await compute[{action}]({args}));")
                }).to_string()
            }]})
        })
        .collect();
    steps.push(json!({"text":"done"}));
    let script = dir.path().join("script.json");
    let session = dir.path().join("session.jsonl");
    std::fs::write(&script, json!({"steps":steps}).to_string()).unwrap();
    let mut paths = vec![bin.clone()];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let output = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--storage",
            "jsonl",
            "--no-context-files",
            "--session",
        ])
        .arg(&session)
        .args(["-p", "exercise snapshots"])
        .env("HOME", dir.path())
        .env("BRUH_MOCK_SCRIPT", script)
        .env("PATH", std::env::join_paths(paths).unwrap())
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let loaded = bruh_session_store::load(&session).unwrap();
    let results: Vec<_> = loaded
        .items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult {
                output, is_error, ..
            } => Some(json!({"output":output,"is_error":is_error})),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), actions.len(), "{results:?}");
    for (i, result) in results.iter().enumerate() {
        assert_eq!(
            result["is_error"],
            [8, 9, 10, 19, 21].contains(&i),
            "step {i}: {result}"
        );
    }
    let traces: Vec<_> = loaded
        .records
        .iter()
        .filter_map(|record| match record {
            SessionRecord::Execution(trace) => Some(trace),
            _ => None,
        })
        .collect();
    assert_eq!(traces.len(), actions.len());
    for (i, (trace, args)) in traces.iter().zip(&actions).enumerate() {
        assert_eq!(trace.call_id, format!("c{i}"));
        if i == 21 {
            // Invalid resource limits are rejected before the method is admitted.
            assert!(trace.calls.is_empty());
            continue;
        }
        assert_eq!(trace.calls.len(), 1);
        let call = &trace.calls[0];
        let mut args = args.clone();
        let action = args.as_object_mut().unwrap().remove("action").unwrap();
        assert_eq!(call.name, format!("compute.{}", action.as_str().unwrap()));
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).unwrap(),
            args
        );
        assert_eq!(
            call.is_error,
            results[i]["is_error"].as_bool().unwrap(),
            "step {i}: {call:?}"
        );
    }
    let value =
        |i: usize| serde_json::from_str::<Value>(results[i]["output"].as_str().unwrap()).unwrap();
    assert_eq!(
        value(0)["providers"]["fixture"]["capabilities"],
        json!({
            "snapshot":false,"snapshot_connected":false,"list_snapshots":true,"create_from_snapshot":true,"delete_snapshot":true,
        })
    );
    assert_eq!(value(2)["snapshot"]["id"], snapshot);
    assert_eq!(value(2), value(3));
    assert_eq!(value(4)["snapshots"].as_array().unwrap().len(), 1);
    assert_eq!(value(5)["instance"]["filesystem"]["type"], "image");
    assert_eq!(value(6)["snapshot_origin"], snapshot);
    assert_eq!(value(6)["capabilities"]["snapshot"], true);
    assert_eq!(value(5)["instance"]["id"], value(7)["instance"]["id"]);
    assert!(
        results[8]["output"]
            .as_str()
            .unwrap()
            .contains("referenced")
    );
    assert_eq!(value(13)["snapshots"].as_array().unwrap().len(), 1);
    assert!(value(16)["snapshots"].as_array().unwrap().is_empty());
    assert_eq!(value(17)["instance"]["id"], value(18)["instance"]["id"]);
    assert!(
        results[19]["output"]
            .as_str()
            .unwrap()
            .contains("cannot resize")
    );
    let invalid = results[21]["output"].as_str().unwrap();
    assert!(
        invalid.contains("validation failed at /memory_bytes"),
        "{invalid}"
    );
    let calls: Vec<Vec<String>> = std::fs::read_to_string(bin.join("calls"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(
        calls
            .iter()
            .any(|args| args.windows(2).any(|a| a == ["--cpus", "2.500"])
                && args.windows(2).any(|a| a == ["--memory", "67108864"]))
    );
    let state: Value = serde_json::from_slice(&std::fs::read(bin.join("state")).unwrap()).unwrap();
    assert_eq!(state["commits"], 1);
    assert_eq!(state["container"], json!({}));
    assert_eq!(state["volume"], json!({}));
    let config = dir.path().join(".bruh/config.yaml");
    assert!(bruh_config::load_sandboxes(&config).unwrap().is_empty());
    assert!(
        !std::fs::read_to_string(&config).unwrap().contains("source"),
        "sandboxes are never written to config"
    );
}
