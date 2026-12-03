//! Readiness against loopback-only redirect/hydration fixtures.
use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn call(browser: &Browser, args: Value) -> Done {
    let ToolOut::Done(out) = browser
        .run(args.clone(), &ToolCtx { cwd: ".".into() })
        .await
    else {
        panic!("browser deferred");
    };
    assert!(!out.is_error, "{args}: {}", out.text);
    out
}

/// Read the bounded request line, not a TCP packet. Browsers may split it at
/// any byte, and fixture routing must never mistake a partial path for a URL.
async fn request_target<R: AsyncRead + Unpin>(stream: &mut R) -> std::io::Result<String> {
    const MAX_LINE: usize = 8192;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut line = Vec::new();
        let mut chunk = [0; 1024];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "incomplete fixture request line",
                ));
            }
            line.extend_from_slice(&chunk[..n]);
            if let Some(end) = line.windows(2).position(|bytes| bytes == b"\r\n") {
                if end > MAX_LINE {
                    break;
                }
                let first = std::str::from_utf8(&line[..end]).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "non-UTF-8 fixture request line",
                    )
                })?;
                let mut parts = first.split_whitespace();
                let (method, target, version) = (parts.next(), parts.next(), parts.next());
                if method == Some("GET")
                    && target.is_some_and(|path| path.starts_with('/'))
                    && version.is_some_and(|version| version.starts_with("HTTP/"))
                    && parts.next().is_none()
                {
                    return Ok(target.unwrap().to_string());
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid fixture request line",
                ));
            }
            if line.len() > MAX_LINE {
                break;
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "fixture request line too long",
        ))
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "fixture request line timed out",
        )
    })?
}

#[tokio::test]
async fn fixture_request_line_handles_fragmented_delivery() {
    // A one-byte transport forces separate reads even if both writes happen
    // together. A single-read implementation fails before '/start' arrives.
    let (mut writer, mut reader) = tokio::io::duplex(1);
    let parsed = tokio::spawn(async move { request_target(&mut reader).await });
    writer.write_all(b"GET /sta").await.unwrap();
    writer.write_all(b"rt HTTP/1.1\r\n").await.unwrap();
    assert_eq!(parsed.await.unwrap().unwrap(), "/start");
}

#[tokio::test]
async fn fixture_request_line_rejects_incomplete_and_oversized_lines() {
    let (mut writer, mut reader) = tokio::io::duplex(9000);
    writer.write_all(&vec![b'x'; 8193]).await.unwrap();
    assert_eq!(
        request_target(&mut reader).await.unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    let (mut writer, mut reader) = tokio::io::duplex(128);
    writer.write_all(b"GET /sta").await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(
        request_target(&mut reader).await.unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

struct Fixture {
    base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let Ok(path) = request_target(&mut stream).await else {
                        return;
                    };
                    if path == "/slow-ad" {
                        std::future::pending::<()>().await;
                        return;
                    }
                    let (status, header, body) = match path.as_str() {
                        "/start" => ("302 Found", "Location: /intermediate\r\n", ""),
                        "/intermediate" => (
                            "200 OK",
                            "",
                            "<body>redirecting<script>setTimeout(()=>location.href='/final',650)</script>",
                        ),
                        "/meta-refresh" => (
                            "200 OK",
                            "",
                            "<head><meta http-equiv='refresh' content='3600;url=/final'></head><body>Continuing shortly</body>",
                        ),
                        "/held-redirect" => (
                            "200 OK",
                            "",
                            "<body>redirecting<script>window.releaseRedirect=()=>location.href='/final'</script>",
                        ),
                        "/cached-origin" => (
                            "200 OK",
                            "",
                            r#"<body><button id=result>Cached original</button><script>window.persistedRestores=0;addEventListener('pageshow',event=>{if(event.persisted){window.persistedRestores++;setTimeout(()=>document.getElementById('result').textContent='Restored hydration final',300)}})</script>"#,
                        ),
                        "/history-redirect" => (
                            "200 OK",
                            "",
                            "<body>redirecting<script>setTimeout(()=>history.back(),650)</script>",
                        ),
                        "/actions" => (
                            "200 OK",
                            "",
                            r#"<body><style>#wide{display:none}@media(min-width:1500px){#wide{display:block}}</style><button id=start onclick="setTimeout(()=>document.getElementById('result').hidden=false,150)">Reveal</button><button id=result hidden>Literal [ready].</button><button id=wide>Wide ready</button><button id=transparent style="opacity:0">Transparent</button><div id=ancestor style="opacity:0"><button id=nested>Nested transparent</button></div><button id=hidden hidden>Hidden</button>"#,
                        ),
                        "/hidden-churn" => (
                            "200 OK",
                            "",
                            r#"<body><button id=visible>Visible shell</button><main hidden role=main aria-busy=true><input id=hidden-value></main><my-app></my-app><script>const root=document.querySelector('my-app').attachShadow({mode:'open'});root.innerHTML='<section hidden role=main aria-busy=true><input id=hidden-value></section><button id=visible>Shadow shell</button>';window.churnCount=0;window.churn=setInterval(()=>{const n=++window.churnCount;document.querySelector('main').setAttribute('aria-busy',String(n%2===0));document.getElementById('hidden-value').value=String(n);root.querySelector('section').setAttribute('aria-busy',String(n%2===0));root.getElementById('hidden-value').value=String(n)},80);setTimeout(()=>{document.getElementById('visible').textContent='Visible final';root.getElementById('visible').textContent='Shadow final'},850)</script>"#,
                        ),
                        "/hidden-busy" => (
                            "200 OK",
                            "",
                            "<body><main hidden aria-busy='true'>Loading old view</main><div style='opacity:0'><main aria-busy='true'>Transparent old view</main></div><main>Done</main>",
                        ),
                        "/nonempty-hydrate" => (
                            "200 OK",
                            "",
                            "<body>Quiet shell<script>setTimeout(()=>document.body.innerHTML='<button>Hydrated nonempty shell</button>',850)</script>",
                        ),
                        "/summary" => {
                            ("200 OK", "", "<body><details><summary></summary></details>")
                        }
                        "/icon-control" => (
                            "200 OK",
                            "",
                            "<body><div onclick='window.clicked=true' tabindex='0' style='width:30px;height:30px;background:blue'></div>",
                        ),
                        "/localized-inline-svg" => (
                            "200 OK",
                            "",
                            r#"<body><div id="dutch" lang="nl" style="text-transform:capitalize"><svg width="16" height="16" aria-hidden="true"><g><path d="M0 0h8v8H0z"/></g></svg>ijsselmeer</div><div id="greek" lang="el" style="text-transform:uppercase"><svg width="16" height="16" aria-hidden="true"><path d="M0 0h8v8H0z"/></svg>άδικος</div><div id="turkish" lang="tr" style="text-transform:uppercase"><svg width="16" height="16" aria-hidden="true"><path d="M0 0h8v8H0z"/></svg>istanbul</div><my-cut></my-cut>"#,
                        ),
                        "/rendered-text" => (
                            "200 OK",
                            "",
                            r#"<body><button>Ready   now</button><div><span>Order</span><br><span>complete</span></div><div>First</div><div>second</div><div style="white-space:pre">Keep   spaces</div><div style="text-transform:uppercase">upper case</div><div style="text-transform:capitalize">rea<span>dy</span> finish</div><section lang="tr"><div style="text-transform:uppercase">istanbul</div><div style="text-transform:lowercase">ISPARTA</div><div style="text-transform:capitalize">iz<span>mir</span></div></section><div lang="el" style="text-transform:uppercase">άδικος</div><div lang="nl" style="text-transform:capitalize">ijsselmeer</div><p>Before <my-inline>slot</my-inline> after</p><script>document.querySelector('my-inline').attachShadow({mode:'open'}).innerHTML='shadow <slot></slot> tail'</script>"#,
                        ),
                        "/transparent-only" => (
                            "200 OK",
                            "",
                            "<body><button style='opacity:0'>Transparent</button><div style='opacity:0'><button>Nested transparent</button></div>",
                        ),
                        "/shadow-text" => (
                            "200 OK",
                            "",
                            "<body><my-app></my-app><script>document.querySelector('my-app').attachShadow({mode:'open'}).textContent='Bare shadow ready'</script>",
                        ),
                        path if path.starts_with("/contents-busy-") => (
                            "200 OK",
                            "",
                            r#"<body><script>const kind=location.pathname.slice('/contents-busy-'.length);const landmark=kind==='body'?document.body:document.createElement(kind==='role'?'section':'main');if(kind==='role')landmark.setAttribute('role','main');landmark.style.display='contents';landmark.setAttribute('aria-busy','true');if(landmark!==document.body)document.body.append(landmark);window.busyLandmark=landmark;if(kind.startsWith('shadow')){const host=document.createElement('my-contents');host.style.display='contents';landmark.append(host);const root=host.attachShadow({mode:'open'});if(kind==='shadow-control')root.innerHTML='<button id=marker aria-label="Icon ready" style="width:24px;height:24px"></button>';else root.textContent='Busy contents';}else landmark.append(document.createTextNode('Busy contents'));</script>"#,
                        ),
                        "/contents" => (
                            "200 OK",
                            "",
                            "<body><div style='display:contents'>Visible contents text</div>",
                        ),
                        "/shadow" => (
                            "200 OK",
                            "",
                            "<body><my-app></my-app><script>document.querySelector('my-app').attachShadow({mode:'open'}).innerHTML='<button id=shadowReady>Shadow ready</button>'</script>",
                        ),
                        "/shadow-churn" => (
                            "200 OK",
                            "",
                            "<body><my-app></my-app><script>const root=document.querySelector('my-app').attachShadow({mode:'open'});let i=0;window.churn=setInterval(()=>root.textContent='Hydrating '+(++i),50)</script>",
                        ),
                        "/final" | "/hydrate" => (
                            "200 OK",
                            "",
                            "<body><script>setTimeout(()=>document.body.innerHTML='<button id=ready>hydrated timetable</button>',850)</script>",
                        ),
                        "/empty" => ("200 OK", "", "<!doctype html><body></body>"),
                        // Results appended for as long as anyone watches, as
                        // a multi-airport flight search does.
                        "/streaming" => (
                            "200 OK",
                            "",
                            "<body><main id=results></main><script>let n=0;setInterval(()=>{const row=document.createElement('div');row.textContent='Result '+(++n);document.getElementById('results').append(row)},100)</script>",
                        ),
                        "/nbsp" => (
                            "200 OK",
                            "",
                            "<body><p>ab 2.459&nbsp;€ pro Person</p><p>1&#8239;234 km</p>",
                        ),
                        "/busy" => (
                            "200 OK",
                            "",
                            "<body aria-busy=true>Loading timetable</body>",
                        ),
                        "/condition" => (
                            "200 OK",
                            "",
                            "<body>Shell<script>setTimeout(()=>document.body.innerHTML='<button id=ready>late result</button>',1400)</script>",
                        ),
                        "/ads" => (
                            "200 OK",
                            "",
                            "<body>useful content<button>Book</button><img src='/slow-ad'>",
                        ),
                        _ => ("404 Not Found", "", "not found"),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\n{header}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self { base, task }
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn busy_contents_landmarks_veto_readiness_for_composed_text_and_controls() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    for kind in ["main", "body", "role", "shadow-text", "shadow-control"] {
        let condition = if kind == "shadow-control" {
            json!({"selector":"#marker"})
        } else {
            json!({"text":"Busy contents"})
        };
        let navigation = call(
            &browser,
            json!({"action":"navigate", "url":format!("{}/contents-busy-{kind}",fixture.base), "timeout_ms":1400, "screenshot":false}),
        )
        .await;
        assert!(
            navigation
                .text
                .contains("readiness: loading; timed_out: true"),
            "{kind}: {}",
            navigation.text
        );
        let matched_busy = call(
            &browser,
            json!({"action":"text", "wait_for":condition, "timeout_ms":1400}),
        )
        .await;
        assert!(
            matched_busy
                .text
                .contains("readiness: loading; timed_out: true")
                && matched_busy
                    .text
                    .contains("last_observed_condition: matched"),
            "{kind}: {}",
            matched_busy.text
        );
        let cleared = call(
            &browser,
            json!({"action":"eval", "script":"window.busyLandmark.setAttribute('aria-busy','false'); null", "wait_for":condition, "timeout_ms":4000}),
        )
        .await;
        assert!(
            cleared.text.contains("readiness: ready; timed_out: false"),
            "{kind}: {}",
            cleared.text
        );
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn history_redirect_restarts_cached_document_observation_before_pageshow_hydration() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let initial = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/cached-origin",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(initial.text.contains("Cached original"), "{}", initial.text);

    let restored = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/history-redirect",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(
        restored.text.contains("readiness: ready; timed_out: false")
            && restored.text.contains("/cached-origin")
            && restored.text.contains("Restored hydration final"),
        "{}",
        restored.text
    );
    // A reload cannot satisfy the regression: prove the original document was
    // restored with persisted globals and its pageshow handler actually ran.
    let persisted = call(
        &browser,
        json!({"action":"eval", "script":"window.persistedRestores"}),
    )
    .await;
    assert!(
        persisted.text.starts_with("result: 1\n"),
        "{}",
        persisted.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn redirects_hydration_empty_timeouts_and_conditions() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));

    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/start",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    assert!(out.text.contains("/final"), "{}", out.text);
    assert!(out.text.contains("hydrated timetable"), "{}", out.text);

    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/hydrate",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(out.text.contains("readiness: ready"), "{}", out.text);
    assert!(out.text.contains("hydrated timetable"), "{}", out.text);

    // A visible, non-busy shell stays quiet longer than the ordinary 500ms
    // quiet window, then hydrates before the automatic content grace ends.
    let shell = call(&browser, json!({"action":"navigate", "url":format!("{}/nonempty-hydrate",fixture.base), "screenshot":false})).await;
    assert!(
        shell.text.contains("readiness: ready; timed_out: false")
            && shell.text.contains("Hydrated nonempty shell"),
        "{}",
        shell.text
    );
    assert!(!shell.text.contains("Quiet shell"), "{}", shell.text);

    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/empty",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(
        out.text.contains("readiness: empty; timed_out: false"),
        "{}",
        out.text
    );

    let out = call(&browser, json!({"action":"navigate", "url":format!("{}/busy",fixture.base), "timeout_ms":1800, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: loading; timed_out: true"),
        "{}",
        out.text
    );

    let matched_busy = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"Loading timetable"}, "timeout_ms":1800}),
    )
    .await;
    assert!(
        matched_busy.text.contains("timed_out: true")
            && matched_busy
                .text
                .contains("last_observed_condition: matched"),
        "{}",
        matched_busy.text
    );
    assert!(
        !matched_busy.text.contains("wait_for not satisfied"),
        "{}",
        matched_busy.text
    );
    let cleared = call(&browser, json!({"action":"eval", "script":"document.body.removeAttribute('aria-busy')", "wait_for":{"text":"Loading timetable"}, "timeout_ms":4000})).await;
    assert!(
        cleared.text.contains("readiness: ready; timed_out: false"),
        "{}",
        cleared.text
    );

    // The test, rather than an independently scheduled page timer, releases
    // this redirect only after the timeout observation is complete.
    let out = call(&browser, json!({"action":"navigate", "url":format!("{}/held-redirect",fixture.base), "timeout_ms":5000, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: redirecting; timed_out: true"),
        "{}",
        out.text
    );

    // An explicit matching condition overrides redirect-marker heuristics;
    // the test has not released the redirect and its marker remains visible.
    for condition in [json!({"text":"redirecting"}), json!({"selector":"body"})] {
        let held = call(
            &browser,
            json!({"action":"text", "wait_for":condition, "timeout_ms":5000}),
        )
        .await;
        assert!(
            held.text.contains("readiness: ready; timed_out: false"),
            "{}",
            held.text
        );
        assert!(
            held.text.contains("page text:\nredirecting"),
            "{}",
            held.text
        );
        assert!(
            held.text
                .contains(&format!("url: {}/held-redirect", fixture.base)),
            "{}",
            held.text
        );
    }

    call(&browser, json!({"action":"eval", "script":"releaseRedirect()", "wait_for":{"text":"hydrated timetable"}, "timeout_ms":4000})).await;

    // No visible redirect-marker word: only the refresh meta can classify
    // this stable page as redirecting. The hour-long delay prevents a timer
    // race; the test explicitly brings the real refresh forward afterward.
    let meta = call(&browser, json!({"action":"navigate", "url":format!("{}/meta-refresh",fixture.base), "timeout_ms":5000, "screenshot":false})).await;
    assert!(
        meta.text
            .contains("readiness: redirecting; timed_out: true"),
        "{}",
        meta.text
    );
    // Both explicit-condition forms also override the independent meta-refresh
    // heuristic without removing the meta element or leaving this document.
    for condition in [
        json!({"text":"Continuing shortly"}),
        json!({"selector":"body"}),
    ] {
        let held = call(
            &browser,
            json!({"action":"text", "wait_for":condition, "timeout_ms":5000}),
        )
        .await;
        assert!(
            held.text.contains("readiness: ready; timed_out: false"),
            "{}",
            held.text
        );
        assert!(
            held.text.contains("page text:\nContinuing shortly"),
            "{}",
            held.text
        );
        assert!(
            held.text
                .contains(&format!("url: {}/meta-refresh", fixture.base)),
            "{}",
            held.text
        );
        let refresh = call(&browser, json!({"action":"eval", "script":"document.querySelector('meta[http-equiv=refresh]')?.content"})).await;
        assert_eq!(refresh.text.lines().next(), Some("result: 3600;url=/final"));
    }
    let final_page = call(&browser, json!({"action":"eval", "script":"document.querySelector('meta').remove(); const refresh=document.createElement('meta'); refresh.httpEquiv='refresh'; refresh.content='0;url=/final'; document.head.append(refresh); 'released'", "wait_for":{"text":"hydrated timetable"}, "timeout_ms":5000})).await;
    assert!(
        final_page
            .text
            .contains("readiness: ready; timed_out: false")
            && final_page.text.contains("/final"),
        "{}",
        final_page.text
    );

    let zero = call(&browser, json!({"action":"navigate", "url":format!("{}/condition",fixture.base), "timeout_ms":0, "screenshot":false})).await;
    assert!(
        zero.text.contains("navigated to")
            && zero.text.contains("readiness: loading; timed_out: true"),
        "{}",
        zero.text
    );
    let out = call(
        &browser,
        json!({"action":"read_page", "wait_for":{"selector":"#ready"}, "timeout_ms":4000}),
    )
    .await;
    assert!(out.text.contains("late result"), "{}", out.text);
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"never appears"}, "timeout_ms":1800}),
    )
    .await;
    assert!(out.text.contains("timed_out: true"), "{}", out.text);
    assert!(
        out.text.contains("readiness deadline reached")
            && out.text.contains("last_observed_condition: unmatched"),
        "{}",
        out.text
    );
    let ToolOut::Done(out) = browser
        .run(
            json!({"action":"read_page", "wait_for":{"selector":"["}}),
            &ToolCtx { cwd: ".".into() },
        )
        .await
    else {
        panic!("deferred")
    };
    assert!(
        out.is_error && out.text.contains("invalid wait_for selector"),
        "{}",
        out.text
    );

    // An unfinished ad image must not delay useful DOM readiness to load/network idle.
    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/ads",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(out.text.contains("readiness: ready"), "{}", out.text);
    let state = call(
        &browser,
        json!({"action":"eval", "script":"document.readyState"}),
    )
    .await;
    assert!(state.text.contains("result: interactive"), "{}", state.text);
    call(&browser, json!({"action":"close"})).await;
}

fn elapsed_ms(text: &str) -> u64 {
    text.split("elapsed_ms: ")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|ms| ms.parse().ok())
        .unwrap_or_else(|| panic!("no elapsed_ms: {text}"))
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn a_condition_that_holds_ends_the_wait_on_a_page_that_keeps_streaming() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let streaming = format!("{}/streaming", fixture.base);

    let out = call(&browser, json!({"action":"navigate", "url":streaming, "wait_for":{"text":"Result 5"}, "timeout_ms":20000, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false")
            && out
                .text
                .contains("; dom: still changing (wait_for matched for "),
        "{}",
        out.text
    );
    // The text shows after ~0.5 s and holds for 1.5 s; the page never quiets.
    assert!(elapsed_ms(&out.text) < 6000, "{}", out.text);
    let rows = call(
        &browser,
        json!({"action":"eval", "script":"document.querySelectorAll('#results div').length"}),
    )
    .await;
    let rows: u64 = rows.code_value(false).unwrap()["value"].as_u64().unwrap();
    assert!(rows >= 15, "the page stopped streaming: {rows} rows");

    // The same wait by selector.
    let out = call(
        &browser,
        json!({"action":"read_page", "wait_for":{"selector":"#results div"}, "timeout_ms":20000}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false")
            && out.text.contains("dom: still changing"),
        "{}",
        out.text
    );

    // Automatic readiness has no condition to trust and keeps waiting for quiet.
    let out = call(
        &browser,
        json!({"action":"navigate", "url":streaming, "timeout_ms":2500, "screenshot":false}),
    )
    .await;
    assert!(
        out.text.contains("readiness: loading; timed_out: true")
            && !out.text.contains("still changing"),
        "{}",
        out.text
    );

    // A condition that never matches still runs out the clock.
    let out = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"never appears"}, "timeout_ms":2500}),
    )
    .await;
    assert!(
        out.text.contains("timed_out: true")
            && out.text.contains("last_observed_condition: unmatched"),
        "{}",
        out.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn no_break_spaces_read_and_match_as_plain_spaces() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/nbsp", fixture.base), "screenshot":false}),
    )
    .await;
    let page = call(&browser, json!({"action":"text"})).await;
    assert!(
        page.text.contains("ab 2.459 € pro Person") && page.text.contains("1 234 km"),
        "{:?}",
        page.text
    );
    assert!(
        !page.text.contains(['\u{a0}', '\u{202f}']),
        "{:?}",
        page.text
    );
    // The page itself is unchanged: eval reads what is there.
    let raw = call(
        &browser,
        json!({"action":"eval", "script":"document.body.textContent"}),
    )
    .await;
    assert!(raw.text.contains("2.459\u{a0}€"), "{:?}", raw.text);
    // Either spelling of the space matches, as `text` reports it.
    for literal in ["2.459 €", "2.459\u{a0}€", "1 234 km"] {
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":literal}, "timeout_ms":4000}),
        )
        .await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{literal:?}: {}",
            out.text
        );
    }
    call(&browser, json!({"action":"close"})).await;
}

fn reference(text: &str, marker: &str) -> String {
    let line = text
        .lines()
        .find(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("{marker}: {text}"));
    let rest = line.split_once("[ref_").unwrap().1;
    format!("ref_{}", rest.split_once(']').unwrap().0)
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn mutations_wait_after_acting_and_conditions_require_effective_visibility() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let empty = call(&browser, json!({"action":"navigate", "url":format!("{}/transparent-only",fixture.base), "screenshot":false})).await;
    assert!(
        empty.text.contains("readiness: empty; timed_out: false"),
        "{}",
        empty.text
    );
    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/actions",fixture.base), "screenshot":false}),
    )
    .await;
    // Negative text waits run beyond the unconditional content grace. Hidden,
    // transparent, ancestor-transparent and absent strings must not satisfy it.
    for text in [
        "never appears",
        "Transparent",
        "Nested transparent",
        "Hidden",
    ] {
        let negative = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":text}, "timeout_ms":1800}),
        )
        .await;
        assert!(
            negative.text.contains("timed_out: true"),
            "{text}: {}",
            negative.text
        );
    }
    let reveal = reference(&out.text, "Reveal");
    let out = call(&browser, json!({"action":"click", "ref":reveal, "wait_for":{"text":"Literal [ready]."}, "timeout_ms":4000, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    assert!(
        out.text.contains("button \"Literal [ready].\""),
        "{}",
        out.text
    );

    // Both paths mutate despite not belonging to the automatic input-settle
    // whitelist. A pre-action wait would time out against the old page state.
    let out = call(&browser, json!({"action":"set_viewport", "viewport":"1920x1080", "wait_for":{"selector":"#wide"}, "timeout_ms":4000, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(&browser, json!({"action":"eval", "script":"document.getElementById('hidden').hidden=false", "wait_for":{"selector":"#hidden"}, "timeout_ms":4000})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );

    for selector in ["#transparent", "#nested"] {
        let out = call(
            &browser,
            json!({"action":"read_page", "wait_for":{"selector":selector}, "timeout_ms":1400}),
        )
        .await;
        assert!(
            out.text.contains("timed_out: true"),
            "{selector}: {}",
            out.text
        );
    }
    // A hidden-to-visible selector and transparent ancestor become ready only
    // after the action changes effective visibility.
    let out = call(&browser, json!({"action":"eval", "script":"setTimeout(()=>document.getElementById('ancestor').style.opacity=1,150)", "wait_for":{"selector":"#nested"}, "timeout_ms":4000})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(&browser, json!({"action":"eval", "script":"document.getElementById('hidden').hidden=true", "wait_for":{"selector":"#hidden"}, "timeout_ms":1400})).await;
    assert!(out.text.contains("timed_out: true"), "{}", out.text);
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn shadow_only_content_and_hydration_participate_in_readiness() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let out = call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/shadow",fixture.base), "screenshot":false}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    assert!(out.text.contains("Shadow ready"), "{}", out.text);
    for (path, text) in [
        ("shadow-text", "Bare shadow ready"),
        ("contents", "Visible contents text"),
    ] {
        let out = call(&browser, json!({"action":"navigate", "url":format!("{}/{path}",fixture.base), "screenshot":false})).await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{path}: {}",
            out.text
        );
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":text}, "timeout_ms":4000}),
        )
        .await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{path}: {}",
            out.text
        );
    }
    let out = call(&browser, json!({"action":"navigate", "url":format!("{}/shadow-churn",fixture.base), "timeout_ms":1800, "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: loading; timed_out: true"),
        "{}",
        out.text
    );
    let out = call(&browser, json!({"action":"eval", "script":"clearInterval(window.churn);document.querySelector('my-app').shadowRoot.innerHTML='<button id=done>Shadow hydrated</button>'", "wait_for":{"text":"Shadow hydrated"}, "timeout_ms":4000})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(
        &browser,
        json!({"action":"read_page", "wait_for":{"selector":"#done"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn hidden_busy_views_do_not_veto_readiness_and_icon_controls_are_content() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let out = call(&browser, json!({"action":"navigate", "url":format!("{}/hidden-busy",fixture.base), "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"Done"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    for (path, role) in [("summary", "summary [ref_"), ("icon-control", "div [ref_")] {
        let out = call(&browser, json!({"action":"navigate", "url":format!("{}/{path}",fixture.base), "screenshot":false})).await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false") && out.text.contains(role),
            "{path}: {}",
            out.text
        );
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn skipped_contents_neither_match_nor_veto_readiness() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/empty",fixture.base), "screenshot":false}),
    )
    .await;
    let html = "<div id=skipped style='content-visibility:hidden'><button id=target>Secret hidden text</button><main aria-busy=true>Loading hidden</main></div><button>Real</button>";
    let setup = format!(
        "document.body.innerHTML={}; 'set'",
        serde_json::to_string(html).unwrap()
    );
    let out = call(
        &browser,
        json!({"action":"eval", "script":setup, "wait_for":{"text":"Real"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    for condition in [
        json!({"text":"Secret hidden text"}),
        json!({"selector":"#target"}),
    ] {
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":condition, "timeout_ms":1800}),
        )
        .await;
        assert!(out.text.contains("timed_out: true"), "{}", out.text);
    }
    let out = call(&browser, json!({"action":"eval", "script":"document.querySelector('main').removeAttribute('aria-busy');document.getElementById('skipped').style.contentVisibility='visible'", "wait_for":{"selector":"#target"}, "timeout_ms":4000})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    let out = call(&browser, json!({"action":"eval", "script":"document.body.innerHTML='<div style=content-visibility:hidden><button>Only skipped control</button></div>'", "timeout_ms":4000})).await;
    assert!(
        out.text.contains("readiness: empty; timed_out: false"),
        "{}",
        out.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn invisible_structural_boundaries_match_native_rendered_text() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/empty",fixture.base), "screenshot":false}),
    )
    .await;
    for (html, expected, fabricated) in [
        (
            "A<div style='visibility:hidden'>Hidden</div>B",
            "AB",
            "A\nB",
        ),
        (
            "A<div style='visibility:hidden'><span style='visibility:visible'>X</span></div>B",
            "AXB",
            "A\nX\nB",
        ),
        ("A<div></div>B", "A\nB", "AB"),
        (
            "A<table style='display:inline-table'><tr><td style='visibility:hidden'>Hidden</td></tr></table>B",
            "AB",
            "A\nB",
        ),
        (
            "A<table style='display:inline-table'><tr><td>X</td><td style='visibility:hidden'>Hidden</td><td>Z</td></tr></table>B",
            "AX\tZB",
            "AX\t\tZB",
        ),
        (
            "A<div style='content-visibility:hidden'>Hidden</div>B",
            "AB",
            "A\nB",
        ),
        ("<pre>A\n</pre>B", "A\n\nB", "A\nB"),
        (
            "<div style='white-space:pre-wrap'>A\n</div>B",
            "A\n\nB",
            "A\nB",
        ),
        (
            "<div style='white-space:pre-line'>A\n</div>B",
            "A\n\nB",
            "A\nB",
        ),
        (
            "<div>A<span style='white-space:pre'> </span><my-cut></my-cut> B</div>",
            "A  B",
            "A B",
        ),
        (
            "<div>A<span style='white-space:pre'> </span><my-cut></my-cut><span style='white-space:pre-line'> B</span></div>",
            "A  B",
            "A B",
        ),
        (
            "<div style='white-space:pre'>A <my-cut></my-cut><span style='white-space:normal'> B</span></div>",
            "A  B",
            "A B",
        ),
    ] {
        let script = format!(
            "document.body.innerHTML={} + '<my-empty></my-empty>'; for(const host of document.querySelectorAll('my-empty,my-cut')) host.attachShadow({{mode:'open'}}); JSON.stringify(document.body.innerText)",
            serde_json::to_string(html).unwrap()
        );
        let native = call(&browser, json!({"action":"eval", "script":script})).await;
        let literal = native
            .text
            .lines()
            .next()
            .unwrap()
            .strip_prefix("result: ")
            .unwrap();
        let rendered: String = serde_json::from_str(literal).unwrap();
        assert_eq!(rendered, expected, "native Firefox text changed for {html}");
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":rendered}, "timeout_ms":4000}),
        )
        .await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{html}: {}",
            out.text
        );
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":fabricated}, "timeout_ms":1800}),
        )
        .await;
        assert!(out.text.contains("timed_out: true"), "{html}: {}", out.text);
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn visible_readiness_ignores_hidden_light_and_shadow_control_churn() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    let out = call(&browser, json!({"action":"navigate", "url":format!("{}/hidden-churn",fixture.base), "screenshot":false})).await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false")
            && out.text.contains("Visible final")
            && out.text.contains("Shadow final"),
        "{}",
        out.text
    );
    let observed = call(
        &browser,
        json!({"action":"text", "wait_for":{"text":"Visible final"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        observed.text.contains("readiness: ready; timed_out: false"),
        "{}",
        observed.text
    );
    let churn = call(
        &browser,
        json!({"action":"eval", "script":"window.churnCount > 1"}),
    )
    .await;
    assert!(
        churn.text.contains("result: true"),
        "hidden controls must actually change during observation: {}",
        churn.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn closed_details_excludes_concealed_results_and_busy_views() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/empty",fixture.base), "screenshot":false}),
    )
    .await;
    let html = "<details id=fold><summary>Summary</summary><button id=target>Hidden result</button><main aria-busy=true>Loading hidden</main></details><p>Visible</p>";
    let setup = format!(
        "document.body.innerHTML={}; 'set'",
        serde_json::to_string(html).unwrap()
    );
    let out = call(
        &browser,
        json!({"action":"eval", "script":setup, "wait_for":{"text":"Visible"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        out.text.contains("readiness: ready; timed_out: false"),
        "{}",
        out.text
    );
    for condition in [
        json!({"text":"Hidden result"}),
        json!({"selector":"#target"}),
    ] {
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":condition, "timeout_ms":1800}),
        )
        .await;
        assert!(out.text.contains("timed_out: true"), "{}", out.text);
    }
    let summary = call(
        &browser,
        json!({"action":"text", "wait_for":{"selector":"summary"}, "timeout_ms":4000}),
    )
    .await;
    assert!(
        summary.text.contains("readiness: ready; timed_out: false"),
        "{}",
        summary.text
    );
    let opened = call(&browser, json!({"action":"eval", "script":"document.querySelector('main').removeAttribute('aria-busy');document.getElementById('fold').open=true", "wait_for":{"selector":"#target"}, "timeout_ms":4000})).await;
    assert!(
        opened.text.contains("readiness: ready; timed_out: false"),
        "{}",
        opened.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn text_observation_preserves_dom_and_selection_on_native_and_cut_paths() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/empty",fixture.base), "screenshot":false}),
    )
    .await;
    for (cuts, expected) in [(false, "Native ready"), (true, "Shadow ready tail")] {
        let setup = format!(
            r#"(async () => {{
          const old = window.__observationProbe;
          if (old) {{ old.observers.forEach(o => o.disconnect()); document.removeEventListener('selectionchange', old.listener); }}
          document.body.innerHTML = '<p id=selected>Existing selection text</p>' + ({cuts}
            ? '<my-cut></my-cut><div style="opacity:0">Excluded secret</div>' : '<div>Native ready</div>');
          const roots = [document.documentElement];
          if ({cuts}) {{
            const shadow = document.querySelector('my-cut').attachShadow({{mode:'open'}});
            shadow.innerHTML = '<span>Shadow ready</span> tail'; roots.push(shadow);
          }}
          const selected = document.getElementById('selected').firstChild;
          const selection = getSelection();
          const initialChange = new Promise(resolve => document.addEventListener('selectionchange', resolve, {{once:true}}));
          selection.setBaseAndExtent(selected, 14, selected, 3);
          await initialChange;
          const range = selection.getRangeAt(0);
          const probe = {{
            anchor: selection.anchorNode, anchorOffset: selection.anchorOffset,
            focus: selection.focusNode, focusOffset: selection.focusOffset,
            start: range.startContainer, startOffset: range.startOffset,
            end: range.endContainer, endOffset: range.endOffset,
            selectionText: selection.toString(), selectionChanges: 0, mutations: 0,
            roots, markup: roots.map(root => root === document.documentElement ? root.outerHTML : root.innerHTML),
            observers: [], listener: null,
          }};
          for (const root of roots) {{
            const observer = new MutationObserver(records => probe.mutations += records.length);
            observer.observe(root, {{subtree:true,childList:true,characterData:true,attributes:true}});
            probe.observers.push(observer);
          }}
          probe.listener = () => probe.selectionChanges++;
          document.addEventListener('selectionchange', probe.listener);
          window.__observationProbe = probe;
          return 'installed';
        }})()"#
        );
        call(&browser, json!({"action":"eval", "script":setup})).await;
        let observed = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":expected}, "timeout_ms":4000}),
        )
        .await;
        assert!(
            observed.text.contains("readiness: ready; timed_out: false"),
            "cuts={cuts}: {}",
            observed.text
        );
        let probe = call(&browser, json!({"action":"eval", "script":r#"(() => {
          const p = window.__observationProbe, s = getSelection(), r = s.rangeCount ? s.getRangeAt(0) : null;
          const pending = p.observers.reduce((n,o) => n + o.takeRecords().length, 0);
          return JSON.stringify({
            mutations: p.mutations + pending, selectionChanges: p.selectionChanges,
            markupUnchanged: p.roots.every((root,i) => (root === document.documentElement ? root.outerHTML : root.innerHTML) === p.markup[i]),
            selectionUnchanged: s.rangeCount === 1 && s.anchorNode === p.anchor && s.anchorOffset === p.anchorOffset
              && s.focusNode === p.focus && s.focusOffset === p.focusOffset && r.startContainer === p.start
              && r.startOffset === p.startOffset && r.endContainer === p.end && r.endOffset === p.endOffset
              && s.toString() === p.selectionText,
          });
        })()"#})).await;
        let raw = probe
            .text
            .lines()
            .next()
            .unwrap()
            .strip_prefix("result: ")
            .unwrap();
        let state: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            state,
            json!({"mutations":0,"selectionChanges":0,"markupUnchanged":true,"selectionUnchanged":true}),
            "cuts={cuts}: {state}"
        );
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn inline_svg_icons_preserve_native_localized_text_transform_matching() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(&browser, json!({"action":"navigate", "url":format!("{}/localized-inline-svg",fixture.base), "screenshot":false})).await;
    // Both an intact body and native HTML subtrees below a separate composed
    // cut must keep SVG descendants inside the browser's native text read.
    for cut in [false, true] {
        if cut {
            call(&browser, json!({"action":"eval", "script":"document.querySelector('my-cut').attachShadow({mode:'open'});null"})).await;
        }
        for (id, rendered, undisplayed) in [
            ("dutch", "IJsselmeer", "Ijsselmeer"),
            ("greek", "ΑΔΙΚΟΣ", "ΆΔΙΚΟΣ"),
            ("turkish", "İSTANBUL", "ISTANBUL"),
        ] {
            let native = call(&browser, json!({"action":"eval", "script":format!("JSON.stringify({{text:document.getElementById('{id}').innerText,iconHasInnerText:'innerText' in document.getElementById('{id}').querySelector('svg')}})")})).await;
            let raw = native
                .text
                .lines()
                .next()
                .unwrap()
                .strip_prefix("result: ")
                .unwrap();
            let parity: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                parity,
                json!({"text":rendered,"iconHasInnerText":false}),
                "cut={cut}, {id}: {}",
                native.text
            );
            let ready = call(
                &browser,
                json!({"action":"text", "wait_for":{"text":rendered}, "timeout_ms":4000}),
            )
            .await;
            assert!(
                ready.text.contains("readiness: ready; timed_out: false"),
                "cut={cut}, {id}: {}",
                ready.text
            );
            let wrong = call(
                &browser,
                json!({"action":"text", "wait_for":{"text":undisplayed}, "timeout_ms":1800}),
            )
            .await;
            assert!(
                wrong.text.contains("timed_out: true"),
                "cut={cut}, {id}: {}",
                wrong.text
            );
        }
    }
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn literal_text_uses_rendered_whitespace_boundaries_and_composed_order() {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.path().join("profile"))
        .with_shots_in(dir.path().join("shots"));
    call(&browser, json!({"action":"navigate", "url":format!("{}/rendered-text",fixture.base), "screenshot":false})).await;
    for text in [
        "Ready now",
        "Order\ncomplete",
        "First\nsecond",
        "Keep   spaces",
        "UPPER CASE",
        "Ready Finish",
        "İSTANBUL",
        "ısparta",
        "İzmir",
        "ΑΔΙΚΟΣ",
        "IJsselmeer",
        "Before shadow slot tail after",
    ] {
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":text}, "timeout_ms":4000}),
        )
        .await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{text:?}: {}",
            out.text
        );
    }
    for text in [
        "Ready   now",
        "Ordercomplete",
        "Firstsecond",
        "Keep spaces",
        "ReaDy Finish",
        "ISTANBUL",
        "isparta",
        "Izmir",
        "ΆΔΙΚΟΣ",
        "Ijsselmeer",
        "Before slot aftershadow",
    ] {
        let out = call(
            &browser,
            json!({"action":"text", "wait_for":{"text":text}, "timeout_ms":1800}),
        )
        .await;
        assert!(
            out.text.contains("timed_out: true"),
            "{text:?}: {}",
            out.text
        );
    }
    call(&browser, json!({"action":"close"})).await;
}
