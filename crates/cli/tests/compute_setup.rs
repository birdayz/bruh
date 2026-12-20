//! Nested compute dispatch using recorded local commands, never Docker/SSH/network.
use bruh_core::{Item, session::SessionRecord};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

fn exercise(block_image: bool, dind: bool) -> (tempfile::TempDir, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for name in ["docker", "ssh"] {
        let path = bin.join(name);
        std::fs::write(
            &path,
            include_str!("../../compute-docker/tests/fixtures/setup.py"),
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if block_image {
        std::fs::write(bin.join("image-missing"), "").unwrap();
    }
    let mut add = json!({"action":"provider_add","provider":"workstation","host":"alex@fixture"});
    if dind {
        add["privileged"] = true.into();
        add["dind"] = true.into();
    }
    let actions = if block_image {
        vec![add.clone(), json!({"action":"providers"})]
    } else {
        vec![
            add.clone(),
            add.clone(),
            json!({"action":"provider_check","provider":"workstation"}),
            json!({"action":"providers"}),
            json!({"action":"provider_remove","provider":"workstation"}),
            json!({"action":"provider_remove","provider":"workstation"}),
            json!({"action":"providers"}),
        ]
    };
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
        .args(["-p", "exercise provider setup"])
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
            } => {
                assert!(!*is_error, "{output}");
                Some(serde_json::from_str::<Value>(output).unwrap())
            }
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), actions.len());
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
        assert_eq!(trace.calls.len(), 1);
        let call = &trace.calls[0];
        let mut args = args.clone();
        let action = args.as_object_mut().unwrap().remove("action").unwrap();
        assert_eq!(call.name, format!("compute.{}", action.as_str().unwrap()));
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).unwrap(),
            args
        );
        assert!(!call.is_error, "step {i}: {call:?}");
    }
    let calls: Vec<(String, Vec<String>)> = std::fs::read_to_string(bin.join("calls"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        calls
            .iter()
            .filter(|(p, a)| p == "docker" && a[..2] == ["context", "create"])
            .count(),
        1
    );
    assert!(!calls.iter().any(|(p, a)| {
        p == "docker"
            && a.iter()
                .any(|v| ["use", "rm", "pull", "run", "build"].contains(&v.as_str()))
    }));
    (dir, results)
}

#[test]
fn provider_actions_work_through_the_registered_tool() {
    let (dir, results) = exercise(false, false);
    for result in &results[..3] {
        assert_eq!(result["saved"], true);
        assert_eq!(result["check"]["status"], "ready");
    }
    assert_eq!(
        results[3]["providers"]["workstation"]["docker"]["filesystem"]["type"],
        "volume"
    );
    for result in &results[4..6] {
        assert_eq!(result["status"], "removed");
        assert_eq!(result["contexts_and_keys_retained"], true);
    }
    assert_eq!(results[6]["providers"], json!({}));
    assert!(
        bruh_config::load(&dir.path().join(".bruh/config.yaml"))
            .unwrap()
            .computer_providers
            .is_empty()
    );
    assert!(dir.path().join("bin/contexts").exists());
}

#[test]
fn incomplete_setup_reports_a_blocker_without_saving_a_provider() {
    let (dir, results) = exercise(true, false);
    assert_eq!(results[0]["saved"], false);
    assert_eq!(results[0]["check"]["status"], "blocked");
    assert_eq!(results[0]["check"]["stage"], "image");
    assert_eq!(results[1]["providers"], json!({}));
    assert!(
        bruh_config::load(&dir.path().join(".bruh/config.yaml"))
            .unwrap()
            .computer_providers
            .is_empty()
    );
}

#[test]
fn dind_opt_in_is_saved_through_the_registered_tool() {
    let (_dir, results) = exercise(false, true);
    let provider = &results[3]["providers"]["workstation"];
    assert_eq!(provider["docker"]["privileged"], true);
    assert_eq!(provider["docker"]["dind"], true);
    assert_eq!(provider["docker"]["image"], "bruh-sandbox-dind:dev");
    // Volume storage cannot be committed, but a DinD snapshot can be cloned.
    assert_eq!(provider["capabilities"]["snapshot"], false);
    assert_eq!(provider["capabilities"]["create_from_snapshot"], true);
}
