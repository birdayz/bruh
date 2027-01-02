//! First-run provider setup (docs/specs/setup.md) in the shipped terminals: from
//! an empty home to the first answer, against a server on this machine.

#![cfg(unix)]

mod harness;

use std::io::{BufRead as _, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use harness::{Pty, key};

const WAIT: Duration = Duration::from_secs(60);
const GOOD: &str = "sk-good-sentinel";
const BAD: &str = "sk-bad-sentinel";
const MODEL: &str = "deepseek-flash";

/// Lists one model to whoever has the good key, or to anyone when `open`, and
/// answers every chat with one sentence.
fn server(open: bool) -> String {
    gated_server(open, None)
}

fn gated_server(
    open: bool,
    mut first_chat: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(stream);
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let (status, kind, answer) = if (!open && !head.contains(GOOD))
                || (head.starts_with("POST") && head.contains(BAD))
            {
                let refusal = r#"{"error":{"message":"this key was revoked"}}"#;
                ("401 Unauthorized", "application/json", refusal.to_string())
            } else if head.starts_with("GET") {
                let list = format!(r#"{{"object":"list","data":[{{"id":"{MODEL}"}}]}}"#);
                ("200 OK", "application/json", list)
            } else {
                let delta = r#"{"choices":[{"delta":{"content":"Hello from the fixture."},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":5}}"#;
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let model = body["model"].as_str().unwrap();
                let origin = if open { "local" } else { "keyed" };
                let text = if body["messages"]
                    .to_string()
                    .contains("[automatic session title]")
                {
                    r#"{\"name\":null}"#.to_string()
                } else {
                    format!("Hello from {origin} {model}.")
                };
                let delta = delta.replace("Hello from the fixture.", &text);
                let stream = format!("data: {delta}\n\ndata: [DONE]\n\n");
                ("200 OK", "text/event-stream", stream)
            };
            let reply = move || {
                let _ = reader.into_inner().write_all(
                    format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    )
                    .as_bytes(),
                );
            };
            if head.starts_with("POST")
                && let Some((started, release)) = first_chat.take()
            {
                started.send(()).unwrap();
                // The provider list can still be checked during the chat.
                std::thread::spawn(move || {
                    release.recv_timeout(WAIT).unwrap();
                    reply();
                });
            } else {
                reply();
            }
        }
    });
    address
}

fn start(home: &Path, env: &[(&str, &str)], args: &[&str]) -> Pty {
    start_at(home, env, args, 80)
}

fn start_at(home: &Path, env: &[(&str, &str)], args: &[&str], width: u16) -> Pty {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bruh"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        .envs(env.iter().copied())
        .args(args)
        .current_dir(home);
    Pty::spawn(cmd, width, 24).unwrap()
}

fn shows(pty: &mut Pty, text: &str) {
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains(text));
}

#[test]
fn a_new_user_enters_a_key_and_gets_an_answer_in_both_terminals() {
    let server = server(false);
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let env = [("DEEPSEEK_BASE_URL", server.as_str())];
        let mut pty = start(home.path(), &env, &[renderer]);
        shows(&mut pty, "Set up a provider");
        shows(&mut pty, "Coding subscription");
        choose_deepseek(&mut pty);
        pty.send(&key::paste(BAD));
        pty.send(key::ENTER);
        shows(&mut pty, "✗ deepseek: API key refused (401 Unauthorized)");
        for (cols, rows) in [(60, 16), (80, 24)] {
            pty.resize_repainted(cols, rows);
            pty.until_volatile_within(WAIT, |vt| {
                let footer = vt.row(usize::from(rows - 2));
                footer.contains("Ctrl-S save anyway") && footer.ends_with("Esc back")
            });
        }
        assert!(!home.path().join(".bruh/credentials.json").exists());
        pty.send(b"\x15");
        pty.send(&key::paste(GOOD));
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-P: model");
        assert!(!pty.vt.screen().contains("Set up a provider"));
        pty.type_text("hi");
        pty.send(key::ENTER);
        shows(&mut pty, "Hello from keyed deepseek-flash.");
        let written = pty.written();
        assert!(!written.contains(GOOD) && !written.contains(BAD));
        pty.send(key::CTRL_D);
        assert!(pty.wait_for_exit(WAIT).success());

        let keys = home.path().join(".bruh/credentials.json");
        let mode = std::fs::metadata(&keys).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let config = std::fs::read_to_string(home.path().join(".bruh/config.yaml")).unwrap();
        assert!(config.contains("type: deepseek"), "{config}");
        // Nothing else has the key: no journal, no log.
        let grep = Command::new("grep")
            .args(["-rl", "sentinel"])
            .arg(home.path())
            .output()
            .unwrap();
        let found = String::from_utf8(grep.stdout).unwrap();
        assert_eq!(found.lines().collect::<Vec<_>>(), [keys.to_str().unwrap()]);

        // The next start asks nothing.
        let mut pty = start(home.path(), &env, &[renderer]);
        shows(&mut pty, MODEL);
        assert!(!pty.written().contains("Set up a provider"));
        pty.send(key::CTRL_D);
        assert!(pty.wait_for_exit(WAIT).success());
    }
}

fn choose_deepseek(pty: &mut Pty) {
    choose_key(pty, "› DeepSeek");
}

fn choose_key(pty: &mut Pty, target: &str) {
    let marked = |screen: &str| {
        screen
            .lines()
            .find(|line| line.contains('›'))
            .map(String::from)
    };
    for _ in 0..15 {
        let current = marked(&pty.vt.screen()).expect("marked provider");
        if current.contains(target) {
            pty.send(key::ENTER);
            shows(pty, "Stored in ~/.bruh/credentials.json");
            return;
        }
        pty.send(key::DOWN);
        pty.until_volatile_within(WAIT, |vt| {
            marked(&vt.screen()).is_some_and(|row| row != current)
        });
    }
    panic!("{target} missing: {}", pty.vt.screen());
}

fn ask(pty: &mut Pty, reply: &str) {
    pty.type_text("hi");
    pty.send(key::ENTER);
    shows(pty, reply);
}

fn finish(pty: &mut Pty) {
    pty.send(key::CTRL_D);
    assert!(pty.wait_for_exit(WAIT).success());
}

#[test]
fn one_enter_uses_a_local_server_then_setup_switches_the_live_conversation() {
    let url = format!("{}/v1", server(true));
    let keyed = server(false);
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let env = [
            ("OPENAI_BASE_URL", url.as_str()),
            ("DEEPSEEK_BASE_URL", keyed.as_str()),
        ];
        let mut pty = start(home.path(), &env, &[renderer, "--setup"]);
        shows(&mut pty, "running, 1 model");
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-P: model");
        ask(&mut pty, "Hello from local deepseek-flash.");
        pty.type_text(":setup");
        pty.send(key::ENTER);
        shows(&mut pty, "Coding subscription");
        choose_deepseek(&mut pty);
        pty.send(&key::paste(GOOD));
        pty.send(key::ENTER);
        shows(&mut pty, "key in ~/.bruh/credentials.json");
        pty.settle();
        assert!(
            pty.vt
                .screen()
                .contains("key in ~/.bruh/credentials.json · Ctrl-P: model"),
            "{}",
            pty.vt.screen()
        );
        ask(&mut pty, "Hello from keyed deepseek-flash.");
        finish(&mut pty);
    }
}

#[test]
fn the_next_providers_retry_hint_survives_a_switch_during_or_after_a_reply() {
    let keyed = server(false);
    for (renderer, busy) in [
        ("--inline", false),
        ("--inline", true),
        ("--fullscreen", false),
        ("--fullscreen", true),
    ] {
        let (started, request) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let url = format!("{}/v1", gated_server(true, Some((started, wait))));
        let home = tempfile::tempdir().unwrap();
        let env = [
            ("OPENAI_BASE_URL", url.as_str()),
            ("DEEPSEEK_BASE_URL", keyed.as_str()),
        ];
        let mut pty = start(home.path(), &env, &[renderer, "--setup"]);
        shows(&mut pty, "running, 1 model");
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-P: model");
        pty.type_text("hi");
        pty.send(key::ENTER);
        // Keep draining the terminal until the server gets the request. On
        // macOS a redraw can fill the PTY and block submission of the prompt.
        pty.until_mid_frame_within(WAIT, |_| match request.try_recv() {
            Ok(()) => true,
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => panic!("chat server stopped"),
        });
        if !busy {
            release.send(()).unwrap();
            shows(&mut pty, "Hello from local deepseek-flash.");
            pty.settle();
        }
        pty.type_text(":setup");
        pty.send(key::ENTER);
        shows(&mut pty, "Coding subscription");
        choose_deepseek(&mut pty);
        pty.send(&key::paste(BAD));
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-S save anyway");
        pty.send(b"\x13");
        if busy {
            shows(&mut pty, "provider switch queued");
            release.send(()).unwrap();
            shows(&mut pty, "Hello from local deepseek-flash.");
        }
        shows(&mut pty, "key in ~/.bruh/credentials.json");
        ask(&mut pty, "Use :setup to check or change your provider.");
        finish(&mut pty);
    }
}

fn refused(pty: &mut Pty, hint: &str) {
    assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
    let output = pty.written();
    assert!(output.contains(hint), "{output}");
    assert!(!output.contains("Set up a provider"), "{output}");
}

#[test]
fn explicit_or_previously_configured_providers_never_open_setup_automatically() {
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let mut pty = start(
            home.path(),
            &[],
            &[renderer, "--provider", "deepseek/default"],
        );
        refused(&mut pty, "bruh --setup");
        let mut pty = start(home.path(), &[("GEMINI_API_KEY", GOOD)], &[renderer]);
        refused(&mut pty, "bruh --setup");
        assert!(pty.written().contains("anthropic: no API key"));
        assert!(!pty.written().contains(GOOD));
        let config = home.path().join(".bruh/config.yaml");
        let saved =
            "version: 1\nselection:\n  provider: {type: deepseek, name: default}\n  model: demo\n";
        std::fs::write(&config, saved).unwrap();
        let mut pty = start(home.path(), &[], &[renderer]);
        refused(&mut pty, "bruh --setup");
        assert!(pty.written().contains("deepseek: no API key"));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), saved);
        let mut pty = start(home.path(), &[], &[renderer, "--setup"]);
        shows(&mut pty, "Coding subscription");
        pty.send(key::ESC);
        assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
        assert_eq!(std::fs::read_to_string(&config).unwrap(), saved);
    }
}

#[test]
fn setup_can_replace_a_removed_default_before_the_first_conversation() {
    let home = tempfile::tempdir().unwrap();
    let config = home.path().join(".bruh/config.yaml");
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    let removed =
        "version: 1\nselection:\n  provider: {type: deepseek, name: removed}\n  model: demo\n";
    std::fs::write(&config, removed).unwrap();
    let mut pty = start(home.path(), &[], &["--fullscreen"]);
    refused(&mut pty, "bruh --setup");
    assert_eq!(std::fs::read_to_string(&config).unwrap(), removed);
    let url = format!("{}/v1", server(true));
    let mut pty = start(
        home.path(),
        &[("OPENAI_BASE_URL", &url)],
        &["--fullscreen", "--setup"],
    );
    shows(&mut pty, "running, 1 model");
    pty.send(key::ENTER);
    shows(&mut pty, "Ctrl-P: model");
    ask(&mut pty, "Hello from local deepseek-flash.");
    finish(&mut pty);
    assert!(
        std::fs::read_to_string(config)
            .unwrap()
            .contains("type: openai-compat")
    );
}

#[test]
fn deliberate_setup_waits_for_enter_even_with_a_ready_provider_and_writes_no_journal_on_esc() {
    let base = server(false);
    let env = [
        ("DEEPSEEK_BASE_URL", base.as_str()),
        ("DEEPSEEK_API_KEY", GOOD),
        // A ready account before DeepSeek must not steal the initial focus.
        ("GEMINI_API_KEY", GOOD),
    ];
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let args = [
            renderer,
            "--setup",
            "--provider",
            "deepseek/default",
            "--session",
            "chat.jsonl",
        ];
        let mut pty = start(home.path(), &env, &args);
        shows(&mut pty, "› DeepSeek");
        pty.send(key::ESC);
        assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
        assert!(!home.path().join("chat.jsonl").exists());
        assert!(!home.path().join(".bruh/config.yaml").exists());
        let mut pty = start(home.path(), &env, &args);
        shows(&mut pty, "› DeepSeek");
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-P: model");
        ask(&mut pty, "Hello from keyed deepseek-flash.");
        finish(&mut pty);
        assert!(home.path().join("chat.jsonl").exists());
        let config = std::fs::read_to_string(home.path().join(".bruh/config.yaml")).unwrap();
        assert!(config.contains("type: deepseek"), "{config}");
    }
}

fn cancel(pty: &mut Pty) {
    pty.send(key::ESC);
    assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
    shows(pty, "Run `bruh --setup` in a terminal to set up a provider");
    shows(pty, "--provider gemini/default");
}

#[test]
fn leaving_setup_says_how_to_go_on_without_it() {
    let home = tempfile::tempdir().unwrap();
    let mut pty = start(home.path(), &[], &["--inline"]);
    shows(&mut pty, "Set up a provider");
    cancel(&mut pty);
    assert!(!home.path().join(".bruh/credentials.json").exists());
}

#[test]
fn an_attached_terminal_can_cancel_then_repair_an_explicit_provider() {
    let home = tempfile::tempdir().unwrap();
    let base = server(false);
    let socket = home.path().join("d.sock");
    let socket = socket.to_str().unwrap();
    let mut daemon = start(
        home.path(),
        &[("DEEPSEEK_BASE_URL", &base)],
        &["daemon", "--socket", socket],
    );
    shows(&mut daemon, "The default provider is not ready");
    shows(&mut daemon, "bruh daemon:");
    let args = ["--inline", "--attach", "--socket", socket];
    let mut pty = start(home.path(), &[], &args);
    shows(&mut pty, "Coding subscription");
    pty.send(key::ESC);
    assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
    let hint = format!("bruh --setup --attach --socket {socket}");
    assert!(pty.written().contains(&hint));
    assert!(!home.path().join(".bruh/credentials.json").exists());
    let args = [&args[..], &["--provider", "deepseek/default"]].concat();
    let mut pty = start(home.path(), &[], &args);
    refused(&mut pty, &hint);
    let args = [args.as_slice(), &["--setup"]].concat();
    let mut pty = start(home.path(), &[], &args);
    shows(&mut pty, "platform.deepseek.com");
    pty.send(&key::paste(GOOD));
    pty.send(key::ENTER);
    shows(&mut pty, "DeepSeek · deepseek-flash");
    ask(&mut pty, "Hello from keyed deepseek-flash.");
    finish(&mut pty);
}

#[test]
fn attached_setup_cannot_accept_another_ready_account_for_a_missing_instance() {
    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join("d.sock");
    let socket = socket.to_str().unwrap();
    let url = format!("{}/v1", server(true));
    let mut daemon = start(
        home.path(),
        &[("OPENAI_BASE_URL", &url)],
        &["daemon", "--socket", socket],
    );
    shows(&mut daemon, "bruh daemon:");
    let args = [
        "--inline",
        "--attach",
        "--socket",
        socket,
        "--setup",
        "--provider",
        "deepseek/missing",
    ];
    let mut pty = start(home.path(), &[], &args);
    shows(&mut pty, "Unknown provider deepseek/missing");
    pty.send(key::ENTER);
    pty.settle();
    assert!(
        pty.vt
            .screen()
            .contains("Unknown provider deepseek/missing")
    );
    pty.send(key::ESC);
    assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
    assert!(!home.path().join(".bruh/config.yaml").exists());
}

#[test]
fn a_daemon_provider_can_be_repaired_with_an_explicit_attach_model() {
    let home = tempfile::tempdir().unwrap();
    let base = server(false);
    let socket = home.path().join("d.sock");
    let socket = socket.to_str().unwrap();
    let mut daemon = start(
        home.path(),
        &[("DEEPSEEK_BASE_URL", &base)],
        &[
            "daemon",
            "--socket",
            socket,
            "--provider",
            "deepseek/default",
        ],
    );
    shows(&mut daemon, "bruh daemon:");
    let mut pty = start(home.path(), &[], &["--fullscreen", "--socket", socket]);
    refused(&mut pty, "bruh --setup --attach");
    // Auto-attach: the server, not this shell, knows the provider URL.
    let mut pty = start(
        home.path(),
        &[],
        &[
            "--fullscreen",
            "--setup",
            "--socket",
            socket,
            "--provider",
            "deepseek/default",
            "--model",
            MODEL,
        ],
    );
    shows(&mut pty, "platform.deepseek.com");
    pty.send(&key::paste(GOOD));
    pty.send(key::ENTER);
    shows(&mut pty, "DeepSeek · deepseek-flash");
    ask(&mut pty, "Hello from keyed deepseek-flash.");
    finish(&mut pty);
}

#[test]
fn the_greeting_reflows_for_the_viewport_and_keeps_a_long_model_when_it_fits() {
    let base = server(false);
    for renderer in ["--inline", "--fullscreen"] {
        for (width, model) in [
            (60, MODEL),
            (120, "a-long-model-name-that-still-fits-on-a-wide-screen"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let mut pty = start_at(
                home.path(),
                &[("DEEPSEEK_BASE_URL", &base)],
                &[
                    renderer,
                    "--setup",
                    "--provider",
                    "deepseek/default",
                    "--model",
                    model,
                ],
                width,
            );
            shows(&mut pty, "Stored in ~/.bruh/credentials.json");
            pty.send(&key::paste(GOOD));
            pty.send(key::ENTER);
            shows(&mut pty, "Ctrl-P: model");
            let screen = pty.vt.screen();
            assert!(
                screen.contains(model) && screen.contains("~/.bruh/credentials.json"),
                "{screen}"
            );
            finish(&mut pty);
        }
    }
}

#[test]
fn choosing_the_builtin_provider_keeps_the_explicit_model() {
    let home = tempfile::tempdir().unwrap();
    let base = server(false);
    let mut pty = start(
        home.path(),
        &[("ANTHROPIC_BASE_URL", &base)],
        &["--inline", "--model", "chosen-model"],
    );
    shows(&mut pty, "Coding subscription");
    choose_key(&mut pty, "› Anthropic");
    pty.send(&key::paste(GOOD));
    pty.send(key::ENTER);
    shows(&mut pty, "Anthropic · chosen-model");
    finish(&mut pty);
}

#[test]
fn switching_away_from_an_explicit_provider_drops_its_model_and_effort() {
    let home = tempfile::tempdir().unwrap();
    let url = format!("{}/v1", server(true));
    let mut pty = start(
        home.path(),
        &[("OPENAI_BASE_URL", &url)],
        &[
            "--inline",
            "--setup",
            "--provider",
            "deepseek/default",
            "--model",
            "old-model",
            "--effort",
            "old-effort",
        ],
    );
    shows(&mut pty, "platform.deepseek.com");
    pty.send(key::ESC);
    shows(&mut pty, "running, 1 model");
    pty.send(b"\x1b[H");
    shows(&mut pty, "› OpenAI-compatible server");
    pty.send(key::ENTER);
    shows(&mut pty, "Ctrl-P: model");
    ask(&mut pty, "Hello from local deepseek-flash.");
    finish(&mut pty);
}

#[test]
fn a_broken_resume_leaves_the_journal_and_destination_alone_until_setup_runs_separately() {
    let home = tempfile::tempdir().unwrap();
    let base = server(false);
    let env = [("DEEPSEEK_BASE_URL", base.as_str())];
    let mut pty = start(
        home.path(),
        &env,
        &[
            "--inline",
            "--setup",
            "--provider",
            "deepseek/default",
            "--model",
            "chosen-model",
            "--session",
            "original.jsonl",
        ],
    );
    shows(&mut pty, "platform.deepseek.com");
    pty.send(&key::paste(GOOD));
    pty.send(key::ENTER);
    shows(&mut pty, "DeepSeek · chosen-model");
    ask(&mut pty, "Hello from keyed chosen-model.");
    finish(&mut pty);
    std::fs::remove_file(home.path().join(".bruh/credentials.json")).unwrap();
    let original = home.path().join("original.jsonl");
    let before = std::fs::read(&original).unwrap();
    let args = [
        "--inline",
        "--resume",
        "original.jsonl",
        "--session",
        "copy.jsonl",
    ];
    for (flags, hint) in [
        (&[][..], "bruh --setup"),
        (&["--setup"], "separately, then use --resume"),
    ] {
        let mut pty = start(home.path(), &env, &[flags, &args].concat());
        refused(&mut pty, hint);
        assert_eq!(std::fs::read(&original).unwrap(), before);
        assert!(!home.path().join("copy.jsonl").exists());
    }
    let mut pty = start(
        home.path(),
        &env,
        &["--inline", "--setup", "--provider", "deepseek/default"],
    );
    shows(&mut pty, "platform.deepseek.com");
    pty.send(&key::paste(GOOD));
    pty.send(key::ENTER);
    shows(&mut pty, "Ctrl-P: model");
    finish(&mut pty);
    let mut pty = start(home.path(), &env, &args);
    shows(&mut pty, "chosen-model");
    assert!(!pty.written().contains("Set up a provider"));
    assert!(home.path().join("copy.jsonl").exists());
    finish(&mut pty);
}

#[test]
fn changing_model_on_the_same_provider_keeps_the_first_chat_retry_hint() {
    // The list is public; only the chat checks the key.
    let base = server(true);
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let mut pty = start(
            home.path(),
            &[("DEEPSEEK_BASE_URL", &base)],
            &[
                renderer,
                "--setup",
                "--provider",
                "deepseek/default",
                "--model",
                "initial-model",
            ],
        );
        shows(&mut pty, "Stored in ~/.bruh/credentials.json");
        pty.send(&key::paste(BAD));
        pty.send(key::ENTER);
        shows(&mut pty, "DeepSeek · initial-model");
        pty.send(key::CTRL_P);
        shows(&mut pty, "Choose model");
        pty.send(key::ENTER);
        shows(&mut pty, MODEL);
        pty.send(key::ENTER);
        shows(&mut pty, "effort · deepseek/deepseek-flash");
        pty.send(key::ENTER);
        shows(&mut pty, "switched to deepseek/deepseek-flash");
        ask(&mut pty, "Use :setup to check or change your provider.");
        finish(&mut pty);
    }
}

#[test]
fn an_unchecked_key_refused_on_the_first_turn_points_back_to_setup() {
    let base = server(false);
    for renderer in ["--inline", "--fullscreen"] {
        let home = tempfile::tempdir().unwrap();
        let mut pty = start(home.path(), &[("DEEPSEEK_BASE_URL", &base)], &[renderer]);
        shows(&mut pty, "Coding subscription");
        choose_deepseek(&mut pty);
        pty.send(&key::paste(BAD));
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-S save anyway");
        pty.send(b"\x13");
        shows(&mut pty, "Ctrl-P: model");
        ask(&mut pty, "Use :setup to check or change your provider.");
        finish(&mut pty);
    }
}
