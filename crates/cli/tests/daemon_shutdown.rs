//! A daemon stopped by a signal closes its conversations at once, so the
//! bound is one grace however many there are (lifecycle.md, "Signals"; #109).
//! Each conversation here holds a command that ignores `SIGTERM` and so costs
//! a whole grace: closed one after another, six of them take five graces
//! more than one does (about 12 s instead of about 2 s).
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
/// the product default) runs in the background and waits on a Node child that
/// ignores SIGTERM. Unlike supervised Bash jobs, these children belong to the
/// script and cannot survive daemon suspension. Returns how long exit took,
/// its exit status, what it printed, and how many of the commands outlived it.
async fn stop_with(count: usize) -> (Duration, Option<i32>, String, usize) {
    let home = tempfile::Builder::new().prefix("shutdown-").tempdir().unwrap();
    let home = home.path();
    let mut steps = Vec::new();
    for i in 0..count {
        let source = format!(
            r#"import {{ spawn }} from 'node:child_process';
            const child = spawn('/bin/sh', ['-c', "trap '' TERM; echo $$ > pgid-{i}; touch started-{i}; exec sleep 120"]);
            await new Promise(resolve => child.on('close', resolve));"#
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

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_closes_its_busy_conversations_concurrently() {
    let (one, code, stderr, left) = stop_with(1).await;
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(left, 0);
    let (six, code, stderr, left) = stop_with(6).await;
    assert_eq!(code, Some(0), "one conversation: {one:?}, six: {six:?}\n{stderr}");
    assert!(!stderr.contains("teardown took over"), "{stderr}");
    assert_eq!(left, 0);
    // Sequential closes cost one grace (2 s) per further conversation: ten
    // seconds more. Concurrent ones cost about the same as one.
    assert!(
        six < one + Duration::from_secs(4),
        "six conversations took {six:?}, one took {one:?}"
    );
}
