//! Exercise the real frontend and storage adapter, with an offline provider.
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use bruh_core::session::Meta;
use bruh_core::session_store::{SessionQuery, SessionStore};
use bruh_session_store::LocalStore;

#[path = "harness/tool_mode.rs"]
mod tool_mode;

fn run(home: &Path, args: &[&str], input: &str) -> Output {
    run_script(home, args, input, r#"{"window":200000,"steps":[]}"#)
}

fn run_script(home: &Path, args: &[&str], input: &str, script_json: &str) -> Output {
    let mut child = spawn_script(home, args, script_json);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn spawn_script(home: &Path, args: &[&str], script_json: &str) -> Child {
    let script = home.join("script.json");
    std::fs::write(&script, script_json).unwrap();
    tool_mode::pin_standard_tools(home);
    Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--storage",
            "sqlite-jsonl",
        ])
        .args(args)
        .env("HOME", home)
        .env_remove("BRUH_FIREFOX_PROFILE")
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}
fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}
#[test]
fn finite_frontends_drain_agent_replies_before_exiting() {
    for (args, input) in [
        (vec!["--no-session", "-p", "delegate"], ""),
        (vec!["--no-session", "--prompt-stdin"], "delegate\n"),
        (vec!["--no-session"], "delegate\n"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut child = spawn_script(
            home.path(),
            &args,
            r#"{"steps":[
            {"calls":[{"id":"create","name":"script","args":"{\"source\":\"agents.spawn({name:'helper',task:'report'});\"}"}]},
            {"text":"root parked"},
            {"text":"root resumed"},
            {"agent":"helper","calls":[{"id":"wait","name":"bash","args":"{\"command\":\"for _ in $(seq 500); do [ -e root-parked ] && exit 0; sleep 0.02; done; exit 1\"}"}]},
            {"agent":"helper","text":"unique child final"}
        ]}"#,
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let mut text = String::new();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            // Release the child only after the root's initial turn ends.
            if line.contains("root parked") {
                std::fs::write(home.path().join("root-parked"), "").unwrap();
            }
            text.push_str(&line);
            text.push('\n');
        }
        let _ = success(&child.wait_with_output().unwrap());
        assert_eq!(
            text.matches("[reply from helper to #1]").count(),
            1,
            "{text}"
        );
        assert_eq!(text.matches("unique child final").count(), 1, "{text}");
        assert!(!text.contains("> [reply"), "not a human message: {text}");
        assert!(
            text.find("root parked").unwrap() < text.find("[reply from helper to #1]").unwrap()
        );
        assert!(
            text.find("[reply from helper to #1]").unwrap() < text.find("root resumed").unwrap()
        );
        assert!(!text.contains("Background task notification"), "{text}");
    }
}

/// Seen live: one of several reviewers replies, the root says nothing (an
/// empty `end_turn`), and the one-shot run died with exit 1 and abandoned the
/// others. A reply needs no answer, so the run keeps draining.
///
/// Each reviewer waits for the prior step's output or committed usage, so the
/// two never reach the root in one step. Silence emits no synthetic notice.
#[test]
fn a_silent_answer_to_a_reply_keeps_a_one_shot_draining() {
    let home = tempfile::tempdir().unwrap();
    // Bounded, so a regression fails the order assertions instead of hanging.
    let wait = |condition: &str| {
        serde_json::json!({"id":"wait", "name":"bash", "args": serde_json::json!({
            "command": format!("for _ in $(seq 500); do {condition} && exit 0; sleep 0.02; done")
        }).to_string()})
        .to_string()
    };
    let script = format!(
        r#"{{"steps":[
        {{"calls":[
            {{"id":"fast","name":"script","args":"{{\"source\":\"agents.spawn({{name:'fast',task:'review'}}); agents.spawn({{name:'slow',task:'review'}});\"}}"}}
        ]}},
        {{"text":"both reviewers are running"}},
        {{"usage":{{"input":58906,"output":2}}}},
        {{"text":"root synthesis"}},
        {{"agent":"fast","calls":[{fast}]}},
        {{"agent":"fast","text":"fast verdict"}},
        {{"agent":"slow","calls":[{slow}]}},
        {{"agent":"slow","text":"slow verdict"}}
    ]}}"#,
        fast = wait("[ -e fast-may-reply ]"),
        slow = wait("grep -q '\"input\":58906' root.jsonl"),
    );
    // `review` alone would be the review command.
    let mut child = spawn_script(
        home.path(),
        &["--session", "root.jsonl", "-p", "start", "reviewers"],
        &script,
    );
    drop(child.stdin.take());
    let mut text = String::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let release = if line.contains("both reviewers are running") {
            Some("fast-may-reply")
        } else {
            None
        };
        if let Some(flag) = release {
            std::fs::write(home.path().join(flag), "").unwrap();
        }
        text.push_str(&line);
        text.push('\n');
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let fast = reply_at(&text, "fast").expect(&text);
    let slow = reply_at(&text, "slow").expect(&text);
    assert!(fast < slow, "{text}");
    assert!(slow < text.find("root synthesis").expect(&text), "{text}");
    assert!(!text.contains("no reply;"), "{text}");
    let loaded = bruh_session_store::load(&home.path().join("root.jsonl")).unwrap();
    assert!(
        loaded
            .usage
            .iter()
            .any(|usage| usage.input == 58_906 && usage.output == 2)
    );
}

/// An empty completion to an owed human prompt retries and fails visibly when
/// every attempt stays empty, while recovering when a retry answers.
#[test]
fn a_silent_answer_to_the_prompt_retries_and_fails_visibly_when_exhausted() {
    let home = tempfile::tempdir().unwrap();
    let recovered = run_script(
        home.path(),
        &["--no-session", "-p", "question"],
        "",
        r#"{"steps":[{"usage":{"input":100,"output":2}},{"text":"recovered answer"}]}"#,
    );
    assert!(success(&recovered).contains("recovered answer"));

    let exhausted = run_script(
        home.path(),
        &["--no-session", "-p", "question"],
        "",
        r#"{"steps":[
            {"usage":{"input":100,"output":2}},
            {"usage":{"input":100,"output":2}},
            {"usage":{"input":100,"output":2}}
        ]}"#,
    );
    assert!(!exhausted.status.success(), "{exhausted:?}");
    let stderr = String::from_utf8_lossy(&exhausted.stderr);
    assert!(
        stderr.contains("model returned an empty response after 2 retries"),
        "{stderr}"
    );
    assert!(stderr.contains("without usable output"), "{stderr}");
}

#[test]
fn one_shot_can_collect_background_work_before_its_final_answer() {
    let home = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let output = run_script(
        home.path(),
        &["--no-session", "-p", "work"],
        "",
        r#"{"steps":[
        {"calls":[{"id":"sleep","name":"sleep","args":"{\"ms\":1500,\"background\":true}"}]},
        {"calls":[{"id":"collect","name":"tasks","args":"{\"action\":\"collect\"}","future_id_from":"sleep"}]},
        {"text":"background work finished"}
    ]}"#,
    );
    let stdout = success(&output);
    assert!(stdout.contains("background work finished"), "{stdout}");
    assert!(started.elapsed() >= std::time::Duration::from_millis(1500));
}

fn current_session(path: &Path) {
    let store = LocalStore::new(&path.parent().unwrap().join("catalog")).unwrap();
    let mut session = store
        .create(
            path,
            &Meta {
                provider: bruh_core::provider::ProviderId::default_instance("mock"),
                model: "mock-1".into(),
                cwd: "/project".into(),
            },
        )
        .unwrap();
    session
        .append(&bruh_core::Item::user("preserve this history"))
        .unwrap();
    session
        .append(&bruh_core::Item::assistant("preserve this reply"))
        .unwrap();
}

#[test]
fn plain_name_commands_only_change_metadata_and_survive_restart() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".bruh/sessions/existing.jsonl");
    current_session(&path);
    let before = std::fs::read(&path).unwrap();
    let output = run(
        home.path(),
        &["--resume", path.to_str().unwrap()],
        ":name cache investigation\n:q\n",
    );
    let text = success(&output);
    assert!(
        text.contains("session named: cache investigation"),
        "{text}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("cache investigation")
    );
    let text = success(&run(
        home.path(),
        &["--resume", path.to_str().unwrap()],
        ":name -\n:q\n",
    ));
    assert!(text.contains("session name cleared"), "{text}");
    assert_eq!(store.metadata(&path).unwrap().name, None);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(store.metadata(&path).unwrap().revision, 2);
}

#[test]
fn plain_bare_name_command_saves_the_models_name_without_touching_the_journal_history() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(".bruh/sessions/existing.jsonl");
    current_session(&path);
    let text = success(&run_script(
        home.path(),
        &["--resume", path.to_str().unwrap()],
        ":name\n:q\n",
        r#"{"window":200000,"steps":[{"text":"{\"name\": \"Preserved history\"}"}]}"#,
    ));
    assert!(text.contains("session named: Preserved history"), "{text}");
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    assert_eq!(
        store.metadata(&path).unwrap().name.as_deref(),
        Some("Preserved history")
    );
    let items = store.load(&path).unwrap().items;
    assert_eq!(
        items.len(),
        2,
        "the naming reply entered history: {items:?}"
    );
}

#[test]
fn sessionless_name_command_does_not_create_a_database_or_call_the_model() {
    let home = tempfile::tempdir().unwrap();
    let text = success(&run(home.path(), &["--no-session"], ":name test\n:q\n"));
    assert!(text.contains("no session to name"), "{text}");
    assert!(!home.path().join(".bruh/state.sqlite").exists());
    assert!(
        !text.contains("mock script"),
        "name was submitted to the model: {text}"
    );
}

#[test]
fn explicit_session_creation_cannot_truncate_existing_history() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("existing.jsonl");
    current_session(&path);
    let before = std::fs::read(&path).unwrap();
    let output = run(home.path(), &["--session", path.to_str().unwrap()], ":q\n");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("never overwritten"));
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn ordinary_startup_registers_one_journal_in_the_global_catalog() {
    let home = tempfile::tempdir().unwrap();
    success(&run(home.path(), &[], ":name new session\n:q\n"));
    let store = LocalStore::new(&home.path().join(".bruh")).unwrap();
    let page = store.list(&SessionQuery::default()).unwrap();
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].name.as_deref(), Some("new session"));
    assert_eq!(
        page.sessions[0].path.parent().unwrap(),
        home.path().join(".bruh/sessions")
    );
    assert!(store.load(&page.sessions[0].path).unwrap().items.is_empty());
    assert!(!home.path().join(".bruh/metadata").exists());
}

#[test]
fn an_unused_browser_does_not_run_profile_maintenance_in_a_plain_sessionless_run() {
    for namespace_conflict in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".bruh");
        std::fs::create_dir_all(root.join("firefox")).unwrap();
        std::fs::write(root.join("firefox/cookies.sqlite"), b"original cookies").unwrap();
        if namespace_conflict {
            std::fs::write(root.join("browser"), b"namespace conflict").unwrap();
        }
        let output = run(dir.path(), &["--no-session"], ":quit\n");
        success(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("browser state"), "{stderr}");
        assert_eq!(
            std::fs::read(root.join("firefox/cookies.sqlite")).unwrap(),
            b"original cookies"
        );
        if namespace_conflict {
            assert_eq!(
                std::fs::read(root.join("browser")).unwrap(),
                b"namespace conflict"
            );
        } else {
            assert!(!root.join("browser").exists());
        }
        assert!(!root.join("state.sqlite").exists());
    }
}

/// Where `text` shows a reply from `name` answering one numbered request:
/// concurrent spawns are numbered in whichever order they reached the table.
fn reply_at(text: &str, name: &str) -> Option<usize> {
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let header = line.trim_end();
        if let Some(id) = header
            .strip_prefix(&format!("[reply from {name} to #"))
            .and_then(|rest| rest.strip_suffix(']'))
            && !id.is_empty()
            && id.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(at);
        }
        at += line.len();
    }
    None
}
