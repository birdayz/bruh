#![cfg(unix)]

use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};

use bruh_core::{
    Item, Role,
    item::MessageOrigin,
    session_store::{SessionQuery, SessionStore},
};
use bruh_session_store::LocalStore;
use serde_json::{Value, json};
use tokio::process::{Child, Command};

#[path = "harness/tool_mode.rs"]
mod tool_mode;

fn cli(home: &Path) -> Command {
    tool_mode::pin_standard_tools(home);
    let mut command = Command::new(env!("CARGO_BIN_EXE_bruh"));
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("XDG_RUNTIME_DIR")
        .current_dir(home)
        .kill_on_drop(true);
    command
}

async fn session(home: &Path, args: &[&str]) -> Output {
    tokio::time::timeout(
        Duration::from_secs(20),
        cli(home).arg("session").args(args).output(),
    )
    .await
    .expect("session command timed out")
    .unwrap()
}

fn json_output(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON: {error}: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

async fn marker(path: &Path) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while !path.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture did not reach its gate");
}

fn held_call(id: &str, gate: &str) -> Value {
    json!({"id":id, "name":"bash", "args":json!({
        "command":format!("printf entered > {gate}.entered; while [ ! -f {gate}.release ]; do sleep 0.02; done")
    }).to_string()})
}

struct Owner {
    child: Child,
    home: tempfile::TempDir,
}

impl Owner {
    async fn start(steps: Value) -> Self {
        let home = tempfile::Builder::new().prefix("bm-").tempdir().unwrap();
        Self::start_in(home, steps).await
    }

    async fn start_in(home: tempfile::TempDir, steps: Value) -> Self {
        Self::start_with_storage(home, steps, "sqlite-jsonl").await
    }

    async fn start_with_storage(home: tempfile::TempDir, steps: Value, storage: &str) -> Self {
        std::fs::write(
            home.path().join("provider.json"),
            json!({"steps":steps}).to_string(),
        )
        .unwrap();
        let child = cli(home.path())
            .args([
                "--plain",
                "--provider",
                "mock/default",
                "--no-context-files",
                "--no-browser",
                "--no-desktop",
                "--no-skills",
                "--storage",
                storage,
                "--session",
            ])
            .arg(home.path().join(".bruh/sessions/receiver.jsonl"))
            .env(
                bruh_core::mock::SCRIPT_ENV,
                home.path().join("provider.json"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut owner = Self { child, home };
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                assert!(
                    owner.child.try_wait().unwrap().is_none(),
                    "owner exited before registering"
                );
                let output =
                    session(owner.home.path(), &["list", "--storage", storage, "--json"]).await;
                if output.status.success()
                    && json_output(&output)
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|entry| entry["id"] == "receiver" && entry["online"] == true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("owner did not register");
        owner
    }

    fn store(&self) -> LocalStore {
        LocalStore::new(&self.home.path().join(".bruh")).unwrap()
    }

    async fn stop(mut self) {
        self.child.start_kill().unwrap();
        self.child.wait().await.unwrap();
    }
}

fn queued_uuid(output: &Output) -> uuid::Uuid {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let id = stdout
        .strip_prefix("queued ")
        .and_then(|value| value.strip_suffix('\n'))
        .expect("human send must print exactly one queued receipt");
    let parsed = uuid::Uuid::parse_str(id).expect("queued receipt must contain an actual UUID");
    assert_eq!(parsed.to_string(), id);
    parsed
}

fn queued_stderr(output: &Output) -> Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let receipt: Value = serde_json::from_str(
        stderr
            .lines()
            .find_map(|line| line.strip_prefix("queued "))
            .expect("wait must first expose its queued receipt"),
    )
    .unwrap();
    let id = receipt["request_id"].as_str().unwrap();
    assert_eq!(uuid::Uuid::parse_str(id).unwrap().to_string(), id);
    assert_eq!(receipt["kind"], "request");
    receipt
}

#[tokio::test]
async fn human_cli_list_and_note_receipts_use_the_default_output_and_note_semantics() {
    let owner = Owner::start(json!([{"text":"plain note reply"}])).await;
    let listed = session(owner.home.path(), &["list"]).await;
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        format!(
            "ID\tSTATE\tNAME\tDIRECTORY\nreceiver\tonline\t-\t{}\n",
            owner.home.path().display()
        )
    );
    let sent = session(owner.home.path(), &["send", "receiver", "plain note"]).await;
    let request_id = queued_uuid(&sent).to_string();
    let waited = session(owner.home.path(), &["wait", &request_id]).await;
    assert!(!waited.status.success());
    assert!(waited.stdout.is_empty());
    assert!(String::from_utf8_lossy(&waited.stderr).contains("notes do not request a reply"));
    tokio::time::timeout(Duration::from_secs(20), async {
        let store = owner.store();
        let path = owner.home.path().join(".bruh/sessions/receiver.jsonl");
        loop {
            if store.load(&path).unwrap().items.iter().any(|item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == "plain note reply")) {
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("plain note was not consumed by its independent owner");
    owner.stop().await;
}

#[tokio::test]
async fn human_cli_request_waits_print_exact_final_text_directly_and_after_reconnect() {
    let owner = Owner::start(json!([
        {"text":"plain final answer\nsecond line"},
        {"text":"direct plain answer"}
    ]))
    .await;
    let sent = session(
        owner.home.path(),
        &["send", "receiver", "plain request", "--request"],
    )
    .await;
    let request_id = queued_uuid(&sent).to_string();
    for _ in 0..2 {
        let waited = session(owner.home.path(), &["wait", &request_id]).await;
        assert!(
            waited.status.success(),
            "{}",
            String::from_utf8_lossy(&waited.stderr)
        );
        assert_eq!(
            std::str::from_utf8(&waited.stdout).unwrap(),
            "plain final answer\nsecond line\n"
        );
    }
    let direct = session(
        owner.home.path(),
        &["send", "receiver", "direct plain request", "--wait"],
    )
    .await;
    assert!(
        direct.status.success(),
        "{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(
        std::str::from_utf8(&direct.stdout).unwrap(),
        "direct plain answer\n"
    );
    let receipt = queued_stderr(&direct);
    assert_ne!(receipt["request_id"], request_id);
    owner.stop().await;
}

#[tokio::test]
async fn human_cli_failed_waits_print_committed_partial_text_and_correlated_failed_status() {
    let owner = Owner::start(json!([
        {"text":"human committed partial", "calls":[{"id":"work", "name":"sleep", "args":"{\"ms\":1}"}]},
        {"error":"recipient failure"}
    ])).await;
    let direct = session(
        owner.home.path(),
        &["send", "receiver", "fail this plain request", "--wait"],
    )
    .await;
    assert!(!direct.status.success());
    let receipt = queued_stderr(&direct);
    let request_id = receipt["request_id"].as_str().unwrap();
    assert!(String::from_utf8_lossy(&direct.stdout).contains("human committed partial"));
    let status = format!("request {request_id} ended Failed");
    assert!(String::from_utf8_lossy(&direct.stderr).contains(&status));
    let reconnected = session(owner.home.path(), &["wait", request_id]).await;
    assert!(!reconnected.status.success());
    assert_eq!(reconnected.stdout, direct.stdout);
    assert!(String::from_utf8_lossy(&reconnected.stderr).contains(&status));
    let typed = session(owner.home.path(), &["wait", request_id, "--json"]).await;
    assert!(!typed.status.success());
    let outcome: Value = serde_json::from_slice(&typed.stdout).unwrap();
    assert_eq!(outcome["receipt"], receipt);
    assert_eq!(outcome["status"], "failed");
    assert_eq!(
        std::str::from_utf8(&direct.stdout).unwrap(),
        format!("{}\n", outcome["text"].as_str().unwrap())
    );
    let loaded = owner
        .store()
        .load(&owner.home.path().join(".bruh/sessions/receiver.jsonl"))
        .unwrap();
    assert!(loaded.items.iter().any(|item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == "human committed partial")));
    owner.stop().await;
}

#[tokio::test]
async fn live_plain_sessionless_root_cannot_be_discovered_or_receive_external_input() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    async fn prompt(reader: &mut BufReader<tokio::process::ChildStderr>) {
        tokio::time::timeout(Duration::from_secs(20), async {
            let mut seen = Vec::new();
            loop {
                seen.push(reader.read_u8().await.unwrap());
                if seen.ends_with(b"\x1b[36m>\x1b[0m ") {
                    break;
                }
            }
        })
        .await
        .expect("plain root did not reach its idle prompt");
    }

    fn has_journal(directory: &Path) -> bool {
        std::fs::read_dir(directory).unwrap().any(|entry| {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                has_journal(&entry.path())
            } else {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "jsonl")
            }
        })
    }

    let home = tempfile::Builder::new()
        .prefix("bm-unsaved-")
        .tempdir()
        .unwrap();
    let fixture = home.path().join("provider.json");
    std::fs::write(
        &fixture,
        json!({"steps":[
            {"calls":[held_call("sessionless-ready", "sessionless")]},
            {"text":"sessionless root finished"},
            {"text":"UNEXPECTED sessionless external delivery"}
        ]})
        .to_string(),
    )
    .unwrap();
    let mut child = cli(home.path())
        .args([
            "--plain",
            "--no-session",
            "--provider",
            "mock/default",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
        ])
        .env(bruh_core::mock::SCRIPT_ENV, &fixture)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut progress = BufReader::new(child.stderr.take().unwrap());
    prompt(&mut progress).await;
    assert_eq!(
        json_output(&session(home.path(), &["list", "--json"]).await),
        json!([])
    );
    assert!(!has_journal(home.path()));
    input.write_all(b"sessionless readiness\n").await.unwrap();
    input.flush().await.unwrap();
    marker(&home.path().join("sessionless.entered")).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "sessionless root did not stay alive at its real tool gate"
    );
    let listed = session(home.path(), &["list", "--json"]).await;
    assert_eq!(json_output(&listed), json!([]));
    let attempted = session(
        home.path(),
        &[
            "send",
            "root",
            "must-not-reach-sessionless-root",
            "--request",
        ],
    )
    .await;
    assert!(!attempted.status.success());
    assert!(attempted.stdout.is_empty());
    assert!(String::from_utf8_lossy(&attempted.stderr).contains("unknown session `root`"));
    assert!(!has_journal(home.path()));
    std::fs::write(home.path().join("sessionless.release"), "release").unwrap();
    let mut transcript = String::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let mut line = String::new();
            assert_ne!(
                output.read_line(&mut line).await.unwrap(),
                0,
                "sessionless root exited before finishing its readiness turn"
            );
            transcript.push_str(&line);
            if line.contains("sessionless root finished") {
                break;
            }
        }
    })
    .await
    .expect("sessionless readiness turn did not finish");
    prompt(&mut progress).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "sessionless root did not remain live and idle"
    );
    assert_eq!(
        json_output(&session(home.path(), &["list", "--json"]).await),
        json!([])
    );
    drop(input);
    let status = tokio::time::timeout(Duration::from_secs(20), async {
        let (read, status) = tokio::join!(output.read_to_string(&mut transcript), child.wait());
        read.unwrap();
        status.unwrap()
    })
    .await
    .expect("sessionless root did not exit after idle stdin EOF");
    assert!(status.success());
    assert!(!transcript.contains("must-not-reach-sessionless-root"));
    assert!(!transcript.contains("UNEXPECTED sessionless external delivery"));
    assert!(!has_journal(home.path()));
}

#[tokio::test]
async fn sqlite_catalog_directory_aliases_join_one_live_root_without_changing_its_identity() {
    use std::os::unix::fs::symlink;

    let home = tempfile::Builder::new()
        .prefix("bm-alias-")
        .tempdir()
        .unwrap();
    std::fs::create_dir(home.path().join(".bruh")).unwrap();
    let journals = home.path().join("journal-storage");
    std::fs::create_dir(&journals).unwrap();
    let alias = home.path().join(".bruh/sessions");
    symlink(&journals, &alias).unwrap();
    let owner = Owner::start_in(
        home,
        json!([
            {"text":"id answer"},
            {"text":"name answer"},
            {"text":"alias path answer"}
        ]),
    )
    .await;
    let canonical = journals.canonicalize().unwrap().join("receiver.jsonl");
    let alias_path = alias.join("receiver.jsonl");
    let directory = bruh_web::session_messaging::Directory::new(&alias).unwrap();
    let captured = directory
        .owners()
        .unwrap()
        .into_iter()
        .find(|owner| owner.id == "receiver")
        .unwrap()
        .identity;
    assert_eq!(captured.session.as_ref(), Some(&canonical));
    let store = owner.store();
    let metadata = store.metadata(&canonical).unwrap();
    store
        .rename(&canonical, metadata.revision, Some("alias-root"))
        .unwrap();
    store.reconcile().unwrap();
    let raw = store.list(&SessionQuery::default()).unwrap().sessions;
    assert!(
        raw.iter().any(|entry| entry.path == canonical),
        "writer's canonical row is required"
    );
    assert!(
        raw.iter().any(|entry| entry.path == alias_path),
        "real sqlite reconciliation must retain the alias scan row"
    );
    let listed = session(owner.home.path(), &["list", "--json"]).await;
    let entries = json_output(&listed);
    let entries = entries.as_array().unwrap();
    assert_eq!(
        entries.len(),
        1,
        "one journal was displayed more than once: {entries:?}"
    );
    assert_eq!(entries[0]["online"], true);
    assert_eq!(entries[0]["name"], "alias-root");
    assert_eq!(entries[0]["path"], canonical.display().to_string());
    let alias_target = alias_path.display().to_string();
    for (target, expected) in [
        ("receiver", "id answer"),
        ("alias-root", "name answer"),
        (alias_target.as_str(), "alias path answer"),
    ] {
        let output = session(
            owner.home.path(),
            &[
                "send",
                target,
                "reply from the same root",
                "--wait",
                "--json",
            ],
        )
        .await;
        let outcome = json_output(&output);
        assert_eq!(outcome["text"], expected);
        assert_eq!(
            outcome["receipt"]["recipient"],
            serde_json::to_value(&captured).unwrap()
        );
    }
    assert_eq!(directory.owners().unwrap()[0].identity, captured);
    owner.stop().await;
}

#[tokio::test]
async fn finite_prompt_runs_are_never_advertised_even_during_post_turn_naming() {
    let home = tempfile::Builder::new().prefix("bm-").tempdir().unwrap();
    let script = home.path().join("provider.json");
    std::fs::write(
        &script,
        json!({
            "steps": [{"calls":[held_call("finite-turn", "turn")]}, {"text":"finite final"}],
            "auto_names": [{"name":"Finite title", "gate":{
                "entered":home.path().join("naming.entered"),
                "release":home.path().join("naming.release")
            }}]
        })
        .to_string(),
    )
    .unwrap();
    let journal = home.path().join(".bruh/sessions/finite.jsonl");
    let mut child = cli(home.path())
        .args([
            "--plain",
            "--provider",
            "mock/default",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--session",
        ])
        .arg(&journal)
        .args(["-p", "Complete this finite task"])
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    marker(&home.path().join("turn.entered")).await;
    assert!(child.try_wait().unwrap().is_none());
    assert!(
        !std::fs::read_to_string(&journal)
            .unwrap()
            .contains("finite final")
    );
    let listed = session(home.path(), &["list", "--json"]).await;
    let entries = json_output(&listed);
    let entry = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "finite")
        .unwrap();
    assert_eq!(
        entry["online"], false,
        "held main turn advertised an endpoint"
    );
    std::fs::write(home.path().join("turn.release"), "release").unwrap();
    marker(&home.path().join("naming.entered")).await;
    assert!(child.try_wait().unwrap().is_none());
    assert!(
        std::fs::read_to_string(&journal)
            .unwrap()
            .contains("finite final")
    );
    let listed = session(home.path(), &["list", "--json"]).await;
    let entries = json_output(&listed);
    let entry = entries
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "finite")
        .unwrap();
    assert_eq!(
        entry["online"], false,
        "held post-turn naming advertised an endpoint"
    );
    std::fs::write(home.path().join("naming.release"), "release").unwrap();
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    assert_eq!(
        store.metadata(&journal).unwrap().name.as_deref(),
        Some("Finite title")
    );
}

#[tokio::test]
async fn persistent_plain_roots_outside_the_session_directory_skip_messaging_silently() {
    let home = tempfile::Builder::new().prefix("bm-").tempdir().unwrap();
    let script = home.path().join("provider.json");
    std::fs::write(&script, json!({"steps":[]}).to_string()).unwrap();
    let journal = home.path().join("outside.jsonl");
    let mut child = cli(home.path())
        .args([
            "--plain",
            "--provider",
            "mock/default",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "--session",
        ])
        .arg(&journal)
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !journal.exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "plain root exited during startup"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("plain root did not install its journal");
    let listed = session(home.path(), &["list", "--json"]).await;
    assert!(
        json_output(&listed)
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["online"] == false)
    );
    drop(child.stdin.take());
    let output = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!String::from_utf8_lossy(&output.stderr).contains("session messaging unavailable"));
}

#[tokio::test]
async fn resource_help_and_catalog_do_not_boot_providers_or_parse_config() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".bruh")).unwrap();
    std::fs::write(
        home.path().join(".bruh/config.yaml"),
        "providers: [invalid yaml",
    )
    .unwrap();
    let help = session(home.path(), &["--help"]).await;
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("bruh session wait"));
    assert!(!home.path().join(".bruh/sessions").exists());
    let list = session(home.path(), &["list", "--json"]).await;
    assert_eq!(json_output(&list), json!([]));
}

#[tokio::test]
async fn queued_requests_can_be_waited_on_later_without_reopening_the_writer() {
    let owner = Owner::start(json!([
        { "text":"commentary, not the answer", "calls":[{"id":"work", "name":"sleep", "args":"{\"ms\":100}"}] },
        { "text":"correlated final answer" }
    ])).await;
    let send = session(
        owner.home.path(),
        &["send", "receiver", "answer this", "--request", "--json"],
    )
    .await;
    let receipt = json_output(&send);
    assert_eq!(receipt["kind"], "request");
    let request_id = receipt["request_id"].as_str().unwrap();
    let waited = session(owner.home.path(), &["wait", request_id, "--json"]).await;
    let outcome = json_output(&waited);
    assert_eq!(outcome["receipt"]["request_id"], request_id);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["text"], "correlated final answer");
    let again = session(owner.home.path(), &["wait", request_id, "--json"]).await;
    assert_eq!(json_output(&again), outcome);
    let progress = String::from_utf8_lossy(&again.stderr);
    assert!(
        progress.is_empty() || progress == format!("waiting {request_id}\n"),
        "{progress}"
    );
    let store = owner.store();
    let path = owner.home.path().join(".bruh/sessions/receiver.jsonl");
    assert!(
        store.open(&path).is_err(),
        "messaging opened another writer"
    );
    let loaded = store.load(&path).unwrap();
    assert!(!loaded.items.iter().any(|item| matches!(
        item,
        Item::Message {
            role: Role::User,
            origin: None,
            ..
        }
    )));
    assert!(loaded.items.iter().any(|item| matches!(item, Item::Message { role: Role::User, origin: Some(MessageOrigin::Agent), text, .. } if text.contains("answer this"))));
    let sends = loaded.items.iter().filter(|item| matches!(item, Item::Message { role: Role::User, text, .. } if text.contains("answer this"))).count();
    assert_eq!(sends, 1);
    owner.stop().await;
}

#[tokio::test]
async fn failed_requests_print_the_correlated_outcome_and_fail_direct_and_reconnected_waits() {
    let owner = Owner::start(json!([
        {"text":"committed partial reply", "calls":[{"id":"work", "name":"sleep", "args":"{\"ms\":1}"}]},
        {"error":"scripted recipient failure"}
    ]))
    .await;
    let direct = session(
        owner.home.path(),
        &["send", "receiver", "fail this request", "--wait", "--json"],
    )
    .await;
    assert!(!direct.status.success());
    let outcome: Value = serde_json::from_slice(&direct.stdout).unwrap();
    let stderr = String::from_utf8_lossy(&direct.stderr);
    let receipt: Value = serde_json::from_str(
        stderr
            .lines()
            .find_map(|line| line.strip_prefix("queued "))
            .expect("queued receipt before failed outcome"),
    )
    .unwrap();
    let request_id = receipt["request_id"].as_str().unwrap();
    assert!(!request_id.is_empty());
    assert_eq!(outcome["receipt"], receipt);
    assert_eq!(outcome["status"], "failed");
    assert!(
        outcome["text"]
            .as_str()
            .unwrap()
            .contains("committed partial reply")
    );
    let reconnected = session(owner.home.path(), &["wait", request_id, "--json"]).await;
    assert!(!reconnected.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&reconnected.stdout).unwrap(),
        outcome
    );
    let loaded = owner
        .store()
        .load(&owner.home.path().join(".bruh/sessions/receiver.jsonl"))
        .unwrap();
    assert!(loaded.items.iter().any(|item| matches!(
        item,
        Item::Message { role: Role::Assistant, text, .. } if text == "committed partial reply"
    )));
    owner.stop().await;
}

#[tokio::test]
async fn jsonl_catalog_lists_live_and_offline_journals_and_routes_requests_without_sqlite() {
    let home = tempfile::Builder::new()
        .prefix("bm-jsonl-")
        .tempdir()
        .unwrap();
    let owner = Owner::start_with_storage(
        home,
        json!([{"text":"JSONL correlated final answer"}]),
        "jsonl",
    )
    .await;
    let store = bruh_session_store::JsonlStore::new(&owner.home.path().join(".bruh")).unwrap();
    let live = owner.home.path().join(".bruh/sessions/receiver.jsonl");
    let offline = owner.home.path().join(".bruh/sessions/offline.jsonl");
    drop(
        store
            .create(&offline, &store.metadata(&live).unwrap().meta)
            .unwrap(),
    );
    let offline_before = std::fs::read(&offline).unwrap();
    let listed = session(owner.home.path(), &["list", "--storage", "jsonl", "--json"]).await;
    let entries = json_output(&listed);
    let entries = entries.as_array().unwrap();
    assert_eq!(entries.len(), 2);
    for (id, path, online) in [("receiver", &live, true), ("offline", &offline, false)] {
        let entry = entries.iter().find(|entry| entry["id"] == id).unwrap();
        assert_eq!(
            entry["path"],
            path.canonicalize().unwrap().display().to_string()
        );
        assert_eq!(entry["online"], online);
    }
    let sent = session(
        owner.home.path(),
        &[
            "send",
            "receiver",
            "answer through JSONL",
            "--storage",
            "jsonl",
            "--wait",
            "--json",
        ],
    )
    .await;
    let outcome = json_output(&sent);
    assert_eq!(outcome["status"], "completed");
    assert_eq!(outcome["text"], "JSONL correlated final answer");
    assert_eq!(
        outcome["receipt"]["recipient"]["session"],
        live.display().to_string()
    );
    let loaded = store.load(&live).unwrap();
    assert_eq!(
        loaded
            .items
            .iter()
            .filter(|item| matches!(
                item,
                Item::Message { role: Role::User, origin: Some(MessageOrigin::Agent), text, .. }
                    if text.contains("answer through JSONL")
            ))
            .count(),
        1
    );
    assert!(!loaded.items.iter().any(|item| matches!(
        item,
        Item::Message {
            role: Role::User,
            origin: None,
            ..
        }
    )));
    assert_eq!(std::fs::read(&offline).unwrap(), offline_before);
    assert!(!owner.home.path().join(".bruh/state.sqlite").exists());
    owner.stop().await;
}

#[tokio::test]
async fn default_send_is_a_note_and_cannot_be_awaited_as_a_request() {
    let owner = Owner::start(json!([{ "text":"optional note reaction" }])).await;
    let send = session(owner.home.path(), &["send", "receiver", ":quit", "--json"]).await;
    let receipt = json_output(&send);
    assert_eq!(receipt["kind"], "note");
    let wait = session(
        owner.home.path(),
        &["wait", receipt["request_id"].as_str().unwrap(), "--json"],
    )
    .await;
    assert!(!wait.status.success());
    assert!(String::from_utf8_lossy(&wait.stderr).contains("notes do not request a reply"));
    tokio::time::timeout(Duration::from_secs(5), async {
        let store = owner.store();
        let path = owner.home.path().join(".bruh/sessions/receiver.jsonl");
        loop {
            let loaded = store.load(&path).unwrap();
            if loaded.items.iter().any(|item| matches!(item, Item::Message { role: Role::Assistant, text, .. } if text == "optional note reaction")) {
                assert!(loaded.items.iter().any(|item| matches!(item, Item::Message { role: Role::User, origin: Some(MessageOrigin::Agent), text, .. } if text.ends_with(":quit"))));
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await.expect("literal note did not reach the model as agent input");
    owner.stop().await;
}

#[tokio::test]
async fn waiter_timeout_detaches_and_later_wait_receives_the_same_request() {
    let owner = Owner::start(json!([
        {"calls":[held_call("timeout-gate", "timeout")]},
        {"text":"completed after waiter detached"}
    ]))
    .await;
    let timed = session(
        owner.home.path(),
        &[
            "send",
            "receiver",
            "take a moment",
            "--wait",
            "--timeout-ms",
            "1",
            "--json",
        ],
    )
    .await;
    assert!(!timed.status.success());
    assert!(timed.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&timed.stderr);
    assert!(stderr.contains("wait timed out"), "{stderr}");
    let receipt: Value = serde_json::from_str(
        stderr
            .lines()
            .find_map(|line| line.strip_prefix("queued "))
            .expect("queued receipt before timeout"),
    )
    .unwrap();
    marker(&owner.home.path().join("timeout.entered")).await;
    std::fs::write(owner.home.path().join("timeout.release"), "release").unwrap();
    let outcome = session(
        owner.home.path(),
        &["wait", receipt["request_id"].as_str().unwrap(), "--json"],
    )
    .await;
    assert_eq!(
        json_output(&outcome)["text"],
        "completed after waiter detached"
    );
    owner.stop().await;
}

#[tokio::test]
async fn ctrl_c_detaches_only_the_waiter() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut owner = Owner::start(json!([
        {"calls":[{"id":"gate", "name":"bash", "args":json!({
            "command":"printf ready > recipient.ready; while [ ! -f recipient.release ]; do sleep 0.02; done"
        }).to_string()}]},
        {"text":"recipient survived Ctrl-C"}
    ])).await;
    let send = session(
        owner.home.path(),
        &[
            "send",
            "receiver",
            "finish independently",
            "--request",
            "--json",
        ],
    )
    .await;
    let receipt = json_output(&send);
    let request_id = receipt["request_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !owner.home.path().join("recipient.ready").exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recipient did not enter its explicit gate");
    let mut waiter = cli(owner.home.path())
        .args(["session", "wait", request_id, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut progress = BufReader::new(waiter.stderr.take().unwrap()).lines();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = progress
                .next_line()
                .await
                .unwrap()
                .expect("waiter exited before becoming ready");
            if line == format!("waiting {request_id}") {
                break;
            }
        }
    })
    .await
    .expect("waiter did not enter its signal-ready wait");
    assert!(waiter.try_wait().unwrap().is_none());
    assert_eq!(
        unsafe { libc::kill(waiter.id().unwrap() as i32, libc::SIGINT) },
        0
    );
    let interrupted = tokio::time::timeout(Duration::from_secs(20), waiter.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(interrupted.status.code(), Some(130));
    assert!(interrupted.stdout.is_empty());
    assert!(owner.child.try_wait().unwrap().is_none());
    std::fs::write(owner.home.path().join("recipient.release"), "release").unwrap();
    let completed = session(owner.home.path(), &["wait", request_id, "--json"]).await;
    assert_eq!(json_output(&completed)["text"], "recipient survived Ctrl-C");
    owner.stop().await;
}

#[tokio::test]
async fn refuses_ambiguous_names_and_offline_sessions_without_starting_them() {
    let owner = Owner::start(json!([{ "text":"not needed" }])).await;
    let store = owner.store();
    let live = owner.home.path().join(".bruh/sessions/receiver.jsonl");
    let metadata = store.metadata(&live).unwrap();
    store
        .rename(&live, metadata.revision, Some("duplicate"))
        .unwrap();
    let offline = owner.home.path().join(".bruh/sessions/offline.jsonl");
    drop(store.create(&offline, &metadata.meta).unwrap());
    let metadata = store.metadata(&offline).unwrap();
    store
        .rename(&offline, metadata.revision, Some("duplicate"))
        .unwrap();
    let ambiguous = session(
        owner.home.path(),
        &["send", "duplicate", "message", "--json"],
    )
    .await;
    assert!(!ambiguous.status.success());
    assert!(String::from_utf8_lossy(&ambiguous.stderr).contains("ambiguous"));
    let offline = session(owner.home.path(), &["send", "offline", "message", "--json"]).await;
    assert!(!offline.status.success());
    assert!(String::from_utf8_lossy(&offline.stderr).contains("offline"));
    assert_eq!(
        store.list(&SessionQuery::default()).unwrap().sessions.len(),
        2
    );
    owner.stop().await;
}
