//! Finite/plain roots use the same naming policy without adding title JSON to
//! piped assistant output. Unsupported storage must never dispatch title work.
use bruh_core::session_store::{SessionQuery, SessionStore};
use std::{path::Path, process::Stdio, time::Duration};

async fn run(home: &Path, flags: &[&str]) -> std::process::Output {
    let script = home.join("provider.json");
    std::fs::write(
        &script,
        serde_json::json!({
            "steps": [{"text": "main-answer-token"}],
            "auto_names": ["One-shot session title"]
        })
        .to_string(),
    )
    .unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .args(flags)
        .args(["-p", "Implement useful automatic session titles"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(25), child.wait_with_output())
        .await
        .expect("finite naming frontend did not exit")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("main-answer-token"), "{stdout}");
    assert!(
        !stdout.contains("One-shot session title"),
        "metadata leaked into the answer: {stdout}"
    );
    assert!(
        !stdout.contains("\"name\""),
        "private title JSON leaked: {stdout}"
    );
    output
}

#[tokio::test]
async fn one_shot_names_its_persistent_session_without_polluting_the_answer() {
    let home = tempfile::tempdir().unwrap();
    run(home.path(), &[]).await;
    let store = bruh_session_store::LocalStore::new(&home.path().join(".bruh")).unwrap();
    let saved = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .remove(0);
    assert_eq!(saved.name.as_deref(), Some("One-shot session title"));
    let state = store.automatic_name_state(&saved.path).unwrap().unwrap();
    assert_eq!(state.attempted_through_human_turn, 1);
    let loaded = store.load(&saved.path).unwrap();
    let naming: Vec<_> = loaded
        .auxiliary
        .iter()
        .filter(|call| call.purpose == "session_name")
        .collect();
    assert_eq!(naming.len(), 1);
    // The bounded request: one message under the naming system prompt, not
    // the conversation's prefix.
    assert_eq!(naming[0].request.items, 1);
    assert!(naming[0].system_bytes < 512, "{}", naming[0].system_bytes);
    assert!(loaded.items.iter().all(|item| {
        !matches!(item, bruh_core::Item::Message { text, .. } if text.contains("One-shot session title"))
    }));
}

#[tokio::test]
async fn plain_repl_accepts_input_while_idle_naming_is_pending() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let home = tempfile::tempdir().unwrap();
    // Initialize the observer before its write transaction can race an idle claim.
    let store = bruh_session_store::LocalStore::new(&home.path().join(".bruh")).unwrap();
    let script = home.path().join("provider.json");
    std::fs::write(
        &script,
        serde_json::json!({
            "steps": [{"text":"first-answer-token"},{"text":"second-answer-token"}],
            "auto_names": [{"name":"Delayed title", "delay_ms":60000}]
        })
        .to_string(),
    )
    .unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    input
        .write_all(b"Implement automatic naming\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if output
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("first-answer-token")
            {
                break;
            }
        }
        loop {
            let sessions = store.list(&SessionQuery::default()).unwrap();
            if let Some(session) = sessions.sessions.first()
                && store
                    .automatic_name_state(&session.path)
                    .unwrap()
                    .is_some_and(|state| state.attempted_through_human_turn == 1)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first turn did not reach idle naming");
    input
        .write_all(b"Now continue the real conversation\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if output
                .next_line()
                .await
                .unwrap()
                .unwrap()
                .contains("second-answer-token")
            {
                break;
            }
        }
    })
    .await
    .expect("idle title work blocked the next human input");
    drop(input);
    let output = tokio::time::timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .expect("EOF did not cancel idle maintenance")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn jsonl_and_sessionless_roots_do_not_make_automatic_title_requests() {
    let home = tempfile::tempdir().unwrap();
    run(home.path(), &["--storage", "jsonl"]).await;
    let store = bruh_session_store::JsonlStore::new(&home.path().join(".bruh")).unwrap();
    let saved = store
        .list(&SessionQuery::default())
        .unwrap()
        .sessions
        .remove(0);
    assert!(saved.name.is_none());
    assert!(store.load(&saved.path).unwrap().auxiliary.is_empty());
    assert!(!home.path().join(".bruh/state.sqlite").exists());
    let home = tempfile::tempdir().unwrap();
    run(home.path(), &["--no-session"]).await;
    assert!(!home.path().join(".bruh/sessions").exists());
    assert!(!home.path().join(".bruh/state.sqlite").exists());
}
