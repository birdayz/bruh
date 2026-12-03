//! End-to-end source refresh with synthetic authentication and loopback only.
//! Run with `cargo test -p bruh-browser --test linked_profile -- --ignored`.

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Server {
    address: std::net::SocketAddr,
    expected: Arc<AtomicU8>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // Aborting the accept loop drops its JoinSet, aborting request handlers
        // too. A test assertion must not leave either kind of task behind.
        self.task.abort();
    }
}

impl Server {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let expected = Arc::new(AtomicU8::new(b'A'));
        let generation = expected.clone();
        let task = tokio::spawn(async move {
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let generation = generation.clone();
                        requests.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                                let mut request = Vec::new();
                                let mut buffer = [0; 2048];
                                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    let count = socket.read(&mut buffer).await?;
                                    if count == 0 {
                                        return Ok::<_, std::io::Error>(());
                                    }
                                    request.extend_from_slice(&buffer[..count]);
                                    if request.len() > 16 * 1024 {
                                        return Ok(());
                                    }
                                }
                                let request = String::from_utf8_lossy(&request);
                                let target = request.lines().next().unwrap().split_whitespace().nth(1).unwrap();
                                if target.starts_with("/idb") || target.starts_with("/seed") || target.starts_with("/verify") {
                                    let body = idb_fixture_page(target, generation.load(Ordering::SeqCst));
                                    let response = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                    return socket.write_all(response.as_bytes()).await;
                                }
                                let cookie = request.lines().find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("cookie").then_some(value)
                                });
                                let seen = cookie.and_then(|header| {
                                    header.split(';').find_map(|cookie| {
                                        cookie.trim().strip_prefix("fixture_session=")
                                    })
                                });
                                let expected = generation.load(Ordering::SeqCst) as char;
                                let authenticated = seen.is_some_and(|seen| {
                                    seen == expected.to_string()
                                });
                                let status = if authenticated { "authenticated" } else { "signed-out" };
                                let seen = match seen {
                                    Some("A") => "A",
                                    Some("B") => "B",
                                    _ => "missing",
                                };
                                let body = format!("<!doctype html><title>{status}</title><body>{status}:{seen}</body>");
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            expected,
            task,
        }
    }
}

fn source_session(source: &Path, generation: &str, address: std::net::SocketAddr) {
    let session = json!({
        "cookies": [{
            "host": "127.0.0.1", "name": "fixture_session", "value": generation,
            "path": "/", "secure": false, "httponly": true, "sameSite": 1,
            "originAttributes": {"userContextId": 0, "privateBrowsingId": 0}
        }],
        "windows": [{"tabs": [{"entries": [{
            "url": format!("http://{address}/private-history-must-not-restore")
        }]}]}]
    });
    let mut bytes = b"mozLz40\0".to_vec();
    bytes.extend(lz4_flex::compress_prepend_size(
        &serde_json::to_vec(&session).unwrap(),
    ));
    std::fs::write(source.join("sessionstore.jsonlz4"), bytes).unwrap();
}

async fn call(browser: &Browser, args: Value) -> Done {
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        browser.run(args.clone(), &ToolCtx { cwd: ".".into() }),
    )
    .await
    .expect("browser action timed out");
    match result {
        ToolOut::Done(out) => {
            assert!(!out.is_error, "{args} failed: {}", out.text);
            out
        }
        ToolOut::Deferred(_) => panic!("browser action unexpectedly deferred"),
    }
}

async fn probe(browser: &Browser, script: &str) -> String {
    let out = call(browser, json!({"action": "eval", "script": script})).await;
    out.text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("result: "))
        .expect("eval response had no result")
        .to_string()
}

async fn navigate(browser: &Browser, server: &Server, step: &str, expected: &str) -> Done {
    let out = call(
        browser,
        json!({
            "action": "navigate", "url": format!("http://{}/?step={step}", server.address),
            "screenshot": false
        }),
    )
    .await;
    assert_eq!(probe(browser, "document.body.textContent").await, expected);
    assert_eq!(
        probe(browser, "document.cookie").await,
        "",
        "fixture cookie must remain HttpOnly"
    );
    out
}

#[tokio::test]
#[ignore = "needs a real Firefox; uses only synthetic profiles and a loopback server"]
async fn selected_source_refreshes_on_reopen_but_not_in_running_browser_or_after_unlink() {
    let server = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let base = dir.path().join("base");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("prefs.js"),
        "// synthetic linked-profile test\n",
    )
    .unwrap();
    source_session(&source, "A", server.address);
    bruh_browser::profiles::adopt_into(dir.path(), Some(source.to_str().unwrap()), &base).unwrap();
    let base_cookies = std::fs::read(base.join("bruh-session-cookies.json")).unwrap();
    let base_prefs = std::fs::read(base.join("prefs.js")).unwrap();
    let browser = Browser::detect()
        .expect("no Firefox found; set BRUH_FIREFOX")
        .with_profile(base.clone())
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));

    let first = navigate(&browser, &server, "initial", "authenticated:A").await;
    assert!(first.text.contains("fresh private snapshot"));
    source_session(&source, "B", server.address);
    let source_cookies = std::fs::read(source.join("sessionstore.jsonlz4")).unwrap();
    server.expected.store(b'B', Ordering::SeqCst);
    navigate(&browser, &server, "already-running", "signed-out:A").await;
    call(&browser, json!({"action": "close"})).await;

    // No explicit import or new Browser object: opening again follows the
    // selected source and restores B before the first HTTP request.
    navigate(&browser, &server, "reopened", "authenticated:B").await;
    let tabs = call(&browser, json!({"action": "tabs"})).await;
    assert!(!tabs.text.contains("private-history-must-not-restore"));
    assert_eq!(
        std::fs::read(base.join("bruh-session-cookies.json")).unwrap(),
        base_cookies
    );
    assert_eq!(std::fs::read(base.join("prefs.js")).unwrap(), base_prefs);
    assert_eq!(
        std::fs::read(source.join("sessionstore.jsonlz4")).unwrap(),
        source_cookies
    );
    assert_eq!(
        std::fs::read_dir(&source).unwrap().count(),
        2,
        "source was written to by a launched browser"
    );

    assert!(bruh_browser::profiles::unlink(&base).unwrap());
    navigate(&browser, &server, "unlinked-but-running", "authenticated:B").await;
    call(&browser, json!({"action": "close"})).await;
    navigate(&browser, &server, "unlinked-reopened", "signed-out:A").await;
    server.expected.store(b'A', Ordering::SeqCst);
    navigate(
        &browser,
        &server,
        "static-original-still-valid",
        "authenticated:A",
    )
    .await;
    call(&browser, json!({"action": "close"})).await;
    assert_eq!(
        std::fs::read(base.join("bruh-session-cookies.json")).unwrap(),
        base_cookies
    );
    assert_eq!(
        std::fs::read(source.join("sessionstore.jsonlz4")).unwrap(),
        source_cookies
    );
}

// Authentication intentionally lives only in IndexedDB. localStorage models
// an account chooser that remembers who signed in, not an active session.
fn idb_fixture_page(target: &str, expected: u8) -> String {
    if target.starts_with("/verify") {
        return if target == format!("/verify?session={}", expected as char) {
            "authenticated".into()
        } else {
            "signed-out".into()
        };
    }
    let action = if let Some(token) = target.strip_prefix("/seed?session=") {
        assert!(matches!(token, "A" | "B" | "missing"));
        format!(
            r#"localStorage.setItem('remembered_account', 'fixture@example.invalid');
            await new Promise((resolve, reject) => {{
                const tx = db.transaction('sessions', 'readwrite');
                const store = tx.objectStore('sessions');
                if ('{token}' === 'missing') store.delete('active');
                // Large structured-clone Blob exercises Firefox's external
                // IDB files, not merely an inline SQLite string value.
                else store.put(new Blob(['{token}', 'x'.repeat(256 * 1024)]), 'active');
                tx.oncomplete = resolve; tx.onerror = () => reject(tx.error);
            }});
            db.close(); window.close();"#
        )
    } else {
        r#"const token = await new Promise((resolve, reject) => {
            const tx = db.transaction('sessions', 'readonly');
            const request = tx.objectStore('sessions').get('active');
            request.onsuccess = () => resolve(request.result || 'missing');
            request.onerror = () => reject(request.error);
        });
        let session = token;
        if (token instanceof Blob) {
            const contents = await token.text();
            if (contents.length !== 256 * 1024 + 1 || contents.slice(1) !== 'x'.repeat(256 * 1024))
                throw new Error('external session Blob is incomplete');
            session = contents.slice(0, 1);
        }
        const status = await (await fetch('/verify?session=' + session)).text();
        document.body.textContent = status + ':' + session + ':' + localStorage.getItem('remembered_account');
        db.close();"#.into()
    };
    format!(
        r#"<!doctype html><title>IndexedDB auth fixture</title><body>loading</body><script>
        (async () => {{
            const db = await new Promise((resolve, reject) => {{
                const request = indexedDB.open('fixture-auth', 1);
                request.onupgradeneeded = () => request.result.createObjectStore('sessions');
                request.onsuccess = () => resolve(request.result);
                request.onerror = () => reject(request.error);
            }});
            {action}
        }})().catch(error => document.body.textContent = 'error:' + error);
        </script>"#
    )
}

fn has_external_idb_blob(directory: &Path) -> bool {
    std::fs::read_dir(directory).unwrap().any(|entry| {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            has_external_idb_blob(&path)
        } else {
            kind.is_file()
                && path.components().any(|part| {
                    part.as_os_str()
                        .to_str()
                        .is_some_and(|name| name.ends_with(".files"))
                })
                && entry.metadata().unwrap().len() > 0
        }
    })
}

async fn seed_indexeddb(source: &Path, server: &Server, token: &str) {
    std::fs::create_dir_all(source).unwrap();
    std::fs::write(
        source.join("user.js"),
        "user_pref(\"dom.allow_scripts_to_close_windows\", true);\n\
         user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
         user_pref(\"browser.startup.page\", 0);\n\
         user_pref(\"datareporting.policy.dataSubmissionEnabled\", false);\n",
    )
    .unwrap();
    // -no-remote and the explicit temporary profile guarantee this cannot
    // attach to, read, or mutate a user's Firefox session.
    let binary = std::env::var_os("BRUH_FIREFOX").unwrap_or_else(|| "firefox".into());
    let mut child = tokio::process::Command::new(binary)
        .args(["-headless", "-no-remote", "-new-instance", "-profile"])
        .arg(source)
        .arg(format!("http://{}/seed?session={token}", server.address))
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("could not start independent Firefox; set BRUH_FIREFOX");
    let status = tokio::time::timeout(Duration::from_secs(60), child.wait())
        .await
        .expect("synthetic source Firefox did not close after committing IndexedDB")
        .unwrap();
    assert!(
        status.success(),
        "synthetic source Firefox exited: {status}"
    );
    assert!(source.join("storage/default").is_dir());
    if token != "missing" {
        assert!(
            has_external_idb_blob(&source.join("storage/default")),
            "synthetic IndexedDB Blob was not persisted in an external .files directory"
        );
    }
}

async fn navigate_indexeddb(browser: &Browser, server: &Server, expected: &str) {
    call(browser, json!({"action": "navigate", "url": format!("http://{}/idb", server.address), "screenshot": false})).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let body = probe(browser, "document.body.textContent").await;
            if body != "loading" {
                assert_eq!(body, expected);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("IndexedDB authentication did not finish");
}

#[tokio::test]
#[ignore = "needs a real Firefox; seeds only synthetic profiles on loopback"]
async fn linked_indexeddb_session_refreshes_but_remembered_account_is_not_authentication() {
    let server = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    let base = dir.path().join("base");
    seed_indexeddb(&source, &server, "A").await;
    bruh_browser::profiles::adopt_into(dir.path(), Some(source.to_str().unwrap()), &base).unwrap();
    let browser = Browser::detect()
        .expect("no Firefox found; set BRUH_FIREFOX")
        .with_profile(base.clone())
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    navigate_indexeddb(&browser, &server, "authenticated:A:fixture@example.invalid").await;

    seed_indexeddb(&source, &server, "B").await;
    server.expected.store(b'B', Ordering::SeqCst);
    navigate_indexeddb(&browser, &server, "signed-out:A:fixture@example.invalid").await;
    call(&browser, json!({"action": "close"})).await;
    navigate_indexeddb(&browser, &server, "authenticated:B:fixture@example.invalid").await;
    call(&browser, json!({"action": "close"})).await;

    seed_indexeddb(&source, &server, "missing").await;
    navigate_indexeddb(
        &browser,
        &server,
        "signed-out:missing:fixture@example.invalid",
    )
    .await;
    call(&browser, json!({"action": "close"})).await;

    assert!(bruh_browser::profiles::unlink(&base).unwrap());
    navigate_indexeddb(&browser, &server, "signed-out:A:fixture@example.invalid").await;
    server.expected.store(b'A', Ordering::SeqCst);
    navigate_indexeddb(&browser, &server, "authenticated:A:fixture@example.invalid").await;
    call(&browser, json!({"action": "close"})).await;
}
