//! A one-shot prompt reaches the model as text, whatever it starts with: a
//! dash-led Markdown bullet, a command word after `-p`, or multiline stdin.
//! Words without `-p` never reach a model.
use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

const ANSWER_SCRIPT: &str = r#"{"steps": [{"text": "answer-token"}]}"#;

async fn run_one_shot(home: &Path, prompt: &[&str], input: Option<&[u8]>, mock: &str) -> Output {
    let script = home.join("provider.json");
    std::fs::write(&script, mock).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-context-files",
            "--no-browser",
            "--no-desktop",
            "--no-skills",
            "-p",
        ])
        .args(prompt)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, script)
        .current_dir(home)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(25), async {
        if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            for chunk in input.chunks(4096) {
                stdin.write_all(chunk).await.unwrap();
            }
        }
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("one-shot pipe or process did not finish")
}

async fn one_shot(home: &Path, prompt: &[&str], input: Option<&[u8]>) -> String {
    let output = run_one_shot(home, prompt, input, ANSWER_SCRIPT).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("answer-token"));
    journal(home)
}

fn journal(home: &Path) -> String {
    // The journal records what the model was asked.
    let sessions = home.join(".bruh").join("sessions");
    let mut journals = std::fs::read_dir(&sessions)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"));
    std::fs::read_to_string(journals.next().expect("a session journal")).unwrap()
}

#[tokio::test]
async fn a_print_flag_first_skips_the_early_command_dispatch() {
    let home = tempfile::tempdir().unwrap();
    let script = home.path().join("provider.json");
    std::fs::write(
        &script,
        serde_json::json!({"steps": [{"text": "answer-token"}]}).to_string(),
    )
    .unwrap();
    // No option may come first: `--` must be argv[1]. The saved selection
    // chooses the mock provider instead.
    let bruh = home.path().join(".bruh");
    std::fs::create_dir_all(&bruh).unwrap();
    std::fs::write(
        bruh.join("config.yaml"),
        "selection:\n  provider:\n    type: mock\n    name: default\n  model: mock\n",
    )
    .unwrap();
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args(["-p", "--", "sandbox", "--help"])
        // Without options, nothing else turns off the desktop probe.
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("SWAYSOCK")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .current_dir(home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let output = tokio::time::timeout(Duration::from_secs(25), child.wait_with_output())
        .await
        .expect("one-shot run did not exit")
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("answer-token"));
    let journal = std::fs::read_dir(bruh.join("sessions"))
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .expect("a session journal");
    assert!(journal.contains("\"sandbox --help\""), "{journal}");
}

#[tokio::test]
async fn an_unknown_command_is_refused_before_any_session_or_model() {
    let home = tempfile::tempdir().unwrap();
    let output = run_unknown(home.path(), &["doctor"]).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unknown command `doctor`"), "{stderr}");
    assert!(stderr.contains("bruh -p"), "{stderr}");
    assert!(!home.path().join(".bruh/sessions").exists());
}

/// `bruh <args>` with no `-p`, against a mock that would answer if asked.
async fn run_unknown(home: &Path, args: &[&str]) -> Output {
    let script = home.join("provider.json");
    std::fs::write(&script, ANSWER_SCRIPT).unwrap();
    tokio::process::Command::new(env!("CARGO_BIN_EXE_bruh"))
        .args([
            "--provider",
            "mock/default",
            "--plain",
            "--no-browser",
            "--no-desktop",
        ])
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env(bruh_core::mock::SCRIPT_ENV, &script)
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_dash_led_prompt_reaches_the_model() {
    let home = tempfile::tempdir().unwrap();
    let journal = one_shot(home.path(), &["- You are given a list\n- of things"], None).await;
    assert!(journal.contains("- You are given a list"), "{journal}");
}

#[tokio::test]
async fn a_command_word_after_double_dash_reaches_the_model_and_runs_nothing() {
    let home = tempfile::tempdir().unwrap();
    let journal = one_shot(
        home.path(),
        &["--", "providers", "mock/default", "logout"],
        None,
    )
    .await;
    assert!(
        journal.contains("providers mock/default logout"),
        "{journal}"
    );
}

#[tokio::test]
async fn stdin_is_one_prompt_with_its_line_endings_and_whitespace() {
    let home = tempfile::tempdir().unwrap();
    let input = "- One prompt: café\r\n\r\n  with indentation and trailing spaces  \n\n";
    let journal = one_shot(home.path(), &["--prompt-stdin"], Some(input.as_bytes())).await;
    assert!(
        journal.contains(&serde_json::to_string(input).unwrap()),
        "{journal}"
    );
}

#[tokio::test]
async fn stdin_is_read_across_multiple_pipe_buffers_until_eof() {
    let home = tempfile::tempdir().unwrap();
    let input = format!(
        "{}tail beyond the pipe buffer\n",
        "A line  \ncafé\n".repeat(5000)
    );
    assert!(input.len() > 64 * 1024);
    let journal = one_shot(home.path(), &["--prompt-stdin"], Some(input.as_bytes())).await;
    assert!(journal.contains(&serde_json::to_string(&input).unwrap()));
}

#[tokio::test]
async fn nonempty_whitespace_only_stdin_is_still_one_prompt() {
    let home = tempfile::tempdir().unwrap();
    let input = " \t \r\n\n";
    let journal = one_shot(home.path(), &["--prompt-stdin"], Some(input.as_bytes())).await;
    assert!(
        journal.contains(&format!(
            "\"role\":\"user\",\"text\":{}",
            serde_json::to_string(input).unwrap()
        )),
        "{journal}"
    );
}

#[tokio::test]
async fn stdin_one_shot_runs_the_goal_check_after_its_answer() {
    let home = tempfile::tempdir().unwrap();
    let mock = serde_json::json!({"steps": [
        {"text": "initial answer"},
        {"text": "goal-mode answer"},
        {"text": r#"{"status":"achieved","reason":"fixture verified the result","next_step":""}"#},
    ]});
    let input = "Complete the check.\n";
    let output = run_one_shot(
        home.path(),
        &["--prompt-stdin", "--goal"],
        Some(input.as_bytes()),
        &mock.to_string(),
    )
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let journal = journal(home.path());
    assert!(
        journal.contains(&serde_json::to_string(input).unwrap()),
        "{journal}"
    );
    let answer = journal
        .find("initial answer")
        .expect("first answer is journaled");
    let check = journal
        .find("\"purpose\":\"goal_check\"")
        .expect("goal check is journaled");
    assert!(
        answer < check && journal.contains("\"status\":\"achieved\""),
        "{journal}"
    );
}

#[tokio::test]
async fn missing_or_non_utf8_stdin_fails_before_opening_a_session() {
    for (input, message) in [
        (&b""[..], "--prompt-stdin input is empty"),
        (&b"\xff"[..], "read --prompt-stdin as UTF-8"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let output =
            run_one_shot(home.path(), &["--prompt-stdin"], Some(input), ANSWER_SCRIPT).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success() && stderr.contains(message),
            "{stderr}"
        );
        assert!(!home.path().join(".bruh/sessions").exists());
    }
}
