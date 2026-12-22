//! Scraping scenarios from a real session, against loopback-only fake pages:
//! client-side redirects racing the readiness check, cyclic eval values, data
//! that arrives after load, noisy page text, and two scripts sharing a tab.
//!
//! Each scenario returns what it measured. The tests assert the behaviour the
//! spec promises; `scraping_report` prints every measurement as JSON so the
//! same scenarios can be run against an older build for comparison.
//!
//! `#[ignore]`d: they need a real Firefox.
//! `cargo test -p bruh-browser --test scraping -- --ignored --nocapture`
use std::time::{Duration, Instant};

use bruh_browser::Browser;
use bruh_core::tool::{Done, Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn call(browser: &Browser, args: Value) -> Done {
    let started = Instant::now();
    let debug = std::env::var("SCRAPING_DEBUG")
        .is_ok()
        .then(|| args.to_string());
    let ToolOut::Done(out) = browser.run(args, &ToolCtx { cwd: ".".into() }).await else {
        panic!("browser deferred");
    };
    if let Some(args) = debug {
        let first: String = out.text.lines().take(2).collect::<Vec<_>>().join(" | ");
        eprintln!(
            "[{} ms] {args} -> {}{first}",
            started.elapsed().as_millis(),
            if out.is_error { "ERROR " } else { "" }
        );
    }
    out
}

/// The `result: …` line of an eval, or the failure text.
fn result_line(out: &Done) -> String {
    out.text
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("result: ")
        .to_string()
}

const ARTICLE: [&str; 4] = [
    "The auction house sets the price of Copper Ore by supply and demand each hour.",
    "Smelting turns ore into bars that blacksmiths and engineers both need.",
    "Prices usually fall on weekends when more players gather materials.",
    "Buying in bulk early on weekdays saves the most gold over a month.",
];

fn article_page() -> String {
    let paragraphs: String = ARTICLE.iter().map(|p| format!("<p>{p}</p>")).collect();
    format!(
        r#"<!doctype html><html><head><title>Copper Ore</title><style>body{{font:16px sans-serif}}</style></head><body>
<header><nav><a href="/">Home</a> <a href="/db">Database</a> <a href="/news">News</a> <a href="/login">Sign In</a></nav></header>
<main><article><h1>Copper Ore prices</h1>{paragraphs}</article>
<aside class="sidebar"><h3>Trending</h3><ul><li>Top 10 mounts</li><li>Patch notes 1.15</li></ul></aside></main>
<cnx-player id="ad-player"></cnx-player>
<div id="onetrust-consent-sdk" role="dialog" aria-modal="true" style="position:fixed;bottom:0;left:0;right:0;background:#fff">
<h2>We Care About Your Privacy</h2><p>We and our 942 partners store and access information on your device. List of Partners (vendors)</p>
<button>Accept All</button><button>Reject All</button><button>Show Purpose</button></div>
<footer><p>Copyright 2025 Example Media. Terms of Use. Privacy Policy. Cookie Settings.</p></footer>
<script>
const root = document.getElementById('ad-player').attachShadow({{mode:'open'}});
root.innerHTML = '<style>@media only screen and (max-width: 600px) {{ .cnx-close-button {{ width: 24px; height: 24px }} }} .cnx-ui-btn {{ color: white }}</style>'
  + '<div class="cnx-ad-container"><cnx-lit-ui-template></cnx-lit-ui-template><button class="cnx-ui-btn" title="Pause (SPACE)">Pause (SPACE)</button>'
  + '<button class="cnx-ui-btn">Mute (M)</button><button class="cnx-close-button">Close Ad</button><span>Advertisement</span></div>';
root.querySelector('cnx-lit-ui-template').attachShadow({{mode:'open'}}).innerHTML = '<style>.cnx-skip{{display:none}}</style><span class="cnx-skip" hidden>Skip Ad in 5</span><span>Up next: Ad</span>';
</script></body></html>"#
    )
}

fn page(path: &str) -> Option<(Duration, &'static str, String)> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let n = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("n="))
        .unwrap_or("0")
        .to_string();
    let html = |body: String| Some((Duration::ZERO, "text/html; charset=utf-8", body));
    match route {
        // A listview's rows point back at the listview: the shape that broke
        // a JSON.stringify of page data.
        "/list" => html(format!(
            r#"<!doctype html><title>List {n}</title><body><h1>Listview {n}</h1><script>
const lv = {{ id: 'items', data: [] }};
for (let i = 0; i < 3; i++) lv.data.push({{ id: i + 1, name: 'row ' + (i + 1), parent: lv }});
lv.data[0].self = lv.data[0];
window.g_listviews = {{ items: lv }};
window.data = lv.data;
</script>"#
        )),
        // A search that lands on its one result by replacing itself shortly
        // after load.
        "/search" => html(format!(
            r#"<!doctype html><title>Search {n}</title><body><p>Searching for {n}...</p><script>
addEventListener('load', () => setTimeout(() => location.replace('/item?n={n}'), 30));
</script>"#
        )),
        "/item" => html(format!(
            "<!doctype html><title>Item {n}</title><body><h1>Item {n}</h1><p>Item {n} details</p>"
        )),
        // The document's root element leaves for a moment during load, as a
        // framework that rebuilds the whole document does.
        "/root-swap" => html(format!(
            r#"<!doctype html><title>Root {n}</title><body><h1>Root {n}</h1><script>
setTimeout(() => {{ const root = document.documentElement; document.removeChild(root);
  setTimeout(() => document.appendChild(root), 400); }}, 120);
</script>"#
        )),
        "/body-swap" => html(format!(
            r#"<!doctype html><title>Body {n}</title><body><h1>Body {n}</h1><script>
setTimeout(() => {{ const body = document.body; body.remove();
  setTimeout(() => document.documentElement.appendChild(body), 400); }}, 120);
</script>"#
        )),
        // Data only in a page global, 1.5 s after load: nothing in the DOM
        // changes, so DOM quiet says the page is ready long before.
        "/late-js" => html(
            r#"<!doctype html><title>Late</title><body><h1>Prices</h1><p>Loading prices</p><script>
setTimeout(() => { window.g_listviews = { items: { data: Array.from({length: 30}, (_, i) => ({id: i}))} }; }, 1500);
</script>"#
                .to_string(),
        ),
        // Rows rendered 2.5 s after load.
        "/late-dom" => html(
            r#"<!doctype html><title>Late DOM</title><body><h1>Prices</h1><table id=t></table><script>
setTimeout(() => { const t = document.getElementById('t'); window.g_listviews = { items: { data: [] } };
  for (let i = 0; i < 30; i++) { window.g_listviews.items.data.push({id: i}); t.insertAdjacentHTML('beforeend', '<tr id=row-' + i + '><td>Row ' + i + '</td></tr>'); } }, 2500);
</script>"#
                .to_string(),
        ),
        // Three chunks of ten rows, a second apart.
        "/chunks" => html(
            r#"<!doctype html><title>Chunks</title><body><h1>Prices</h1><table id=t></table><script>
window.g_listviews = { items: { data: [] } };
for (let c = 1; c <= 3; c++) setTimeout(() => { const t = document.getElementById('t');
  for (let i = 0; i < 10; i++) { const id = (c - 1) * 10 + i; window.g_listviews.items.data.push({id});
    t.insertAdjacentHTML('beforeend', '<tr id=row-' + id + '><td>Row ' + id + '</td></tr>'); } }, 1000 * c);
</script>"#
                .to_string(),
        ),
        // Data fetched from a slow endpoint.
        "/late-fetch" => html(
            r#"<!doctype html><title>Fetch</title><body><h1>Prices</h1><p>Loading prices</p><script>
fetch('/api/data').then(r => r.json()).then(d => { window.g_listviews = { items: { data: d } }; });
</script>"#
                .to_string(),
        ),
        "/api/data" => Some((
            Duration::from_millis(1500),
            "application/json",
            serde_json::to_string(&(0..30).map(|i| json!({"id": i})).collect::<Vec<_>>()).unwrap(),
        )),
        "/article" => html(article_page()),
        "/a" | "/b" => {
            let who = &route[1..];
            html(format!(
                "<!doctype html><title>{who} {n}</title><body><h1 id=who>page {who} {n}</h1><p>{} marker {who}</p>",
                "content ".repeat(20)
            ))
        }
        _ => None,
    }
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
                    // The request line, however the browser splits it.
                    let mut head = Vec::new();
                    let mut chunk = [0; 1024];
                    while !head.windows(2).any(|w| w == b"\r\n") && head.len() < 8192 {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let line = String::from_utf8_lossy(&head);
                    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
                    if std::env::var("SCRAPING_DEBUG").is_ok() {
                        eprintln!("fixture: GET {path}");
                    }
                    let (status, delay, kind, body) = match page(&path) {
                        Some((delay, kind, body)) => ("200 OK", delay, kind, body),
                        None => (
                            "404 Not Found",
                            Duration::ZERO,
                            "text/plain",
                            "not found".into(),
                        ),
                    };
                    tokio::time::sleep(delay).await;
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self { base, task }
    }
}

fn browser(dir: &std::path::Path) -> Browser {
    Browser::named("firefox".into())
        .unwrap()
        .with_profile(dir.join("profile"))
        .with_shots_in(dir.join("shots"))
        .with_headless(true)
}

/// Item 1: a navigation whose page replaces itself, right after an eval on the
/// previous page, and pages whose root or body is briefly missing.
async fn redirects(browser: &Browser, base: &str, reps: usize) -> Value {
    let mut report = serde_json::Map::new();
    for route in ["/search", "/root-swap", "/body-swap"] {
        let (mut ok, mut failures) = (0, Vec::new());
        for i in 0..reps {
            call(
                browser,
                json!({"action":"navigate","url":format!("{base}/list?n={i}"),"screenshot":false}),
            )
            .await;
            call(browser, json!({"action":"eval","script":"document.title"})).await;
            let out = call(
                browser,
                json!({"action":"navigate","url":format!("{base}{route}?n={i}"),"screenshot":false}),
            )
            .await;
            let landed = match route {
                "/search" => out.text.contains(&format!("url: {base}/item?n={i}")),
                _ => !out.is_error,
            };
            if !out.is_error && landed {
                ok += 1;
            } else {
                failures.push(out.text.lines().next().unwrap_or_default().to_string());
            }
        }
        failures.dedup();
        report.insert(
            route.into(),
            json!({"ok": ok, "reps": reps, "failures": failures}),
        );
    }
    Value::Object(report)
}

/// Item 2: page data whose rows point back at their container.
async fn cyclic(browser: &Browser, base: &str) -> Value {
    call(
        browser,
        json!({"action":"navigate","url":format!("{base}/list?n=1"),"screenshot":false}),
    )
    .await;
    let mut report = serde_json::Map::new();
    for (name, script) in [
        ("rows", "window.data"),
        ("listviews", "window.g_listviews"),
        ("stringified", "JSON.stringify(window.data)"),
    ] {
        let out = call(browser, json!({"action":"eval","script":script})).await;
        report.insert(
            name.into(),
            json!({"error": out.is_error, "result": result_line(&out).chars().take(240).collect::<String>()}),
        );
    }
    Value::Object(report)
}

const ROWS: &str = "((window.g_listviews && window.g_listviews.items.data.length) || 0)";

/// Item 3: how a scraper gets data that arrives after load. `strategy` is
/// what the caller does after navigating.
async fn late_data(browser: &Browser, base: &str, reps: usize) -> Value {
    let mut report = serde_json::Map::new();
    for route in ["/late-js", "/late-dom", "/chunks", "/late-fetch"] {
        let mut per = serde_json::Map::new();
        for strategy in [
            "immediate",
            "sleep_2000",
            "wait_for_selector",
            "wait_for_js",
        ] {
            if strategy == "wait_for_selector" && matches!(route, "/late-js" | "/late-fetch") {
                continue; // nothing visible to select
            }
            let (mut correct, mut errors, mut times) = (0, 0, Vec::new());
            for i in 0..reps {
                let started = Instant::now();
                let mut args = json!({"action":"navigate","url":format!("{base}{route}?n={i}"),"screenshot":false,"timeout_ms":8000});
                match strategy {
                    "wait_for_selector" => args["wait_for"] = json!({"selector":"#row-29"}),
                    "wait_for_js" => args["wait_for"] = json!({"js": format!("{ROWS} >= 30")}),
                    _ => {}
                }
                let out = call(browser, args).await;
                if out.is_error {
                    errors += 1;
                    continue;
                }
                if strategy == "sleep_2000" {
                    tokio::time::sleep(Duration::from_millis(2000)).await;
                }
                let rows = call(browser, json!({"action":"eval","script":ROWS})).await;
                let elapsed = started.elapsed().as_millis() as u64;
                if result_line(&rows) == "30" {
                    correct += 1;
                    times.push(elapsed);
                }
            }
            times.sort_unstable();
            per.insert(
                strategy.into(),
                json!({"correct": correct, "reps": reps, "errors": errors, "median_ms": times.get(times.len() / 2)}),
            );
        }
        report.insert(route.into(), Value::Object(per));
    }
    Value::Object(report)
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Precision: the share of returned words that belong to the article.
/// Recall: the share of article paragraphs returned whole.
fn text_quality(out: &str) -> Value {
    // The page's text, without the header line and the location lines after.
    let text = out
        .lines()
        .skip(1)
        .take_while(|line| !line.starts_with("url: "))
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.as_str();
    let article: std::collections::HashSet<String> = ARTICLE
        .iter()
        .flat_map(|p| words(p))
        .chain(words("Copper Ore prices"))
        .collect();
    let got = words(text);
    let inside = got.iter().filter(|w| article.contains(*w)).count();
    let precision = if got.is_empty() {
        0.0
    } else {
        inside as f64 / got.len() as f64
    };
    let recall = ARTICLE.iter().filter(|p| text.contains(*p)).count() as f64 / ARTICLE.len() as f64;
    let noise: Vec<&str> = [
        "[in <",
        "@media",
        "Pause (SPACE)",
        "We Care About Your Privacy",
        "List of Partners",
        "Copyright",
        "Sign In",
    ]
    .into_iter()
    .filter(|needle| text.contains(needle))
    .collect();
    json!({"precision": (precision * 100.0).round() / 100.0, "recall": recall, "words": got.len(), "noise": noise})
}

/// Item 4: the article page's text, whole and main-content only.
async fn text_noise(browser: &Browser, base: &str) -> Value {
    let nav = call(
        browser,
        json!({"action":"navigate","url":format!("{base}/article"),"screenshot":false}),
    )
    .await;
    if std::env::var("SCRAPING_DEBUG").is_ok() {
        eprintln!("navigate: {}", nav.text);
    }
    let mut report = serde_json::Map::new();
    for (name, args) in [
        ("text", json!({"action":"text"})),
        ("text_main", json!({"action":"text","filter":"main"})),
    ] {
        let out = call(browser, args).await;
        if std::env::var("SCRAPING_DEBUG").is_ok() {
            eprintln!("{name}:\n{}", out.text);
        }
        report.insert(
            name.into(),
            if out.is_error {
                json!({"error": out.text})
            } else {
                text_quality(&out.text)
            },
        );
    }
    Value::Object(report)
}

/// Item 5: two scripts scraping different pages at once through one browser.
/// `mode`: `shared` drives tab 0 as scripts did; `owned` stamps each script's calls
/// with its own owner; `own_tab` opens a tab per script.
async fn concurrent(browser: &Browser, base: &str, mode: &str, rounds: usize) -> Value {
    let worker = |who: &'static str| {
        let base = base.to_string();
        let mode = mode.to_string();
        async move {
            let (mut right, mut wrong, mut refused) = (0, 0, 0);
            let mut extra = json!({});
            if mode == "owned" {
                extra = json!({"owner": format!("script-{who}")});
            }
            if mode == "own_tab" {
                let opened = call(browser, json!({"action":"new_tab","screenshot":false})).await;
                if opened.is_error {
                    return json!({"error": opened.text.lines().next().unwrap_or_default()});
                }
                let index = opened
                    .text
                    .split("tab ")
                    .nth(1)
                    .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
                    .and_then(|s| s.parse::<u64>().ok())
                    .expect("new_tab names its index");
                extra = json!({"tab": index});
            }
            let with = |mut args: Value| {
                if let (Some(args), Some(extra)) = (args.as_object_mut(), extra.as_object()) {
                    args.extend(extra.clone());
                }
                args
            };
            for i in 0..rounds {
                let nav = call(browser, with(json!({"action":"navigate","url":format!("{base}/{who}?n={i}"),"screenshot":false,"timeout_ms":3000}))).await;
                if nav.is_error {
                    refused += 1;
                    continue;
                }
                for read in [
                    json!({"action":"eval","script":"document.getElementById('who').textContent"}),
                    json!({"action":"text"}),
                ] {
                    // Give the other script a chance to act in between.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let out = call(browser, with(read)).await;
                    if out.is_error {
                        refused += 1;
                    } else if out.text.contains(&format!("page {who} {i}")) {
                        right += 1;
                    } else {
                        wrong += 1;
                    }
                }
            }
            json!({"right": right, "wrong": wrong, "refused": refused})
        }
    };
    let (a, b) = tokio::join!(worker("a"), worker("b"));
    json!({"a": a, "b": b})
}

async fn session() -> (Fixture, tempfile::TempDir, Browser) {
    let fixture = Fixture::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = browser(dir.path());
    (fixture, dir, browser)
}

fn reps() -> usize {
    std::env::var("SCRAPING_REPS")
        .ok()
        .and_then(|r| r.parse().ok())
        .unwrap_or(3)
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn scraping_report() {
    let (fixture, _dir, browser) = session().await;
    let base = &fixture.base;
    let reps = reps();
    let only = std::env::var("SCRAPING_ONLY").unwrap_or_default();
    let want = |item: &str| only.is_empty() || only.split(',').any(|o| o == item);
    let mut report = serde_json::Map::new();
    if want("1") {
        report.insert("1_redirects".into(), redirects(&browser, base, reps).await);
    }
    if want("2") {
        report.insert("2_cyclic".into(), cyclic(&browser, base).await);
    }
    if want("3") {
        report.insert("3_late_data".into(), late_data(&browser, base, reps).await);
    }
    if want("4") {
        report.insert("4_text".into(), text_noise(&browser, base).await);
    }
    if want("5") {
        let mut five = serde_json::Map::new();
        for mode in ["shared", "owned", "own_tab"] {
            call(&browser, json!({"action":"close"})).await;
            five.insert(
                mode.into(),
                concurrent(&browser, base, mode, reps * 2).await,
            );
        }
        report.insert("5_concurrent".into(), Value::Object(five));
    }
    call(&browser, json!({"action":"close"})).await;
    println!(
        "SCRAPING_REPORT {}",
        serde_json::to_string_pretty(&Value::Object(report)).unwrap()
    );
}

/// The fixture answers without a browser: a fast route, a slow one and a 404.
#[tokio::test]
async fn fixture_serves_pages_over_loopback() {
    let fixture = Fixture::start().await;
    let get = |path: &'static str| {
        let base = fixture.base.clone();
        async move {
            let mut s = tokio::net::TcpStream::connect(base.trim_start_matches("http://"))
                .await
                .unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: fixture\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut got = String::new();
            s.read_to_string(&mut got).await.unwrap();
            got
        }
    };
    let list = tokio::time::timeout(Duration::from_secs(10), get("/list?n=7"))
        .await
        .unwrap();
    assert!(
        list.starts_with("HTTP/1.1 200") && list.contains("Listview 7"),
        "{list}"
    );
    let missing = tokio::time::timeout(Duration::from_secs(10), get("/nope"))
        .await
        .unwrap();
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn client_redirects_and_missing_roots_do_not_fail_readiness() {
    let (fixture, _dir, browser) = session().await;
    let report = redirects(&browser, &fixture.base, 3).await;
    call(&browser, json!({"action":"close"})).await;
    for route in ["/search", "/root-swap", "/body-swap"] {
        assert_eq!(report[route]["ok"], 3, "{route}: {report}");
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn cyclic_page_data_is_marked_and_stringify_failures_say_what_to_do() {
    let (fixture, _dir, browser) = session().await;
    let report = cyclic(&browser, &fixture.base).await;
    call(&browser, json!({"action":"close"})).await;
    for value in ["rows", "listviews"] {
        assert_eq!(report[value]["error"], false, "{report}");
        assert!(
            report[value]["result"]
                .as_str()
                .unwrap()
                .contains("[circular]"),
            "{report}"
        );
    }
    let stringified = report["stringified"]["result"].as_str().unwrap();
    assert!(
        stringified.contains("cyclic") && stringified.contains("Return the value itself"),
        "{report}"
    );
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn wait_for_js_gets_late_and_chunked_data_without_sleeping() {
    let (fixture, _dir, browser) = session().await;
    for route in ["/late-js", "/chunks"] {
        let started = Instant::now();
        let out = call(
            &browser,
            json!({"action":"navigate","url":format!("{}{route}",fixture.base),"screenshot":false,"wait_for":{"js":format!("{ROWS} >= 30")}}),
        )
        .await;
        assert!(
            out.text.contains("readiness: ready; timed_out: false"),
            "{route}: {}",
            out.text
        );
        let rows = call(&browser, json!({"action":"eval","script":ROWS})).await;
        assert_eq!(result_line(&rows), "30", "{route}");
        assert!(started.elapsed() < Duration::from_secs(8), "{route}");
    }
    // A condition that names a global the page never defines times out as
    // unmatched; one that does not parse is refused.
    let never = call(
        &browser,
        json!({"action":"eval","script":"1","wait_for":{"js":"window.notThere.length"},"timeout_ms":1200}),
    )
    .await;
    assert!(
        never.text.contains("last_observed_condition: unmatched"),
        "{}",
        never.text
    );
    let broken = call(
        &browser,
        json!({"action":"eval","script":"1","wait_for":{"js":"(("}}),
    )
    .await;
    assert!(
        broken.is_error && broken.text.contains("invalid wait_for js"),
        "{}",
        broken.text
    );
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn main_text_is_the_article_and_page_text_drops_component_styles() {
    let (fixture, _dir, browser) = session().await;
    let report = text_noise(&browser, &fixture.base).await;
    call(&browser, json!({"action":"close"})).await;
    let main = &report["text_main"];
    assert_eq!(main["recall"], 1.0, "{report}");
    assert!(main["precision"].as_f64().unwrap() >= 0.95, "{report}");
    assert_eq!(main["noise"], json!([]), "{report}");
    let page = &report["text"];
    assert_eq!(page["recall"], 1.0, "{report}");
    assert!(
        !page["noise"].as_array().unwrap().contains(&json!("@media")),
        "{report}"
    );
}

#[tokio::test]
#[ignore = "needs a real Firefox; loopback fixtures only"]
async fn concurrent_scripts_never_read_each_others_pages() {
    let (fixture, _dir, browser) = session().await;
    let owned = concurrent(&browser, &fixture.base, "owned", 4).await;
    call(&browser, json!({"action":"close"})).await;
    let own_tab = concurrent(&browser, &fixture.base, "own_tab", 4).await;
    call(&browser, json!({"action":"close"})).await;
    for who in ["a", "b"] {
        assert_eq!(owned[who]["wrong"], 0, "owned: {owned}");
        assert_eq!(own_tab[who]["wrong"], 0, "own tab: {own_tab}");
        assert_eq!(own_tab[who]["refused"], 0, "own tab: {own_tab}");
        assert_eq!(own_tab[who]["right"], 8, "own tab: {own_tab}");
    }
}
