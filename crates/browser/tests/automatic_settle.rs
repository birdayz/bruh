//! Default-input settling covers staged DOM updates and cross-document links.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};

async fn call(browser: &Browser, args: Value) -> Done {
    let ctx = ToolCtx { cwd: ".".into() };
    match browser.run(args.clone(), &ctx).await {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{args}: {}", done.text);
            done
        }
        ToolOut::Deferred(_) => panic!("browser deferred"),
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; local files only"]
async fn default_click_returns_the_final_staged_shadow_update() {
    let dir = tempfile::tempdir().unwrap();
    let page = dir.path().join("shadow-stages.html");
    std::fs::write(&page, r#"<!doctype html><meta charset=utf-8>
      <button id=start>Start shadow update</button><outer-app></outer-app>
      <script>
        const outer = document.querySelector('outer-app').attachShadow({mode:'open'});
        outer.innerHTML = '<inner-app></inner-app>';
        const inner = outer.querySelector('inner-app').attachShadow({mode:'open'});
        inner.innerHTML = '<button id=status style="display:block;width:320px;height:80px;background:lightblue">Waiting shadow state</button>';
        const status = inner.querySelector('#status');
        const stage = text => { status.textContent = text; status.style.background = 'pink'; };
        document.querySelector('#start').onclick = () => {
          stage('Shadow stage one');
          setTimeout(() => stage('Shadow stage two'), 300);
          setTimeout(() => stage('Shadow stage three'), 650);
          setTimeout(() => {
            status.textContent = 'Final shadow result';
            status.style.background = 'lightgreen';
            window.shadowFinished = true;
          }, 950);
        };
      </script>"#).unwrap();
    let browser = Browser::detect()
        .expect("Firefox")
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("file://{}",page.display()), "screenshot":false}),
    )
    .await;
    let read = call(&browser, json!({"action":"read_page"})).await;
    let start_line = read
        .text
        .lines()
        .find(|line| line.contains("Start shadow update"))
        .expect(&read.text);
    let reference = start_line
        .split_once('[')
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    // No wait_for or timeout_ms: this must exercise the automatic pre-action
    // watcher and legacy DOM settling, not the new readiness-observation path.
    let clicked = call(&browser, json!({"action":"click", "ref":reference})).await;
    assert!(
        clicked.text.contains("button \"Final shadow result\""),
        "captured an intermediate shadow stage: {}",
        clicked.text
    );
    assert!(
        !clicked.text.contains("Shadow stage") && !clicked.text.contains("Waiting shadow state"),
        "{}",
        clicked.text
    );
    assert!(
        !clicked.text.contains("readiness:"),
        "default input used explicit readiness: {}",
        clicked.text
    );
    assert_eq!(clicked.images.len(), 1, "{}", clicked.text);
    let finished = call(
        &browser,
        json!({"action":"eval", "script":"window.shadowFinished"}),
    )
    .await;
    assert!(
        finished.text.starts_with("result: true\n"),
        "{}",
        finished.text
    );
    // The returned image must agree with a fresh capture of the final stable
    // document, not merely accompany a final element list with stale pixels.
    let final_shot = call(&browser, json!({"action":"screenshot"})).await;
    assert_eq!(final_shot.images.len(), 1, "{}", final_shot.text);
    assert_eq!(
        clicked.images[0].data, final_shot.images[0].data,
        "input returned stale shadow-state pixels"
    );
    call(&browser, json!({"action":"close"})).await;
}

/// The Tsuen shop-link case: default ref click, query parameters, and no image
/// requested. An unrelated image keeps the destination interactive, not complete.
/// Default input still owns the documented bounded legacy load/DOM settle; it
/// does not silently acquire the explicit readiness path or its diagnostics.
#[tokio::test]
#[ignore = "needs a real Firefox; loopback HTTP fixture only"]
async fn default_shop_link_click_without_screenshot_is_bounded_by_load_settling() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let image_requested = Arc::new(AtomicBool::new(false));
    let observed_image = image_requested.clone();
    let server = tokio::spawn(async move {
        // Dropping the server also aborts the deliberately unfinished image.
        let mut requests = tokio::task::JoinSet::new();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let observed_image = observed_image.clone();
            requests.spawn(async move {
                let mut request = vec![0; 8192];
                let size = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..size]);
                let path = request.split_whitespace().nth(1).unwrap_or("/");
                if path == "/never-finishing-image" {
                    observed_image.store(true, Ordering::SeqCst);
                    // No load event can occur until this response finishes.
                    std::future::pending::<()>().await;
                    return;
                }
                let body = if path == "/" {
                    r#"<!doctype html><meta charset=utf-8><title>Tsuen landing</title>
                    <a href="/pages/shop?utm_source=landing&amp;utm_content=shop">SHOP 店舗の詳細</a>"#
                } else if path == "/pages/shop?utm_source=landing&utm_content=shop" {
                    r#"<!doctype html><meta charset=utf-8><title>Tsuen shop</title>
                    <h1>店舗の詳細</h1><button>Shop details arrived</button>
                    <img src="/never-finishing-image" alt="">"#
                } else {
                    "<!doctype html><title>not found</title>"
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    let landing = call(
        &browser,
        json!({"action":"navigate", "url":format!("http://{address}/"), "screenshot":false}),
    )
    .await;
    assert!(
        landing.text.contains("readiness: ready; timed_out: false"),
        "{}",
        landing.text
    );
    let shop = landing
        .text
        .lines()
        .find(|line| line.contains("SHOP 店舗の詳細"))
        .expect(&landing.text)
        .split_once('[')
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0;
    // No shortened load_wait and no per-call wait options: preserve the actual
    // default contract (8s load wait, then bounded DOM settling), not a new
    // requirement that all clicks finish in the navigation-readiness budget.
    // 15s is a generous safety bound, not an assertion about exact wall time.
    let clicked = tokio::time::timeout(
        Duration::from_secs(15),
        call(
            &browser,
            json!({"action":"click", "ref":shop, "screenshot":false}),
        ),
    )
    .await
    .expect("default shop click exceeded bounded load/DOM settling");
    assert!(image_requested.load(Ordering::SeqCst));
    assert!(
        clicked.text.contains(&format!(
            "url: http://{address}/pages/shop?utm_source=landing&utm_content=shop"
        )),
        "{}",
        clicked.text
    );
    assert!(
        clicked.text.contains("title: Tsuen shop"),
        "{}",
        clicked.text
    );
    assert!(
        clicked.text.contains("Shop details arrived"),
        "{}",
        clicked.text
    );
    assert!(clicked.images.is_empty(), "{}", clicked.text);
    assert!(
        !clicked.text.contains("readiness:") && !clicked.text.contains("timed_out:"),
        "default input unexpectedly used explicit readiness: {}",
        clicked.text
    );
    let state = call(
        &browser,
        json!({"action":"eval", "script":"document.readyState"}),
    )
    .await;
    assert!(
        state.text.starts_with("result: interactive\n"),
        "{}",
        state.text
    );
    // Unlike the default click, an explicit condition uses interactive+quiet
    // readiness and reports success even though the image still blocks load.
    let ready = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"Shop details arrived"}, "timeout_ms":2500}),
    )
    .await;
    assert!(
        ready.text.contains("readiness: ready; timed_out: false")
            && ready.text.contains("elapsed_ms:"),
        "{}",
        ready.text
    );
    call(&browser, json!({"action":"close"})).await;
    server.abort();
}
