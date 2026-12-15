//! Shipped frontend startup must select an account, not just report its name.
//! Isolated same-type provider leaves record actual requests; no credentials,
//! external network, or replacement application factory is involved.
#![cfg(target_os = "linux")]

#[path = "provider_startup/fixture.rs"]
mod fixture;

use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use bruh_core::Item;
use bruh_web::proto::bruh::web::v1 as pb;
use fixture::*;
use pb::__buffa::oneof::{agent_update::Change, watch_response::Update};
use serde_json::{Value, json};

#[tokio::test]
async fn terminal_explicit_instance_routes_inference_and_persists_the_complete_pair() {
    let fixture = Fixture::new(FIRST).await;
    let journal = fixture.home().join("explicit.jsonl");
    let output = fixture
        .terminal(
            &journal,
            &["--provider", &selector(SECOND), "--model", SAVED_MODEL],
        )
        .await;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains(&marker(SECOND)));
    fixture.assert_recipient(SECOND, SAVED_MODEL);
    assert_saved(
        &bruh_session_store::load(&journal).unwrap(),
        SECOND,
        SAVED_MODEL,
    );
}

#[tokio::test]
async fn terminal_structured_selection_routes_inference_and_persists_the_complete_pair() {
    let fixture = Fixture::new(SECOND).await;
    let journal = fixture.home().join("configured.jsonl");
    let output = fixture.terminal(&journal, &[]).await;
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains(&marker(SECOND)));
    fixture.assert_recipient(SECOND, SAVED_MODEL);
    assert_saved(
        &bruh_session_store::load(&journal).unwrap(),
        SECOND,
        SAVED_MODEL,
    );
}

#[tokio::test]
async fn terminal_missing_selected_instance_never_substitutes_a_configured_sibling() {
    for explicit in [true, false] {
        let fixture = Fixture::new(if explicit { FIRST } else { "missing" }).await;
        let journal = fixture.home().join("missing.jsonl");
        let selector = selector("missing");
        let flags = if explicit {
            vec!["--provider", &selector, "--model", SAVED_MODEL]
        } else {
            vec![]
        };
        let output = fixture.terminal(&journal, &flags).await;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("unknown provider `anthropic/missing`"),
            "{stderr}"
        );
        assert!(fixture.requests(FIRST).is_empty());
        assert!(fixture.requests(SECOND).is_empty());
        assert!(!journal.exists());
    }
}

async fn saved_account2(fixture: &Fixture) -> std::path::PathBuf {
    let journal = fixture.home().join("saved.jsonl");
    let output = fixture
        .terminal(
            &journal,
            &["--provider", &selector(SECOND), "--model", SAVED_MODEL],
        )
        .await;
    success(&output);
    assert_saved(
        &bruh_session_store::load(&journal).unwrap(),
        SECOND,
        SAVED_MODEL,
    );
    fixture.assert_recipient(SECOND, SAVED_MODEL);
    fixture.clear_requests();
    journal
}

#[tokio::test]
async fn terminal_resume_routes_the_first_request_to_saved_account2_not_global_account1() {
    let fixture = Fixture::new(FIRST).await;
    let journal = saved_account2(&fixture).await;
    fixture.configure_selection(FIRST, OVERRIDE_MODEL, Some("high"), true);
    let output = fixture
        .run(
            fixture
                .command()
                .args(["--plain", "--resume"])
                .arg(&journal)
                .args(["-p", "continue the saved account conversation"]),
        )
        .await;
    success(&output);
    let request = fixture.assert_recipient(SECOND, SAVED_MODEL);
    assert!(
        request.pointer("/output_config/effort").is_none(),
        "{request}"
    );
    let history = request["messages"].to_string();
    assert!(
        history.contains("identify the selected account"),
        "{history}"
    );
    assert!(history.contains(&marker(SECOND)), "{history}");
    assert!(
        history.contains("continue the saved account conversation"),
        "{history}"
    );
    let loaded = bruh_session_store::load(&journal).unwrap();
    assert_saved(&loaded, SECOND, SAVED_MODEL);
    assert_eq!(
        loaded
            .items
            .iter()
            .filter(|item| matches!(item,
        Item::Message { text, .. } if text == &marker(SECOND)))
            .count(),
        2
    );
}

#[tokio::test]
async fn terminal_resume_missing_saved_account2_fails_even_when_account1_is_ready() {
    let fixture = Fixture::new(FIRST).await;
    let journal = saved_account2(&fixture).await;
    fixture.configure_selection(FIRST, OVERRIDE_MODEL, Some("high"), false);
    let before = std::fs::read(&journal).unwrap();
    let output = fixture
        .run(
            fixture
                .command()
                .args(["--plain", "--resume"])
                .arg(&journal)
                .args(["-p", "do not send saved history to its sibling"]),
        )
        .await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown provider `anthropic/account2`"),
        "{stderr}"
    );
    assert!(fixture.requests(FIRST).is_empty());
    assert!(fixture.requests(SECOND).is_empty());
    assert_eq!(std::fs::read(&journal).unwrap(), before);
}

#[tokio::test]
async fn terminal_resume_intentional_provider_model_and_effort_flags_override_saved_selection() {
    let fixture = Fixture::new(FIRST).await;
    let source = saved_account2(&fixture).await;
    let before = std::fs::read(&source).unwrap();
    for (name, model, effort, flags) in [
        (
            SECOND,
            SAVED_MODEL,
            Some("low"),
            vec!["--effort".to_owned(), "low".to_owned()],
        ),
        (
            SECOND,
            OVERRIDE_MODEL,
            None,
            vec!["--model".to_owned(), OVERRIDE_MODEL.to_owned()],
        ),
        (
            SECOND,
            OVERRIDE_MODEL,
            Some("low"),
            vec![
                "--model".to_owned(),
                OVERRIDE_MODEL.to_owned(),
                "--effort".to_owned(),
                "low".to_owned(),
            ],
        ),
        (
            FIRST,
            DEFAULT_MODEL,
            None,
            vec!["--provider".to_owned(), selector(FIRST)],
        ),
        (
            FIRST,
            OVERRIDE_MODEL,
            None,
            vec![
                "--provider".to_owned(),
                selector(FIRST),
                "--model".to_owned(),
                OVERRIDE_MODEL.to_owned(),
            ],
        ),
    ] {
        // A deliberate provider override also works when the saved account no
        // longer exists. Model/effort-only overrides retain the saved account,
        // never its sibling's unrelated model or configured high effort.
        fixture.configure_selection(FIRST, OVERRIDE_MODEL, Some("high"), name == SECOND);
        fixture.clear_requests();
        let destination = fixture.home().join(format!(
            "override-{name}-{model}-{}.jsonl",
            effort.unwrap_or("default")
        ));
        let output = fixture
            .run(
                fixture
                    .command()
                    .args(["--plain", "--resume"])
                    .arg(&source)
                    .arg("--session")
                    .arg(&destination)
                    .args(&flags)
                    .args(["-p", "continue with an intentional override"]),
            )
            .await;
        success(&output);
        let request = fixture.assert_recipient(name, model);
        match effort {
            Some(effort) => assert_eq!(request["output_config"]["effort"], effort),
            None => assert!(
                request.pointer("/output_config/effort").is_none(),
                "{request}"
            ),
        }
        assert!(request["messages"].to_string().contains(&marker(SECOND)));
        assert_saved(
            &bruh_session_store::load(&destination).unwrap(),
            name,
            model,
        );
        assert_eq!(std::fs::read(&source).unwrap(), before);
    }
}

/// A daemon conversation over its real socket, as `bruh --attach` drives it:
/// open a new one here or the saved journal, send a fresh turn (replayed text
/// alone is not an inference-routing oracle) and wait for its end. Returns the
/// journal and the transcript's message texts.
async fn daemon_conversation(
    fixture: &Fixture,
    extra: &[&str],
    saved: Option<&Path>,
) -> Result<(PathBuf, Vec<String>), String> {
    let socket = fixture.home().join("daemon.sock");
    let mut command = fixture.command();
    command
        .args(["daemon", "--socket"])
        .arg(&socket)
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut daemon = command.spawn().unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while !socket.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the daemon did not listen");
    let client = bruh_web::socket::Channel::unix(&socket).client();
    let result = tokio::time::timeout(TIMEOUT, async {
        let mut create = pb::CreateConversationRequest::default();
        match saved {
            Some(journal) => create.path = Some(journal.display().to_string()),
            None => create.cwd = fixture.home().display().to_string(),
        }
        let id = client
            .create_conversation(create)
            .await
            .map_err(|error| error.to_string())?
            .into_owned()
            .id;
        let mut stream = client
            .watch(pb::WatchRequest {
                conversation_id: id.clone(),
                ..Default::default()
            })
            .await
            .map_err(|error| error.to_string())?;
        let mut journal = None;
        let mut texts = Vec::new();
        loop {
            let message = stream
                .message()
                .await
                .map_err(|error| error.to_string())?
                .ok_or("the watch ended")?
                .to_owned_message();
            match message.update {
                Some(Update::Snapshot(snapshot)) if journal.is_none() => {
                    journal = snapshot.session_path.map(PathBuf::from);
                    client
                        .send(pb::SendRequest {
                            conversation_id: id.clone(),
                            text: "infer through the selected account".into(),
                            ..Default::default()
                        })
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Some(Update::Agent(update)) => match update.change {
                    Some(Change::Entry(entry)) => {
                        if let Some(Item::Message { text, .. }) =
                            bruh_web::proto_conv::entry_to_item(&entry)
                        {
                            texts.push(text);
                        }
                    }
                    Some(Change::TurnEnded(ended)) => {
                        if ended.reason.as_known() != Some(pb::turn_ended::Reason::REASON_COMPLETE)
                        {
                            return Err(format!("the turn did not complete: {}", ended.error));
                        }
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok((journal.ok_or("the snapshot named no journal")?, texts))
    })
    .await
    .expect("the daemon conversation timed out");
    // SIGTERM is how the daemon is stopped; every conversation closes first.
    unsafe { libc::kill(daemon.id().unwrap() as libc::pid_t, libc::SIGTERM) };
    tokio::time::timeout(TIMEOUT, daemon.wait())
        .await
        .expect("the daemon did not exit on SIGTERM")
        .unwrap();
    let _ = std::fs::remove_file(&socket);
    result
}

#[tokio::test]
async fn daemon_startup_routes_explicit_and_configured_named_instances() {
    for explicit in [true, false] {
        let fixture = Fixture::new(if explicit { FIRST } else { SECOND }).await;
        let selector = selector(SECOND);
        let flags = if explicit {
            vec!["--provider", &selector, "--model", SAVED_MODEL]
        } else {
            vec![]
        };
        let (_, texts) = daemon_conversation(&fixture, &flags, None).await.unwrap();
        assert!(texts.contains(&marker(SECOND)), "{texts:?}");
        fixture.assert_recipient(SECOND, SAVED_MODEL);
        assert_saved(&fixture.sole_session(), SECOND, SAVED_MODEL);
    }
}

#[tokio::test]
async fn daemon_reopen_uses_saved_account2_despite_global_account1() {
    let fixture = Fixture::new(SECOND).await;
    let (journal, _) = daemon_conversation(&fixture, &[], None).await.unwrap();
    fixture.assert_recipient(SECOND, SAVED_MODEL);
    fixture.configure_selection(FIRST, OVERRIDE_MODEL, Some("high"), true);
    fixture.clear_requests();
    daemon_conversation(&fixture, &[], Some(&journal))
        .await
        .unwrap();
    let request = fixture.assert_recipient(SECOND, SAVED_MODEL);
    assert!(
        request.pointer("/output_config/effort").is_none(),
        "{request}"
    );
    assert!(request["messages"].to_string().contains(&marker(SECOND)));
    assert_saved(&fixture.sole_session(), SECOND, SAVED_MODEL);
}

#[tokio::test]
async fn daemon_reopen_rejects_missing_saved_account_without_using_its_sibling() {
    let fixture = Fixture::new(SECOND).await;
    let (journal, _) = daemon_conversation(&fixture, &[], None).await.unwrap();
    fixture.configure_selection(FIRST, OVERRIDE_MODEL, Some("high"), false);
    fixture.clear_requests();
    let error = daemon_conversation(&fixture, &[], Some(&journal))
        .await
        .unwrap_err();
    assert!(
        error.contains("unavailable provider `anthropic/account2`"),
        "{error}"
    );
    assert!(fixture.requests(FIRST).is_empty());
    assert!(fixture.requests(SECOND).is_empty());
    assert_saved(&fixture.sole_session(), SECOND, SAVED_MODEL);
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    success(&output);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[tokio::test]
async fn review_production_startup_routes_explicit_and_configured_named_instances() {
    for explicit in [true, false] {
        let fixture = Fixture::new(if explicit { FIRST } else { SECOND }).await;
        let repo = fixture.home().join("repo");
        std::fs::create_dir_all(repo.join(".bruh/review")).unwrap();
        std::fs::write(
            repo.join(".bruh/review/config.yaml"),
            "combine_core_below_lines: 1000\n",
        )
        .unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("lib.rs"), "pub fn one() -> u32 { 1 }\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        std::fs::write(repo.join("lib.rs"), "pub fn one() -> u32 { 2 }\n").unwrap();
        git(&repo, &["commit", "-q", "-am", "change one"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        std::fs::write(
            fixture.home().join("review-result.json"),
            json!({
                "lens":"core", "reviewed":head,
                "scope":{"reviewed":["lib.rs"],"not_reviewed":[]},
                "summary":"The fixture change is clean.","findings":[]
            })
            .to_string(),
        )
        .unwrap();
        let mut command = fixture.command();
        command.args(["review", "HEAD"]).current_dir(&repo);
        if explicit {
            command.args(["--provider", &selector(SECOND), "--model", SAVED_MODEL]);
        }
        let output = fixture.run(&mut command).await;
        success(&output);
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("# Code review: ACK"));
        fixture.assert_recipient(SECOND, SAVED_MODEL);
        let run = std::fs::read_dir(fixture.home().join(".bruh/review/runs"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        // `bruh review` intentionally has no root journal. Its durable run
        // and report label the complete pair actually used by the reviewer.
        let plan: Value =
            serde_json::from_slice(&std::fs::read(run.join("run.json")).unwrap()).unwrap();
        assert_eq!(
            plan["lenses"][0]["reviewer"],
            format!("{}/{SAVED_MODEL}", selector(SECOND))
        );
        let report: Value =
            serde_json::from_slice(&std::fs::read(run.join("report.json")).unwrap()).unwrap();
        assert_eq!(
            report["lenses"][0]["reviewer"],
            format!("{}/{SAVED_MODEL}", selector(SECOND))
        );
    }
}
