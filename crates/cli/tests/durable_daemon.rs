//! Durable execution through the real binary (RFC 0035): a daemon stopped by
//! SIGTERM in the middle of a turn leaves the turn running in its journal, and
//! the next daemon continues it with no client attached.
#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use bruh_core::{Item, Role, session::Loaded};
use bruh_web::{proto::bruh::web::v1 as pb, socket::Channel};
use serde_json::json;

#[path = "harness/tool_mode.rs"]
mod tool_mode;

fn spawn(home: &Path, extra: &[&str]) -> Child {
    let socket = home.join("d.sock");
    tool_mode::pin_standard_tools(home);
    let mut child = Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "daemon",
            "--provider",
            "mock/default",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--socket",
        ])
        .arg(&socket)
        .args(extra)
        .env("HOME", home)
        .env(bruh_core::mock::SCRIPT_ENV, home.join("script.json"))
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("BRUH_WEB_TOKEN")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !socket.exists() {
        assert!(child.try_wait().unwrap().is_none(), "the daemon exited");
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the daemon did not listen"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    child
}

fn stop(child: &mut Child) {
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the daemon did not stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

async fn journal(path: &Path, predicate: impl Fn(&Loaded) -> bool) -> Loaded {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Ok(loaded) = bruh_session_store::load(path)
                && predicate(&loaded)
            {
                return loaded;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the journal never showed it")
}

fn answered(loaded: &Loaded, answer: &str) -> bool {
    loaded.items.iter().any(
        |item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == answer),
    )
}

struct Kill(Child);

impl Drop for Kill {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The first daemon's model: a `bash` call that is still running when the
/// daemon is stopped, and outlives it under its supervisor. It counts its runs.
fn first_script(home: &Path) {
    let command = "echo run >> runs; touch started; sleep 4; echo finished";
    std::fs::write(
        home.join("script.json"),
        json!({"steps":[
            {"calls":[{"id":"b1","name":"bash","args":json!({"command":command}).to_string()}]},
            {"text":"never reached"},
        ]})
        .to_string(),
    )
    .unwrap();
}

async fn start_turn(home: &Path) -> PathBuf {
    let client = Channel::unix(home.join("d.sock")).client();
    let id = client
        .create_conversation(pb::CreateConversationRequest {
            cwd: home.display().to_string(),
            options: pb::ConversationOptions {
                profile: pb::ConversationProfile::Terminal.into(),
                no_context_files: true,
                no_skills: true,
                no_browser: true,
                no_desktop: true,
                ..Default::default()
            }
            .into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    client
        .send(pb::SendRequest {
            conversation_id: id.clone(),
            text: "go".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !home.join("started").exists() {
        assert!(Instant::now() < deadline, "the command never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    home.join(format!(".bruh/sessions/web-{id}.jsonl"))
}

#[tokio::test]
async fn a_daemon_stopped_mid_turn_leaves_it_for_the_next_one_to_finish() {
    let home = tempfile::Builder::new().prefix("bd-").tempdir().unwrap();
    first_script(home.path());
    let mut first = Kill(spawn(home.path(), &[]));
    let path = start_turn(home.path()).await;
    stop(&mut first.0);

    // Nothing recorded the turn as ended.
    let left = bruh_session_store::load(&path).unwrap();
    assert!(!answered(&left, "never reached"));
    assert!(
        !left
            .items
            .iter()
            .any(|item| matches!(item, Item::ToolResult { id, .. } if id == "b1")),
        "the suspended call was answered"
    );

    // The next daemon continues it: no client connects.
    std::fs::write(
        home.path().join("script.json"),
        json!({"steps":[{"text":"resumed answer"}]}).to_string(),
    )
    .unwrap();
    let _second = Kill(spawn(home.path(), &[]));
    let done = journal(&path, |loaded| answered(loaded, "resumed answer")).await;
    let result = done
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult { id, output, .. } if id == "b1" => Some(output.clone()),
            _ => None,
        })
        .expect("the call is answered");
    // The command kept running through the restart, and the next daemon
    // reattached to it: its real result, from its one and only run.
    assert!(result.contains("finished"), "{result}");
    assert_eq!(
        std::fs::read_to_string(home.path().join("runs")).unwrap(),
        "run\n",
        "the command ran once"
    );
}

#[tokio::test]
async fn no_resume_leaves_the_turn_alone() {
    let home = tempfile::Builder::new().prefix("bd-").tempdir().unwrap();
    first_script(home.path());
    let mut first = Kill(spawn(home.path(), &[]));
    let path = start_turn(home.path()).await;
    stop(&mut first.0);
    std::fs::write(
        home.path().join("script.json"),
        json!({"steps":[{"text":"resumed answer"}]}).to_string(),
    )
    .unwrap();
    let _second = Kill(spawn(home.path(), &["--no-resume"]));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let loaded = bruh_session_store::load(&path).unwrap();
    assert!(!answered(&loaded, "resumed answer"));
}
