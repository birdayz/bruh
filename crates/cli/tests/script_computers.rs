//! Shipped CLI computer management is discovered and invoked through TypeScript.
//! Only local catalog operations run: no Docker, SSH, FUSE or network is needed.
use bruh_core::Item;
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};

const MANAGEMENT: &str = r#"
    import { compute } from 'bruh';
    const discovery = tools.search('compute');
    if (!discovery.results.some(hit => hit.name.startsWith('compute.'))) throw new Error('compute not discoverable');
    if (!tools.search('compute list').results.some(hit => hit.name === 'compute.list')) throw new Error('list not discoverable');
    if (tools.describe('compute') !== null) throw new Error('legacy action tool still exists');
    const schema = tools.describe('compute.create', {format:'schema'}).input_schema;
    if (schema.properties.action) throw new Error('action argument leaked into methods');
    if (!schema.properties.cpu_millis || !schema.properties.memory_bytes) throw new Error('create resources missing');
    if (!tools.describe('compute.mount') || !tools.describe('compute.delete')) throw new Error('compute methods missing');
    const initial = await compute.list({});
    if (!initial.computers[0].attached) throw new Error('refused direct call changed the attachment');
    const providers = await compute.providers({});
    await compute.detach({});
    const detached = await compute.list({});
    await compute.attach({computer:'local'});
    const attached = await compute.list({});
    return JSON.stringify({
        context: providers.providers.fixture.docker.context,
        local: attached.computers[0],
        detached: detached.computers[0].attached,
        mounts: attached.mounts,
        forwards: attached.forwards
    });
"#;

const FILTERED: &str = r#"
    if (tools.describe('compute.list') !== null) throw new Error('filtered compute advertised');
    if (tools.search('compute').results.some(hit => hit.name.startsWith('compute.'))) throw new Error('filtered compute discovered');
    try {
        await tools.call('compute.list', {});
        throw new Error('filtered compute ran');
    } catch (error) {
        if (error.message === 'filtered compute ran') throw error;
        return 'compute unavailable';
    }
"#;

async fn exercise(mode: &str, only: Option<&str>, script: bool, compute: bool) {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".bruh")).unwrap();
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        format!("tools: {{mode: {mode}}}\ncomputer_providers:\n  fixture:\n    docker: {{context: offline}}\n"),
    )
    .unwrap();
    let (direct_name, direct_args) = if script {
        ("compute.detach", json!({}))
    } else {
        ("compute.list", json!({}))
    };
    let mut steps = vec![
        json!({"calls":[{"id":"legacy", "name":"compute", "args":"{\"action\":\"list\"}"}]}),
        json!({"calls":[{"id":"direct", "name":direct_name, "args":direct_args.to_string()}]}),
    ];
    if script {
        steps.push(json!({"calls":[{
            "id":"nested", "name":"script",
            "args":json!({"source":if compute { MANAGEMENT } else { FILTERED }}).to_string()
        }]}));
    }
    steps.push(json!({"text":"computer management verified"}));
    let fixture = home.path().join("provider.json");
    std::fs::write(&fixture, json!({"steps":steps}).to_string()).unwrap();
    let session = home.path().join("session.jsonl");
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--storage",
            "jsonl",
            "--session",
        ])
        .arg(&session);
    if let Some(only) = only {
        command.args(["--only", only]);
    }
    let child = command
        .args(["-p", "exercise script computer management"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .expect("script computer fixture timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("computer management verified"));
    let loaded = bruh_session_store::load(&session).unwrap();
    let result = |name: &str| {
        loaded
            .items
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id,
                    output,
                    is_error,
                    ..
                } if id == name => Some((output, *is_error)),
                _ => None,
            })
            .expect("fixture call has a durable result")
    };
    let (legacy, failed) = result("legacy");
    assert!(
        failed,
        "legacy action-based compute should not exist: {legacy}"
    );
    let (direct, failed) = result("direct");
    assert_eq!(failed, script || !compute, "{direct}");
    if script && compute {
        assert!(
            direct.contains("not a direct tool") && direct.contains("script"),
            "{direct}"
        );
    }
    if !script {
        let value: Value = serde_json::from_str(direct).unwrap();
        assert_eq!(value["computers"][0]["id"], "local");
        return;
    }
    let (nested, failed) = result("nested");
    assert!(!failed, "{nested}");
    if !compute {
        assert_eq!(nested, "compute unavailable");
        return;
    }
    let value: Value = serde_json::from_str(nested).unwrap();
    assert_eq!(value["context"], "offline");
    assert_eq!(value["local"]["id"], "local");
    assert_eq!(value["local"]["attached"], true);
    assert_eq!(value["local"]["connected"], true);
    assert_eq!(value["local"]["agents"], json!(["root"]));
    assert_eq!(value["local"]["cwd"], home.path().to_str().unwrap());
    assert!(
        value["local"]["capabilities"]
            .as_str()
            .unwrap()
            .contains("read")
    );
    assert_eq!(
        value["detached"], true,
        "detaching leaves the agent on local"
    );
    assert_eq!(value["mounts"], json!([]));
    assert_eq!(value["forwards"], json!([]));
    let trace = loaded
        .records
        .iter()
        .find_map(|record| match record {
            bruh_core::session::SessionRecord::Execution(trace) if trace.call_id == "nested" => {
                Some(trace)
            }
            _ => None,
        })
        .expect("nested computer operations are audited");
    assert_eq!(
        trace
            .calls
            .iter()
            .map(|call| call.name.as_str())
            .collect::<Vec<_>>(),
        [
            "compute.list",
            "compute.providers",
            "compute.detach",
            "compute.list",
            "compute.attach",
            "compute.list"
        ]
    );
    assert!(trace.calls.iter().all(|call| !call.is_error));
}

#[tokio::test]
async fn standard_and_minimal_modes_use_script_for_computer_management() {
    for mode in ["standard", "minimal"] {
        exercise(mode, None, true, true).await;
    }
}

#[tokio::test]
async fn tool_selection_preserves_nested_access_fallback_and_capability_filtering() {
    exercise(
        "standard",
        Some("script,compute.list,compute.providers,compute.detach,compute.attach,compute.create,compute.mount,compute.delete"),
        true,
        true,
    ).await;
    exercise("standard", Some("compute.list"), false, true).await;
    exercise("standard", Some("script"), true, false).await;
}
