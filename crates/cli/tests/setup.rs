//! First-run provider setup (docs/specs/setup.md) in the shipped terminals: from
//! an empty home to the first answer, against a server on this machine.

#![cfg(unix)]

mod harness;

use std::io::{BufRead as _, Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use harness::{Pty, key};

const WAIT: Duration = Duration::from_secs(60);
const GOOD: &str = "sk-good-sentinel";
const BAD: &str = "sk-bad-sentinel";
const MODEL: &str = "deepseek-flash";

/// Lists one model to whoever has the good key, or to anyone when `open`, and
/// answers every chat with one sentence.
fn server(open: bool) -> String {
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
            let (status, kind, answer) = if !open && !head.contains(GOOD) {
                let refusal = r#"{"error":{"message":"this key was revoked"}}"#;
                ("401 Unauthorized", "application/json", refusal.to_string())
            } else if head.starts_with("GET") {
                let list = format!(r#"{{"object":"list","data":[{{"id":"{MODEL}"}}]}}"#);
                ("200 OK", "application/json", list)
            } else {
                let delta = r#"{"choices":[{"delta":{"content":"Hello from the fixture."},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":5}}"#;
                let stream = format!("data: {delta}\n\ndata: [DONE]\n\n");
                ("200 OK", "text/event-stream", stream)
            };
            let _ = reader.into_inner().write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .as_bytes(),
            );
        }
    });
    address
}

fn start(home: &Path, env: &[(&str, &str)], args: &[&str]) -> Pty {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bruh"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", home)
        .env("TERM", "xterm-256color")
        .env("LANG", "C.UTF-8")
        // Nobody's local server is found.
        .env("OPENAI_BASE_URL", "http://127.0.0.1:1/v1")
        .envs(env.iter().copied())
        .args(args)
        .current_dir(home);
    Pty::spawn(cmd, 100, 32).unwrap()
}

fn shows(pty: &mut Pty, text: &str) {
    pty.until_volatile_within(WAIT, |vt| vt.screen().contains(text));
}

#[test]
fn a_new_user_enters_a_key_and_gets_an_answer_in_both_terminals() {
    let server = server(false);
    for args in [&[][..], &["--fullscreen"]] {
        let home = tempfile::tempdir().unwrap();
        let env = [("DEEPSEEK_BASE_URL", server.as_str())];
        let mut pty = start(home.path(), &env, args);
        shows(&mut pty, "Set up a provider");
        shows(&mut pty, "Coding subscription");
        for _ in 0..15 {
            if pty.vt.screen().contains("› DeepSeek") {
                break;
            }
            pty.send(key::DOWN);
            pty.pump_for(Duration::from_millis(50));
        }
        shows(&mut pty, "› DeepSeek");
        pty.send(key::ENTER);
        shows(&mut pty, "Stored in ~/.bruh/credentials.json");
        pty.send(&key::paste(BAD));
        pty.send(key::ENTER);
        shows(&mut pty, "✗ deepseek: API key refused (401 Unauthorized)");
        assert!(!home.path().join(".bruh/credentials.json").exists());
        pty.send(b"\x15");
        pty.send(&key::paste(GOOD));
        pty.send(key::ENTER);
        shows(&mut pty, "Ctrl-P changes the model");
        assert!(!pty.vt.screen().contains("Set up a provider"));
        pty.type_text("hi");
        pty.send(key::ENTER);
        shows(&mut pty, "Hello from the fixture.");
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
        let mut pty = start(home.path(), &env, args);
        shows(&mut pty, MODEL);
        assert!(!pty.written().contains("Set up a provider"));
        pty.send(key::CTRL_D);
        assert!(pty.wait_for_exit(WAIT).success());
    }
}

#[test]
fn one_enter_starts_on_a_local_server_and_setup_opens_again() {
    let server = server(true);
    let home = tempfile::tempdir().unwrap();
    let url = format!("{server}/v1");
    let env = [("OPENAI_BASE_URL", url.as_str())];
    let mut pty = start(home.path(), &env, &[]);
    shows(&mut pty, "running, 1 model");
    pty.send(key::ENTER);
    shows(&mut pty, "Ctrl-P changes the model");
    pty.type_text("hi");
    pty.send(key::ENTER);
    shows(&mut pty, "Hello from the fixture.");
    pty.type_text(":setup");
    pty.send(key::ENTER);
    shows(&mut pty, "Ready");
    pty.send(key::ESC);
    pty.until_volatile_within(WAIT, |vt| !vt.screen().contains("Ready"));
    pty.send(key::CTRL_D);
    assert!(pty.wait_for_exit(WAIT).success());
}

#[test]
fn leaving_setup_says_how_to_go_on_without_it() {
    let home = tempfile::tempdir().unwrap();
    let mut pty = start(home.path(), &[], &[]);
    shows(&mut pty, "Set up a provider");
    pty.send(key::ESC);
    assert_eq!(pty.wait_for_exit(WAIT).code(), Some(1));
    shows(&mut pty, "ANTHROPIC_API_KEY");
    assert!(!home.path().join(".bruh/credentials.json").exists());
}
