//! audit-lifecycle throwaway reproduction (not part of bruh).
//!
//! W1: a daemon stopped by SIGTERM closes its conversations one after another
//! (`Hub::end_all`, crates/web/src/conversation.rs:4271-4289). Each conversation
//! whose work includes a process that does not die on SIGTERM costs one grace
//! (2 s). With enough of them the 15 s exit watchdog
//! (crates/cli/src/lifecycle.rs:175-191) ends the daemon instead.
#![cfg(unix)]

use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use bruh_web::{proto::bruh::web::v1 as pb, socket::Channel};
use serde_json::json;

fn spawn(home: &Path) -> Child {
    let socket = home.join("d.sock");
    let stderr = std::fs::File::create(home.join("stderr.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_bruh"))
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
        .env("HOME", home)
        .env(bruh_core::mock::SCRIPT_ENV, home.join("script.json"))
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("BRUH_WEB_TOKEN")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !socket.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the daemon did not listen"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    child
}

/// `count` conversations; in each, the model's one `script` call (script mode,
/// the product default) runs in the background and waits on a command that
/// ignores SIGTERM. Returns how long the daemon took to exit after SIGTERM,
/// its exit status, and what it printed.
async fn stop_with(count: usize) -> (Duration, Option<i32>, String, usize) {
    let home = tempfile::Builder::new().prefix("w1-").tempdir().unwrap();
    let home = home.path();
    let mut steps = Vec::new();
    for i in 0..count {
        let source = format!(
            "await bash(\"trap '' TERM; echo $$ > pgid-{i}; touch started-{i}; while :; do sleep 1; done\");"
        );
        steps.push(json!({"calls":[{
            "id": format!("s{i}"),
            "name": "script",
            "args": json!({"source": source, "background": true}).to_string(),
        }]}));
        steps.push(json!({"text": format!("started {i}")}));
    }
    std::fs::write(home.join("script.json"), json!({"steps": steps}).to_string()).unwrap();
    let mut daemon = spawn(home);
    let client = Channel::unix(home.join("d.sock")).client();
    for i in 0..count {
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
        while !home.join(format!("started-{i}")).exists() {
            assert!(
                Instant::now() < deadline,
                "command {i} never started; daemon said:\n{}",
                std::fs::read_to_string(home.join("stderr.log")).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Let the turn that started it end (its second step).
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    drop(client);
    let asked = Instant::now();
    unsafe { libc::kill(daemon.id() as i32, libc::SIGTERM) };
    let status = loop {
        if let Some(status) = daemon.try_wait().unwrap() {
            break status;
        }
        assert!(asked.elapsed() < Duration::from_secs(60), "the daemon did not stop");
        std::thread::sleep(Duration::from_millis(20));
    };
    let took = asked.elapsed();
    // Which of the commands are still there right after the daemon exited.
    std::thread::sleep(Duration::from_millis(300));
    let mut left = 0;
    for i in 0..count {
        if let Ok(pgid) = std::fs::read_to_string(home.join(format!("pgid-{i}")))
            && let Ok(pgid) = pgid.trim().parse::<i32>()
            && unsafe { libc::kill(-pgid, 0) } == 0
        {
            left += 1;
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }
    let stderr = std::fs::read_to_string(home.join("stderr.log")).unwrap_or_default();
    (took, status.code(), stderr, left)
}

#[tokio::test]
async fn audit_w1_a_daemon_with_many_busy_conversations_is_ended_by_its_watchdog() {
    for count in [1usize, 3, 8] {
        let (took, code, stderr, left) = stop_with(count).await;
        let watchdog = stderr.contains("teardown took over");
        eprintln!(
            "AUDIT-W1 conversations={count} exit_after={:.1}s status={code:?} watchdog_fired={watchdog} commands_left={left}",
            took.as_secs_f64()
        );
        for line in stderr.lines().filter(|l| l.contains("teardown")) {
            eprintln!("AUDIT-W1   daemon stderr: {line}");
        }
    }
}
