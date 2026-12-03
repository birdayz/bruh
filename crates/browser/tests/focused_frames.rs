//! Local-only regression for nested cross-origin native input.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn call(browser: &Browser, args: serde_json::Value) -> Done {
    let ctx = ToolCtx {
        cwd: std::path::PathBuf::from("."),
    };
    match browser.run(args, &ctx).await {
        ToolOut::Done(done) => done,
        _ => panic!("unexpected pending result"),
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn coordinate_click_and_type_reach_nested_cross_origin_input() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.starts_with("GET /inner ") {
                    "<body style='margin:0'><input style='position:absolute;left:20px;top:20px' oninput='top.postMessage(this.value,\"*\")'><input style='position:absolute;left:20px;top:60px' oninput='this.value=\"\"'>".to_string()
                } else if request.starts_with("GET /outer ") {
                    format!(
                        "<body style='margin:0'><iframe src='http://127.0.0.1:{port}/inner' style='position:absolute;left:30px;top:30px;border:0;width:500px;height:300px'></iframe>"
                    )
                } else {
                    format!(
                        "<body style='margin:0'><script>window.received='';addEventListener('message',e=>received=e.data)</script><iframe src='http://localhost:{port}/outer' style='position:absolute;left:40px;top:40px;border:0;width:600px;height:400px'></iframe>"
                    )
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate","url":format!("http://127.0.0.1:{port}/"),"screenshot":false}),
    )
    .await;
    let clicked = call(
        &browser,
        json!({"action":"click","x":100,"y":100,"screenshot":false}),
    )
    .await;
    assert!(!clicked.text.contains("failed"), "{}", clicked.text);
    let typed = call(
        &browser,
        json!({"action":"type","text":"local-fixture","screenshot":false}),
    )
    .await;
    assert!(typed.text.contains("field now reads"), "{}", typed.text);
    let read = call(
        &browser,
        json!({"action":"eval","script":"window.received"}),
    )
    .await;
    assert!(read.text.contains("local-fixture"), "{}", read.text);
    call(
        &browser,
        json!({"action":"click","x":100,"y":140,"screenshot":false}),
    )
    .await;
    let dropped = call(
        &browser,
        json!({"action":"type","text":"discarded","screenshot":false}),
    )
    .await;
    assert!(
        dropped.is_error && dropped.text.contains("typing did not stick"),
        "{}",
        dropped.text
    );
    // An unfocused document is not evidence of a successful edit either.
    call(
        &browser,
        json!({"action":"click","x":700,"y":500,"screenshot":false}),
    )
    .await;
    let unfocused = call(
        &browser,
        json!({"action":"type","text":"nowhere","screenshot":false}),
    )
    .await;
    assert!(unfocused.is_error, "{}", unfocused.text);
    call(&browser, json!({"action":"close"})).await;
    server.abort();
}

/// Serves the page on one port and the frame on another: `/{host}/{wrapper}`
/// embeds `http://{host}:{frame_port}/frame` at (308, 281), 960x705 — the
/// shape of AdSense's payments iframe — either plainly placed or placed by a
/// `transform`. The frame's "Verify now" button reports its click to the page
/// and opens `/popup` with the frame's own query, the way a payment
/// provider's identity check opens its window.
async fn serve_verify(listener: tokio::net::TcpListener, frame_port: u16) {
    while let Ok((mut socket, _)) = listener.accept().await {
        tokio::spawn(async move {
            let mut buf = [0; 4096];
            let n = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
            let body = if path.starts_with("/frame") {
                "<!doctype html><body style='margin:0'><button id='verify' \
                 style='position:absolute;left:800px;top:100px;width:120px;height:40px' \
                 onclick='parent.postMessage(\"clicked \" + this.id, \"*\"); \
                 window.open(\"/popup\" + location.search, \"verify\", \"width=500,height=600\")'>\
                 Verify now</button>"
                    .to_string()
            } else if path.starts_with("/popup") {
                "<!doctype html><title>verify</title><body>verify your identity".to_string()
            } else {
                let mut parts = path.trim_start_matches('/').split('/');
                let host = parts.next().unwrap_or("127.0.0.1");
                let wrapper = parts.next().unwrap_or("plain");
                let place = if wrapper == "transform" {
                    "left:0;top:0;transform:translate(308px,281px)"
                } else {
                    "left:308px;top:281px"
                };
                format!(
                    "<!doctype html><body style='margin:0'>\
                     <script>window.heard=[];addEventListener('message',e=>heard.push(e.data))</script>\
                     <div style='position:absolute;{place}'>\
                     <iframe id='zoned' src='http://{host}:{frame_port}/frame?{host}-{wrapper}' \
                     style='border:0;width:960px;height:705px;display:block'></iframe></div>"
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
    }
}

/// A coordinate click on a button in a cross-origin frame reaches the button,
/// and the window it opens is a tab `tabs` lists — whichever process the
/// frame is in. `127.0.0.1` on another port is the same site, so Firefox runs
/// the frame in the page's process, as it runs payments.google.com inside
/// adsense.google.com; under a `transform`, input sent to that frame's own
/// context landed beside it, and the click reported success having reached
/// nothing. `localhost` is another site, in a process of its own, where only
/// input sent to the frame's context arrives at all.
#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn a_coordinate_click_reaches_a_button_in_a_cross_origin_frame_and_its_window_opens() {
    let page = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let frames = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let page_port = page.local_addr().unwrap().port();
    let frame_port = frames.local_addr().unwrap().port();
    let serving = [
        tokio::spawn(serve_verify(page, frame_port)),
        tokio::spawn(serve_verify(frames, frame_port)),
    ];
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("Firefox required")
        .with_profile(dir.path().join("profile"))
        .with_headless(true)
        .with_shots_in(dir.path().join("shots"));
    let mut failures = Vec::new();
    for host in ["127.0.0.1", "localhost"] {
        for wrapper in ["transform", "plain"] {
            let case = format!("{host}-{wrapper}");
            call(
                &browser,
                json!({"action":"navigate","url":format!("http://127.0.0.1:{page_port}/{host}/{wrapper}"),"screenshot":false}),
            )
            .await;
            let mut loaded = false;
            for _ in 0..50 {
                if call(&browser, json!({"action":"text"}))
                    .await
                    .text
                    .contains("Verify now")
                {
                    loaded = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            assert!(loaded, "{case}: the frame never loaded");
            // On the button: (308 + 860, 281 + 120) in the page.
            let clicked = call(
                &browser,
                json!({"action":"click","x":1168,"y":401,"screenshot":false}),
            )
            .await;
            assert!(!clicked.is_error, "{case}: {}", clicked.text);
            let mut heard = String::new();
            let mut opened = false;
            for _ in 0..50 {
                heard = call(
                    &browser,
                    json!({"action":"eval","script":"window.heard.join()"}),
                )
                .await
                .text;
                let tabs = call(&browser, json!({"action":"tabs"})).await.text;
                opened = tabs.contains(&format!("/popup?{case}"));
                if heard.contains("clicked verify") && opened {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            if !heard.contains("clicked verify") || !opened {
                failures.push(format!(
                    "{case}: heard {heard:?}, window opened: {opened}; click said {:?}",
                    clicked.text
                ));
            }
        }
    }
    call(&browser, json!({"action":"close"})).await;
    for serving in serving {
        serving.abort();
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
