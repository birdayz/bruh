#![cfg(unix)]

mod harness;

use std::{path::Path, process::Stdio, time::Duration};

use bruh_core::{Item, Role, item::MessageOrigin};
use harness::{Pty, key};
use serde_json::{Value, json};

fn terminal_command(terminal: &mut Pty, text: &str) {
    terminal.type_text(text);
    terminal.send(key::ENTER);
}

async fn session(terminal: &mut Pty, home: &Path, args: &[&str]) -> std::process::Output {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .arg("session")
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("XDG_RUNTIME_DIR")
        .current_dir(home)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = command.output();
    tokio::pin!(output);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                result = &mut output => return result.unwrap(),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {
                    terminal.pump(Duration::ZERO);
                }
            }
        }
    })
    .await
    .expect("session command timed out while the terminal remained live")
}

fn result(output: std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn listed(terminal: &mut Pty, home: &Path) -> Vec<Value> {
    result(session(terminal, home, &["list", "--json"]).await)
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn real_terminal_fork_has_independent_messaging_and_native_grant_until_frontend_shutdown() {
    let home = tempfile::Builder::new()
        .prefix("bm-fork-")
        .tempdir()
        .unwrap();
    let source = r#"
        const page = await sessions.search({limit:100});
        const target = page.sessions.find(session => session.name === 'source-root');
        if (!target) throw new Error('source root missing from authorized catalog');
        const reply = await sessions.ask({id:target.id,message:'native fork question'});
        if (reply.text !== 'source native reply') throw new Error('wrong native answer');
        return reply;
    "#;
    let script = json!({"steps":[
        {"text":"source seed answer"},
        {"calls":[{"id":"fork-native", "name":"script", "args":json!({"source":source}).to_string()}]},
        {"text":"source native reply"},
        {"text":"fork external reply"},
        {"text":"hidden fork reply"},
        {"text":"source external reply"}
    ]});
    let fixture = home.path().join("provider.json");
    std::fs::write(&fixture, script.to_string()).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .args([
            "--provider",
            "mock/default",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color")
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("NO_COLOR")
        .current_dir(home.path());
    let mut terminal = Pty::spawn(command, 130, 32).unwrap();
    terminal.until_within(Duration::from_secs(20), |view| view.prompt().is_some());
    terminal_command(&mut terminal, "source seed");
    terminal.until(|view| {
        view.screen().contains("source seed answer") && view.status().contains("WAITING")
    });
    terminal_command(&mut terminal, ":name source-root");
    let mut last_listed = Vec::new();
    let source_entry = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let entries = listed(&mut terminal, home.path()).await;
            last_listed = entries.clone();
            if let Some(entry) = entries
                .into_iter()
                .find(|entry| entry["name"] == "source-root" && entry["online"] == true)
            {
                break entry;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        // What the catalog, the owner registry and the terminal said, so a
        // failure (macOS CI) says which half was missing: the name or the owner.
        let sessions = home.path().join(".bruh/sessions");
        let mut owners = String::new();
        for entry in std::fs::read_dir(sessions.join(".messaging/owners")).into_iter().flatten().flatten() {
            owners += &format!(
                "{}: {}\n",
                entry.path().display(),
                std::fs::read_to_string(entry.path()).unwrap_or_default()
            );
        }
        let files: Vec<_> = std::fs::read_dir(&sessions)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path().display().to_string())
            .collect();
        panic!(
            "source root did not register its named session\n--- last listed ---\n{last_listed:#?}\n--- owners ---\n{owners}--- sessions ---\n{files:#?}\n--- screen ---\n{}",
            terminal.vt.screen()
        )
    });
    let source_id = source_entry["id"].as_str().unwrap().to_owned();
    terminal_command(&mut terminal, ":fork");
    terminal.until_within(Duration::from_secs(20), |view| {
        view.screen().contains("Fork ready") && view.status().contains("WAITING")
    });
    terminal_command(&mut terminal, ":name fork-root");
    let entries = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let entries = listed(&mut terminal, home.path()).await;
            if entries
                .iter()
                .any(|entry| entry["name"] == "fork-root" && entry["online"] == true)
            {
                break entries;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fork root did not register its own session");
    let online: Vec<_> = entries
        .iter()
        .filter(|entry| entry["online"] == true)
        .collect();
    assert_eq!(online.len(), 2, "{entries:?}");
    let fork = online
        .into_iter()
        .find(|entry| entry["id"].as_str() != Some(source_id.as_str()))
        .expect("fork owner was not discovered");
    let fork_id = fork["id"].as_str().unwrap().to_owned();
    assert!(fork_id.starts_with("fork-"));
    let fork_path = std::path::PathBuf::from(fork["path"].as_str().unwrap());
    let answered = result(
        session(
            &mut terminal,
            home.path(),
            &[
                "send",
                &fork_id,
                "ask the source and answer",
                "--wait",
                "--json",
            ],
        )
        .await,
    );
    assert_eq!(answered["status"], "completed");
    assert_eq!(answered["text"], "fork external reply");
    let fork_request = answered["receipt"]["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    terminal.until(|view| {
        view.status().contains("WAITING") && view.screen().contains("fork external reply")
    });
    let fork_journal = bruh_session_store::load(&fork_path).unwrap();
    assert!(fork_journal.items.iter().any(|item| matches!(item, Item::ToolResult { id, output, is_error: false, .. } if id == "fork-native" && output.contains("source native reply"))));
    let source_path = std::path::PathBuf::from(source_entry["path"].as_str().unwrap());
    let source_journal = bruh_session_store::load(&source_path).unwrap();
    assert!(source_journal.items.iter().any(|item| matches!(item, Item::Message { role: Role::User, origin: Some(MessageOrigin::Agent), text, .. } if text.contains("native fork question"))));
    terminal_command(&mut terminal, ":live");
    terminal.until_volatile(|view| view.screen().contains("Live sessions"));
    terminal.send(key::DOWN);
    terminal.send(key::ENTER);
    terminal.until(|view| {
        view.status().contains("WAITING") && view.screen().contains("source native reply")
    });
    let hidden = result(
        session(
            &mut terminal,
            home.path(),
            &["send", &fork_id, "answer while hidden", "--wait", "--json"],
        )
        .await,
    );
    assert_eq!(hidden["text"], "hidden fork reply");
    let source = result(
        session(
            &mut terminal,
            home.path(),
            &[
                "send",
                &source_id,
                "source is still live",
                "--wait",
                "--json",
            ],
        )
        .await,
    );
    assert_eq!(source["text"], "source external reply");
    let source_request = source["receipt"]["request_id"].as_str().unwrap().to_owned();
    assert_eq!(
        listed(&mut terminal, home.path())
            .await
            .iter()
            .filter(|entry| entry["online"] == true)
            .count(),
        2
    );
    terminal_command(&mut terminal, ":quit");
    assert!(terminal.wait_for_exit(Duration::from_secs(20)).success());
    let entries = listed(&mut terminal, home.path()).await;
    for (request_id, expected) in [
        (&fork_request, "fork external reply"),
        (&source_request, "source external reply"),
    ] {
        let durable =
            result(session(&mut terminal, home.path(), &["wait", request_id, "--json"]).await);
        assert_eq!(durable["text"], expected);
    }
    for id in [&source_id, &fork_id] {
        assert!(
            entries
                .iter()
                .any(|entry| entry["id"] == id.as_str() && entry["online"] == false),
            "owner {id} remained registered: {entries:?}"
        );
        let offline = session(
            &mut terminal,
            home.path(),
            &["send", id, "must not reopen", "--request", "--json"],
        )
        .await;
        assert!(!offline.status.success());
        assert!(String::from_utf8_lossy(&offline.stderr).contains("offline"));
    }
}
