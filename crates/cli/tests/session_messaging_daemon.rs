#![cfg(unix)]

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use bruh_core::{Item, Role, item::MessageOrigin, messaging::SessionMessenger, session::Loaded};
use bruh_web::{proto::bruh::web::v1 as pb, socket::Channel};
use serde_json::{Value, json};

async fn journal(path: &Path, predicate: impl Fn(&Loaded) -> bool) -> Loaded {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(loaded) = bruh_session_store::load(path)
                && predicate(&loaded)
            {
                return loaded;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("hosted conversation did not commit the expected item")
}

fn answered(loaded: &Loaded, answer: &str) -> bool {
    loaded.items.iter().any(
        |item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == answer),
    )
}

fn options() -> pb::ConversationOptions {
    pb::ConversationOptions {
        profile: pb::ConversationProfile::Terminal.into(),
        no_context_files: true,
        no_skills: true,
        no_browser: true,
        no_desktop: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn production_daemon_factory_grants_native_send_ask_wait_to_its_actual_source() {
    let home = tempfile::Builder::new()
        .prefix("bm-daemon-")
        .tempdir()
        .unwrap();
    let socket = home.path().join("daemon.sock");
    let native = r#"
        const catalog = await sessions.search({limit:100});
        const target = catalog.sessions.find(session => session.name === 'native-target');
        if (!target) throw new Error('native target missing from catalog');
        const receipt = await sessions.send({id:target.id,message:'native send request',request:true});
        const waited = await sessions.wait({requestId:receipt.requestId});
        if (waited.text !== 'native waited answer') throw new Error('wrong correlated wait answer');
        const asked = await sessions.ask({id:target.id,message:'native ask request'});
        if (asked.text !== 'native asked answer') throw new Error('wrong correlated ask answer');
        return JSON.stringify({requestId:receipt.requestId,waited:waited.text,asked:asked.text});
    "#;
    let fixture = home.path().join("provider.json");
    std::fs::write(&fixture, json!({"steps":[
        {"text":"target seed"},
        {"calls":[{"id":"daemon-native", "name":"script", "args":json!({"source":native}).to_string()}]},
        {"text":"native waited answer"},
        {"text":"native asked answer"},
        {"text":"source native finished"}
    ]}).to_string()).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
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
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .env_remove("XDG_RUNTIME_DIR")
        .env_remove("BRUH_WEB_TOKEN")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !socket.exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "daemon exited before binding its socket"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("daemon did not bind its socket");
    let client = Channel::unix(&socket).client();
    client
        .get_account(pb::GetAccountRequest::default())
        .await
        .unwrap();
    let target_id = client
        .create_conversation(pb::CreateConversationRequest {
            cwd: home.path().display().to_string(),
            options: options().into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    let target_path = home
        .path()
        .join(format!(".bruh/sessions/web-{target_id}.jsonl"));
    client
        .send(pb::SendRequest {
            conversation_id: target_id.clone(),
            text: "seed target".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    journal(&target_path, |loaded| answered(loaded, "target seed")).await;
    client
        .rename_conversation(pb::RenameConversationRequest {
            id: target_id,
            title: "native-target".into(),
            revision: 0,
            ..Default::default()
        })
        .await
        .unwrap();
    let source_id = client
        .create_conversation(pb::CreateConversationRequest {
            cwd: home.path().display().to_string(),
            options: options().into(),
            ..Default::default()
        })
        .await
        .unwrap()
        .into_owned()
        .id;
    let source_path = home
        .path()
        .join(format!(".bruh/sessions/web-{source_id}.jsonl"));
    client
        .send(pb::SendRequest {
            conversation_id: source_id,
            text: "exercise native messaging".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let source = journal(&source_path, |loaded| {
        loaded
            .items
            .iter()
            .any(|item| matches!(item, Item::ToolResult { id, .. } if id == "daemon-native"))
    })
    .await;
    let output = source
        .items
        .iter()
        .find_map(|item| match item {
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } if id == "daemon-native" => {
                assert!(
                    !is_error,
                    "production CliFactory dropped its messaging grant: {output}"
                );
                Some(output)
            }
            _ => None,
        })
        .unwrap();
    let result: Value = serde_json::from_str(output).unwrap();
    assert_eq!(result["waited"], "native waited answer");
    assert_eq!(result["asked"], "native asked answer");
    journal(&source_path, |loaded| {
        answered(loaded, "source native finished")
    })
    .await;
    let target = journal(&target_path, |loaded| {
        answered(loaded, "native asked answer")
    })
    .await;
    for message in ["native send request", "native ask request"] {
        assert_eq!(target.items.iter().filter(|item| matches!(item, Item::Message { role: Role::User, origin: Some(MessageOrigin::Agent), text, .. } if text.contains(message))).count(), 1);
    }
    let request_id = result["requestId"].as_str().unwrap();
    let ledger = home.path().join(format!(
        ".bruh/sessions/.messaging/ledger/{request_id}.json"
    ));
    let entry: Value = serde_json::from_slice(&std::fs::read(ledger).unwrap()).unwrap();
    assert_eq!(entry["envelope"]["source"]["agent"], "root");
    let issuing_path = PathBuf::from(
        entry["envelope"]["source"]["identity"]["session"]
            .as_str()
            .unwrap(),
    );
    assert_eq!(issuing_path, source_path);
    assert_ne!(issuing_path, target_path);
    assert_eq!(entry["outcome"]["text"], "native waited answer");
    let directory =
        bruh_web::session_messaging::Directory::new(home.path().join(".bruh/sessions")).unwrap();
    assert!(
        directory.external().wait(request_id).await.is_err(),
        "a native receipt is not external authority"
    );
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
