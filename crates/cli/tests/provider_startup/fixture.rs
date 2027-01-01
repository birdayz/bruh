//! Two instances of the real Anthropic provider, each pointed at its own
//! loopback Messages server. Each server is a distinct account leaf that
//! records the requests it actually received.
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use bruh_core::{
    Item,
    provider::ProviderId,
    session::Loaded,
    session_store::{SessionQuery, SessionStore},
};
use serde_json::{Value, json};
use tokio::process::Command;

pub const TIMEOUT: Duration = Duration::from_secs(30);
pub const FIRST: &str = "account1";
pub const SECOND: &str = "account2";
pub const DEFAULT_MODEL: &str = "default-model";
pub const SAVED_MODEL: &str = "saved-model";
pub const OVERRIDE_MODEL: &str = "override-model";

pub fn id(name: &str) -> ProviderId {
    ProviderId::new("anthropic", name)
}

pub fn selector(name: &str) -> String {
    id(name).to_string()
}

pub fn marker(name: &str) -> String {
    format!("reply from {name}")
}

pub struct Fixture {
    home: tempfile::TempDir,
    path: OsString,
    origins: [String; 2],
}

impl Fixture {
    pub async fn new(selection: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let mut paths = vec![bin.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let origins = [FIRST, SECOND].map(|name| {
            let account = home.path().join(name);
            std::fs::create_dir(&account).unwrap();
            serve(home.path().to_path_buf(), account, marker(name))
        });
        // This only disables opportunistic automatic naming. No root, child,
        // or reviewer in these tests selects the separately registered mock.
        std::fs::write(home.path().join("unused-mock.json"), "{\"steps\":[]}").unwrap();
        let fixture = Self {
            home,
            path: std::env::join_paths(paths).unwrap(),
            origins,
        };
        fixture.configure(selection, true);
        fixture
    }

    pub fn home(&self) -> &Path {
        self.home.path()
    }

    pub fn account(&self, name: &str) -> PathBuf {
        self.home().join(name)
    }

    pub fn configure(&self, selection: &str, include_second: bool) {
        self.configure_selection(selection, SAVED_MODEL, None, include_second);
    }

    pub fn configure_selection(
        &self,
        selection: &str,
        model: &str,
        effort: Option<&str>,
        include_second: bool,
    ) {
        let instance =
            |origin: &str| json!({"api_key":"fixture-key","base_url":origin,"model":DEFAULT_MODEL});
        let mut instances = json!({FIRST: instance(&self.origins[0])});
        if include_second {
            instances[SECOND] = instance(&self.origins[1]);
        }
        let config = json!({
            "version":1,
            "selection":{"provider":id(selection),"model":model,"effort":effort},
            "providers":{
                "codex":{},"claude-code-sdk":{},"kimi-code":{},"openai-compat":{},"google-ai-ultra":{},"gemini":{},
                "anthropic":instances
            }
        });
        std::fs::create_dir_all(self.home().join(".bruh")).unwrap();
        std::fs::write(self.home().join(".bruh/config.yaml"), config.to_string()).unwrap();
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bruh"));
        command
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env("PATH", &self.path)
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("ANTHROPIC_BASE_URL")
            .env(
                bruh_core::mock::SCRIPT_ENV,
                self.home().join("unused-mock.json"),
            )
            .env_remove("BRUH_FIREFOX_PROFILE")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("GITHUB_STEP_SUMMARY")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "--no-context-files",
                "--no-skills",
                "--no-browser",
                "--no-desktop",
                "--storage",
                "jsonl",
            ])
            .current_dir(self.home())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    pub async fn run(&self, command: &mut Command) -> Output {
        let child = command.spawn().unwrap();
        tokio::time::timeout(TIMEOUT, child.wait_with_output())
            .await
            .expect("frontend timed out")
            .unwrap()
    }

    pub async fn terminal(&self, journal: &Path, extra: &[&str]) -> Output {
        self.run(
            self.command()
                .args(["--plain", "--session"])
                .arg(journal)
                .args(extra)
                .args(["-p", "identify the selected account"]),
        )
        .await
    }

    pub fn requests(&self, name: &str) -> Vec<Value> {
        std::fs::read_to_string(self.account(name).join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn clear_requests(&self) {
        for name in [FIRST, SECOND] {
            let _ = std::fs::remove_file(self.account(name).join("requests.jsonl"));
        }
    }

    pub fn assert_recipient(&self, name: &str, model: &str) -> Value {
        let requests = self.requests(name);
        assert_eq!(requests.len(), 1, "{name}: {requests:?}");
        let other = if name == FIRST { SECOND } else { FIRST };
        assert!(
            self.requests(other).is_empty(),
            "inference leaked to {other}"
        );
        assert_eq!(requests[0]["model"], model);
        requests.into_iter().next().unwrap()
    }

    pub fn sole_session(&self) -> Loaded {
        let store = bruh_session_store::JsonlStore::new(&self.home().join(".bruh")).unwrap();
        let page = store.list(&SessionQuery::default()).unwrap();
        assert_eq!(page.sessions.len(), 1, "{:?}", page.sessions);
        store.load(&page.sessions[0].path).unwrap()
    }
}

/// A loopback Messages API for one account: the catalog, and a fixed reply
/// naming the account. Each message request is recorded in `requests.jsonl`.
/// A review fixture's deterministic result is written when the reviewer
/// actually receives inference, not when planning or cataloguing models.
fn serve(home: PathBuf, account: PathBuf, reply: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let effort = json!({"low":{"supported":true},"high":{"supported":true}});
    let models = [DEFAULT_MODEL, SAVED_MODEL, OVERRIDE_MODEL].map(|id| {
        json!({
            "id": id, "max_input_tokens": 200_000, "max_tokens": 8_192,
            "capabilities": {"effort": effort},
        })
    });
    let catalog = json!({ "data": models }).to_string();
    let stream = [
        json!({"type":"message_start","message":{
            "type":"message","role":"assistant","id":"msg_fixture","model":SAVED_MODEL,
            "content":[],"usage":{"input_tokens":7,"output_tokens":1}
        }}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":reply}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect::<String>();
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let Ok(connection) = connection else { return };
            let mut reader = BufReader::new(connection);
            let mut start = String::new();
            if reader.read_line(&mut start).is_err() {
                continue;
            }
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let (kind, response) = if start.starts_with("GET /v1/models") {
                ("application/json", catalog.clone())
            } else if start.starts_with("POST /v1/messages") {
                let mut log = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(account.join("requests.jsonl"))
                    .unwrap();
                log.write_all(&body).unwrap();
                log.write_all(b"\n").unwrap();
                let result = home.join("review-result.json");
                if result.exists()
                    && let Ok(runs) = std::fs::read_dir(home.join(".bruh/review/runs"))
                {
                    for run in runs.flatten() {
                        let results = run.path().join("results");
                        if results.is_dir() {
                            std::fs::copy(&result, results.join("core.json")).unwrap();
                        }
                    }
                }
                ("text/event-stream", stream.clone())
            } else {
                ("application/json", "{}".to_string())
            };
            let status = if kind == "application/json" && response == "{}" {
                "404 Not Found"
            } else {
                "200 OK"
            };
            let _ = write!(
                reader.into_inner(),
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
        }
    });
    origin
}

pub fn success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

pub fn assert_saved(loaded: &Loaded, name: &str, model: &str) {
    assert_eq!(loaded.meta.provider, id(name));
    assert_eq!(loaded.meta.model, model);
    assert!(
        loaded.items.iter().any(|item| matches!(item,
        Item::Message { text, .. } if text == &marker(name))),
        "{:?}",
        loaded.items
    );
}
