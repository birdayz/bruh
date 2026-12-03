//! Cookie restoration against a real Firefox, using synthetic auth on loopback.
//! Run with `cargo test -p bruh-browser --test session_restore -- --ignored`.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Server {
    address: std::net::SocketAddr,
    first_verification: Arc<Mutex<Option<(bool, bool)>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let first_verification = Arc::new(Mutex::new(None));
        let verification = first_verification.clone();
        let task = tokio::spawn(async move {
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let verification = verification.clone();
                        requests.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                                let mut request = Vec::new();
                                let mut buffer = [0; 2048];
                                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    let count = socket.read(&mut buffer).await?;
                                    if count == 0 || request.len() + count > 16 * 1024 {
                                        return Ok::<_, std::io::Error>(());
                                    }
                                    request.extend_from_slice(&buffer[..count]);
                                }
                                let request = String::from_utf8_lossy(&request);
                                let target = request.lines().next().unwrap().split_whitespace().nth(1).unwrap();
                                let seed = target == "/seed";
                                let cookie = request.lines().find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("cookie").then_some(value)
                                }).unwrap_or("");
                                let has = |wanted| cookie.split(';').any(|part| part.trim() == wanted);
                                let seen = (has("fixture_login=fresh-login"), has("fixture_session=restored-session"));
                                if target == "/verify" {
                                    verification.lock().unwrap().get_or_insert(seen);
                                }
                                let title = if seen == (true, true) { "restoration passed" } else { "restoration incomplete" };
                                let body = format!("<!doctype html><title>{title}</title><body>fixture</body>");
                                let set_cookie = if seed {
                                    "Set-Cookie: fixture_login=fresh-login; Path=/; Max-Age=3600; HttpOnly; SameSite=Lax\r\n"
                                } else {
                                    ""
                                };
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\n{set_cookie}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                socket.write_all(response.as_bytes()).await
                            }).await;
                        });
                    }
                    finished = requests.join_next(), if !requests.is_empty() => {
                        finished.unwrap().unwrap();
                    }
                }
            }
        });
        Self {
            address,
            first_verification,
            task,
        }
    }
}

// A failed or cancelled screenshot launch must not leave its content processes.
struct SeedBrowser(tokio::process::Child);

impl Drop for SeedBrowser {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.id().and_then(|pid| i32::try_from(pid).ok())
            && pid > 1
        {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

async fn seed_persistent_cookie(binary: &Path, source: &Path, screenshot: &Path, server: &Server) {
    std::fs::create_dir(source).unwrap();
    std::fs::write(
        source.join("user.js"),
        "user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
         user_pref(\"browser.aboutwelcome.enabled\", false);\n\
         user_pref(\"browser.startup.homepage_override.mstone\", \"ignore\");\n",
    )
    .unwrap();
    let mut command = tokio::process::Command::new(binary);
    command
        .args(["--headless", "--no-remote", "--new-instance", "--profile"])
        .arg(source)
        .arg("--screenshot")
        .arg(screenshot)
        .arg(format!("http://{}/seed", server.address))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut browser = SeedBrowser(command.spawn().unwrap());
    let status = tokio::time::timeout(Duration::from_secs(45), browser.0.wait())
        .await
        .expect("fixture Firefox did not exit")
        .unwrap();
    assert!(status.success(), "fixture Firefox exited with {status}");
    assert!(source.join("cookies.sqlite").is_file());
}

async fn call(browser: &Browser, args: Value) -> Done {
    match tokio::time::timeout(
        Duration::from_secs(60),
        browser.run(args, &ToolCtx { cwd: ".".into() }),
    )
    .await
    .expect("browser call timed out")
    {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{}", done.text);
            done
        }
        ToolOut::Deferred(_) => panic!("browser action unexpectedly deferred"),
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; uses only synthetic cookies and a loopback server"]
async fn recovery_does_not_replace_a_newer_persistent_login() {
    let binary = std::env::var_os("BRUH_FIREFOX")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("firefox"));
    let server = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    seed_persistent_cookie(&binary, &source, &dir.path().join("seed.png"), &server).await;

    // The recovery snapshot can lag behind cookies.sqlite after reauthentication.
    // Use actual Firefox-generated persistent storage, not a guessed DB schema.
    let cookie = |name, value| {
        json!({
            "host": "127.0.0.1", "name": name, "value": value, "path": "/",
            "secure": false, "httponly": true, "sameSite": 1,
            "originAttributes": {"userContextId": 0, "privateBrowsingId": 0}
        })
    };
    let session = json!({"cookies": [
        cookie("fixture_login", "expired-login"),
        cookie("fixture_session", "restored-session")
    ]});
    let mut recovery = b"mozLz40\0".to_vec();
    recovery.extend(lz4_flex::compress_prepend_size(
        &serde_json::to_vec(&session).unwrap(),
    ));
    std::fs::write(source.join("sessionstore.jsonlz4"), &recovery).unwrap();
    let persistent = std::fs::read(source.join("cookies.sqlite")).unwrap();
    let base = dir.path().join("base");
    bruh_browser::profiles::copy_into(&source, &base).unwrap();
    let browser = Browser::named(binary)
        .unwrap()
        .with_profile(base)
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({
            "action": "navigate", "url": format!("http://{}/verify", server.address),
            "screenshot": false
        }),
    )
    .await;
    assert_eq!(
        *server.first_verification.lock().unwrap(),
        Some((true, true)),
        "the first navigation must carry the newer persistent login and the noncolliding saved session cookie"
    );
    let result = call(
        &browser,
        json!({"action": "eval", "script": "document.cookie"}),
    )
    .await;
    assert!(
        result.text.starts_with("result: \n"),
        "HttpOnly fixture cookies must remain unreadable: {}",
        result.text
    );
    call(&browser, json!({"action": "close"})).await;
    assert_eq!(
        std::fs::read(source.join("cookies.sqlite")).unwrap(),
        persistent
    );
    assert_eq!(
        std::fs::read(source.join("sessionstore.jsonlz4")).unwrap(),
        recovery
    );
}
