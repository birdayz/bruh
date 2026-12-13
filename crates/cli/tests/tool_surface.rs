//! Assert the real provider advertisement from the shipped CLI startup path.
use std::{process::Stdio, time::Duration};

use bruh_core::Item;
use serde_json::{Value, json};

async fn exercise(mode: &str, only: Option<&str>, expected: &[&str], direct_is_error: bool) {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".bruh")).unwrap();
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        format!("tools: {{mode: {mode}}}\n"),
    )
    .unwrap();
    let call = |id: &str, name: &str, args: Value| json!({"expected_tools":expected,"calls":[{"id":id,"name":name,"args":args.to_string()}]});
    let mut steps = vec![call("direct", "sleep", json!({"ms":0}))];
    if expected.contains(&"script") {
        steps.push(call(
            "nested",
            "script",
            json!({
                "source":"return await tools.call('sleep', {ms:0});"
            }),
        ));
    }
    steps.push(json!({"expected_tools":expected,"text":"catalog verified"}));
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
            "--no-phone",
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
        .args(["-p", "inspect the actual CLI tool catalog"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, fixture)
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
        .expect("CLI tool-surface fixture timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("catalog verified"));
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
    let (direct, failed) = result("direct");
    assert_eq!(failed, direct_is_error, "{direct}");
    if direct_is_error {
        assert!(
            direct.contains("not a direct tool") && direct.contains("script"),
            "{direct}"
        );
    } else {
        assert_eq!(direct, "slept 0ms");
    }
    if expected.contains(&"script") {
        let (nested, failed) = result("nested");
        assert!(!failed, "{nested}");
        assert_eq!(nested, "slept 0ms");
    }
}

#[tokio::test]
async fn minimal_mode_exposes_exactly_six_tools_in_the_actual_cli() {
    exercise(
        "minimal",
        None,
        &["bash", "write", "read", "edit", "tasks", "script"],
        true,
    )
    .await;
}

#[tokio::test]
async fn standard_mode_keeps_its_direct_tools_and_nested_access_in_the_actual_cli() {
    exercise(
        "standard",
        None,
        &[
            "bash",
            "edit",
            "read",
            "script",
            "sleep",
            "tasks",
            "write",
        ],
        false,
    )
    .await;
}

#[tokio::test]
async fn minimal_mode_without_script_keeps_selected_tools_reachable_in_the_actual_cli() {
    exercise("minimal", Some("read,sleep"), &["read", "sleep"], false).await;
}

#[tokio::test]
async fn script_mode_exposes_only_script_in_the_actual_cli() {
    exercise("script", None, &["script"], true).await;
}

#[tokio::test]
async fn script_mode_without_script_keeps_selected_tools_reachable_in_the_actual_cli() {
    exercise("script", Some("read,sleep"), &["read", "sleep"], false).await;
}
