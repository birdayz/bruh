//! Contract test: a two-step login guarded by a checkbox challenge widget that
//! lives in a cross-origin frame inside a closed shadow root (the shape of
//! Cloudflare Turnstile on a real airline login). Everything is served from
//! loopback; the fixture pages are in `tests/fixtures/challenge_login/`.
//!
//! Regression: hit-testing from the page stops at a closed shadow root's host,
//! so a coordinate click on the widget was sent to the parent document, which
//! Firefox does not route into an out-of-process child. The checkbox never
//! received it and the login failed with the site's "technical error".
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LOGIN: &str = include_str!("fixtures/challenge_login/login.html");
const WIDGET: &str = include_str!("fixtures/challenge_login/widget.html");
const EMAIL: &str = "traveller@example.test";
const PASSWORD: &str = "fixture-password-1";

async fn call(browser: &Browser, args: Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match browser.run(args.clone(), &ctx).await {
        ToolOut::Done(done) => done,
        _ => panic!("unexpected pending result for {args}"),
    }
}

async fn ok(browser: &Browser, args: Value) -> Done {
    let done = call(browser, args.clone()).await;
    assert!(!done.is_error, "{args}: {}", done.text);
    done
}

/// The page's own answer to `script`, from an `eval` result.
async fn eval(browser: &Browser, script: &str) -> Value {
    let wrapped = format!("'@@' + JSON.stringify({script}) + '@@'");
    let done = ok(
        browser,
        json!({"action":"eval","script":wrapped,"screenshot":false}),
    )
    .await;
    let start = done.text.find("@@").expect("eval answer") + 2;
    let end = start + done.text[start..].find("@@").expect("eval answer end");
    serde_json::from_str(&done.text[start..end]).unwrap()
}

/// Centre of the first element matching `selector`, as viewport coordinates.
async fn centre(browser: &Browser, selector: &str) -> (i64, i64) {
    let v = eval(
        browser,
        &format!(
            "(() => {{ const r = document.querySelector({selector:?}).getBoundingClientRect(); return [Math.round(r.left + r.width / 2), Math.round(r.top + r.height / 2)]; }})()"
        ),
    )
    .await;
    (v[0].as_i64().unwrap(), v[1].as_i64().unwrap())
}

/// Where the widget's checkbox is: the page can measure the shadow host, not
/// anything inside it, exactly as for the real widget.
async fn checkbox(browser: &Browser) -> (i64, i64) {
    let v = eval(
        browser,
        "(() => { const r = document.getElementById('widget-host').getBoundingClientRect(); return [Math.round(r.left + r.width / 2 - 150 + 8 + 12), Math.round(r.top + 33)]; })()",
    )
    .await;
    (v[0].as_i64().unwrap(), v[1].as_i64().unwrap())
}

async fn wait_for(browser: &Browser, script: &str) {
    for _ in 0..100 {
        if eval(browser, script).await == json!(true) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {script}");
}

async fn click(browser: &Browser, (x, y): (i64, i64)) -> Done {
    ok(
        browser,
        json!({"action":"click","x":x,"y":y,"screenshot":false}),
    )
    .await
}

/// `application/x-www-form-urlencoded`, enough for this form's fields.
fn form(body: &str) -> std::collections::HashMap<String, String> {
    let decode = |s: &str| {
        let bytes = s.replace('+', " ").into_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                out.push(
                    u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap(), 16)
                        .unwrap(),
                );
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8(out).unwrap()
    };
    body.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

async fn serve(listener: tokio::net::TcpListener, page_origin: String, widget_origin: String) {
    while let Ok((mut socket, _)) = listener.accept().await {
        let (page_origin, widget_origin) = (page_origin.clone(), widget_origin.clone());
        tokio::spawn(async move {
            let mut request = Vec::new();
            let mut buf = [0; 8192];
            // Headers, then as much body as Content-Length announces.
            let (head, body) = loop {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some(end) = text.find("\r\n\r\n") {
                    let head = text[..end].to_string();
                    let length = head
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break (head, text[end + 4..end + 4 + length].to_string());
                    }
                }
            };
            let line = head.lines().next().unwrap_or_default().to_string();
            let (kind, body) = if line.starts_with("GET /widget.html") {
                (
                    "text/html",
                    WIDGET.replace("{{PARENT_ORIGIN}}", &page_origin),
                )
            } else if line.starts_with("POST /api/login") {
                let f = form(&body);
                let token = f
                    .get("challenge-response")
                    .is_some_and(|t| t.starts_with("tok_"));
                let answer = match f.get("step").map(String::as_str) {
                    Some("1") if token && f.get("travelid").map(String::as_str) == Some(EMAIL) => {
                        json!({"ok": true})
                    }
                    Some("2")
                        if token && f.get("password").map(String::as_str) == Some(PASSWORD) =>
                    {
                        json!({"ok": true, "name": "Test Traveller"})
                    }
                    _ => json!({"ok": false}),
                };
                ("application/json", answer.to_string())
            } else {
                (
                    "text/html",
                    LOGIN.replace("{{WIDGET_ORIGIN}}", &widget_origin),
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn coordinate_clicks_reach_a_challenge_widget_in_a_closed_shadow_root() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Two loopback names are two origins: the widget frame is cross-origin and
    // therefore out of process.
    let page = format!("http://localhost:{port}");
    let widget = format!("http://127.0.0.1:{port}");
    let server = tokio::spawn(serve(listener, page.clone(), widget));

    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("Firefox required")
        .with_profile(dir.path().join("profile"))
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    ok(
        &browser,
        json!({"action":"navigate","url":format!("{page}/"),"screenshot":false}),
    )
    .await;

    // Step 1: the floating label covers the input; a coordinate click goes
    // through it, as a person's would.
    click(&browser, centre(&browser, "#id-field").await).await;
    ok(
        &browser,
        json!({"action":"type","text":EMAIL,"screenshot":false}),
    )
    .await;
    wait_for(&browser, "!document.getElementById('widget-host').hidden").await;

    // Nothing but a trusted click inside the frame yields a token.
    click(&browser, checkbox(&browser).await).await;
    wait_for(
        &browser,
        "document.getElementById('challenge-response').value.startsWith('tok_')",
    )
    .await;
    click(&browser, centre(&browser, "#submit").await).await;
    wait_for(&browser, "!document.getElementById('pw-field').hidden").await;

    // Step 2: the widget is mounted afresh and must be passed again.
    click(&browser, centre(&browser, "#pw-field").await).await;
    ok(
        &browser,
        json!({"action":"type","text":PASSWORD,"screenshot":false}),
    )
    .await;
    wait_for(&browser, "document.querySelector('#widget-host') !== null").await;
    // A login without the widget's token fails like the real site.
    click(&browser, centre(&browser, "#submit").await).await;
    wait_for(&browser, "!document.getElementById('error').hidden").await;

    click(&browser, checkbox(&browser).await).await;
    wait_for(
        &browser,
        "document.getElementById('challenge-response').value.startsWith('tok_')",
    )
    .await;
    click(&browser, centre(&browser, "#submit").await).await;
    wait_for(
        &browser,
        "document.getElementById('welcome')?.textContent === 'Welcome back, Test Traveller'",
    )
    .await;

    call(&browser, json!({"action":"close"})).await;
    server.abort();
}
