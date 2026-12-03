//! Local-only regression for asynchronous router guards and empty menu shells.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn call(browser: &Browser, args: Value) -> Done {
    let ToolOut::Done(result) = browser.run(args, &ToolCtx { cwd: ".".into() }).await else {
        panic!("unexpected deferred result")
    };
    assert!(!result.is_error, "{}", result.text);
    result
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback HTTP fixture only"]
async fn asynchronous_route_data_is_not_reported_as_a_ready_old_or_empty_page() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = vec![0; 8192];
                let size = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                let (kind, body) = if path.starts_with("/data") {
                    tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
                    ("application/json", "{}".to_string())
                } else if path == "/slow" {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    ("application/json", "{}".to_string())
                } else {
                    let initial = if path == "/old" {
                        "<h1>old error screen</h1>"
                    } else {
                        ""
                    };
                    let script = if path == "/poll" {
                        "fetch('/slow');".to_string()
                    } else {
                        "(async () => { await fetch('/data1'); await new Promise((resolve,reject) => { const xhr=new XMLHttpRequest(); xhr.open('GET','/data2'); xhr.onload=resolve; xhr.onerror=reject; xhr.send(); }); await fetch('/data3'); document.body.innerHTML='<button>actual menu arrived</button>'; document.title='actual menu'; })();".to_string()
                    };
                    (
                        "text/html",
                        format!(
                            "<!doctype html><title>intermediate</title><body>{initial}<script>{script}</script>"
                        ),
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("Firefox required")
        .with_profile(dir.path().join("profile"))
        .with_headless(true);
    for path in ["old", "empty"] {
        let result = call(&browser, json!({"action":"navigate", "url":format!("http://{address}/{path}"), "screenshot":false})).await;
        assert!(
            result.text.contains("readiness: ready; timed_out: false"),
            "{}",
            result.text
        );
        assert!(
            result.text.contains("actual menu arrived"),
            "captured a pending route guard: {}",
            result.text
        );
        assert!(
            result.text.contains("title: actual menu"),
            "{}",
            result.text
        );
    }
    // A long-poll must honor the caller's deadline, not hang or claim empty success.
    let start = std::time::Instant::now();
    let result = call(&browser, json!({"action":"navigate", "url":format!("http://{address}/poll"), "timeout_ms":1800, "screenshot":false})).await;
    assert!(
        result.text.contains("readiness: loading; timed_out: true"),
        "{}",
        result.text
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(6));
    // Replacing that document drops its outstanding work.
    let result = call(
        &browser,
        json!({"action":"navigate", "url":"about:blank", "screenshot":false}),
    )
    .await;
    assert!(
        result.text.contains("readiness: empty; timed_out: false"),
        "{}",
        result.text
    );
    // An explicit rendered condition may succeed even with a long-poll in flight.
    call(&browser, json!({"action":"navigate", "url":format!("http://{address}/poll"), "timeout_ms":0, "screenshot":false})).await;
    call(&browser, json!({"action":"eval", "script":"document.body.innerHTML='<button>visible now</button>'", "screenshot":false})).await;
    let result = call(
        &browser,
        json!({"action":"read_page", "wait_for":{"text":"visible now"}, "timeout_ms":2500}),
    )
    .await;
    assert!(
        result.text.contains("readiness: ready; timed_out: false"),
        "{}",
        result.text
    );
    call(&browser, json!({"action":"close"})).await;
    server.abort();
}
