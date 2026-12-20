//! The shipped CLI must allow edits while background shell work is still alive.
use std::{process::Stdio, time::Duration};

use bruh_core::{
    Item,
    session_store::{SessionQuery, SessionStore},
};
use bruh_session_store::LocalStore;
use serde_json::json;

#[path = "harness/tool_mode.rs"]
mod tool_mode;

#[tokio::test]
async fn background_shell_can_wait_for_a_later_edit_without_blocking_it() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("target.txt"), "waiting\n").unwrap();
    tool_mode::pin_standard_tools(home.path());
    let fixture = home.path().join("provider.json");
    let call = |id: &str, name: &str, args: serde_json::Value| json!({"calls": [{"id": id, "name": name, "args": args.to_string()}]});
    std::fs::write(&fixture, json!({"steps": [
        call("background", "bash", json!({
            "command": "while ! grep -qx ready target.txt; do sleep 0.01; done; printf OBSERVED_EDIT",
            "background": true,
            "timeout_ms": 10000
        })),
        call("edit", "edit", json!({"path": "target.txt", "old": "waiting", "new": "ready"})),
        // Resolve the scoped handle from its receipt, not the local task counter.
        {"calls": [{"id": "collect", "name": "tasks", "args": "{\"action\":\"collect\"}", "future_id_from": "background"}]},
        {"text": "concurrent edit verified"}
    ]}).to_string()).unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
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
            "-p",
            "exercise concurrent tools",
        ])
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
        .expect("tool concurrency frontend timed out")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("target.txt")).unwrap(),
        "ready\n"
    );
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    let page = store.list(&SessionQuery::default()).unwrap();
    assert_eq!(page.sessions.len(), 1);
    let loaded = store.load(&page.sessions[0].path).unwrap();
    for id in ["background", "edit", "collect"] {
        let (text, is_error) = loaded
            .items
            .iter()
            .find_map(|item| match item {
                Item::ToolResult {
                    id: call,
                    output,
                    is_error,
                    ..
                } if call == id => Some((output, is_error)),
                _ => None,
            })
            .expect("each call has a durable result");
        assert!(!is_error, "{id}: {text}");
        if id == "collect" {
            // With the old lifetime-wide permit, edit cannot run until bash
            // times out; collecting then returns an error, never this marker.
            assert!(text.contains("OBSERVED_EDIT"), "{text}");
        }
    }
}
