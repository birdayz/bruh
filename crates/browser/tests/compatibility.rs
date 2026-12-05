//! Local-only Firefox compatibility regressions. No user profile or merchant site.
//!
//! `cargo test -p bruh-browser --test compatibility -- --ignored --nocapture`
#![cfg(unix)]

use bruh_browser::Browser;
use bruh_core::tool::{Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const WINDOW_PROBE: &str = r#"function windowProbe() {
    const d = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver');
    const invalidReceivers = [undefined, null, {}, Navigator.prototype,
        Object.create(Navigator.prototype), new Proxy(navigator, {})].map(receiver => {
        try { d.get.call(receiver); return 'accepted'; }
        catch (error) { return error.name; }
    });
    return {
        value: navigator.webdriver, own: Object.hasOwn(navigator, 'webdriver'),
        enumerable: d.enumerable, configurable: d.configurable, setter: typeof d.set,
        getterName: d.get.name, getterLength: d.get.length,
        getterSource: Function.prototype.toString.call(d.get),
        getterOwnKeys: Reflect.ownKeys(d.get),
        getterPrototype: Object.getPrototypeOf(d.get) === Function.prototype,
        invalidReceivers,
        unrelated: {
            toString: Function.prototype.toString.toString(),
            worker: Function.prototype.toString.call(Worker),
            sharedWorker: Function.prototype.toString.call(SharedWorker),
            userAgent: navigator.userAgent, platform: navigator.platform,
            userAgentGetter: Function.prototype.toString.call(
                Object.getOwnPropertyDescriptor(Navigator.prototype, 'userAgent').get),
        },
    };
}"#;

const WORKER_PROBE: &str = r#"const observed = {
    global: self.constructor.name,
    has: 'webdriver' in navigator,
    own: Object.hasOwn(navigator, 'webdriver'),
    prototypeOwn: Object.hasOwn(WorkerNavigator.prototype, 'webdriver'),
    type: typeof navigator.webdriver,
    value: navigator.webdriver === undefined ? null : navigator.webdriver,
};
if (typeof SharedWorkerGlobalScope !== 'undefined' && self instanceof SharedWorkerGlobalScope) {
    onconnect = event => { event.ports[0].postMessage(observed); event.ports[0].close(); };
} else {
    postMessage(observed);
}"#;

fn page(cross_origin: &str) -> String {
    format!(
        r#"<!doctype html><title>Local compatibility fixture</title><body><script>
        {WINDOW_PROBE}
        const first = windowProbe();
        const reports = new Map();
        addEventListener('message', event => {{
            if (event.data?.kind === 'realm') reports.get(event.data.label)?.(event.data.probe);
        }});
        function frame(label, src) {{
            return new Promise(resolve => {{
                reports.set(label, resolve);
                const element = document.createElement('iframe');
                element.name = label;
                if (label === 'srcdoc') element.srcdoc = src;
                else element.src = src;
                document.body.append(element);
            }});
        }}
        const frameSource = {frame_source};
        const frames = Promise.all([
            frame('same', '/frame'), frame('cross', '{cross_origin}/frame'),
            frame('srcdoc', frameSource),
        ]);
        function worker(shared) {{
            return new Promise((resolve, reject) => {{
                const instance = shared ? new SharedWorker('/worker.js') : new Worker('/worker.js');
                const port = shared ? instance.port : instance;
                const timer = setTimeout(() => reject(new Error('worker report timed out')), 10000);
                port.onmessage = event => {{
                    clearTimeout(timer);
                    if (shared) port.close(); else instance.terminate();
                    resolve(event.data);
                }};
                instance.onerror = () => reject(new Error('local worker failed'));
                if (shared) port.start();
            }});
        }}
        (async () => {{
            const [frameProbes, dedicated, shared] = await Promise.all([frames, worker(false), worker(true)]);
            const same = document.querySelector('iframe[name=same]').contentWindow;
            const getter = Object.getOwnPropertyDescriptor(Navigator.prototype, 'webdriver').get;
            const frameGetter = Object.getOwnPropertyDescriptor(same.Navigator.prototype, 'webdriver').get;
            return {{ first, frames: frameProbes, dedicated, shared, crossRealm: {{
                topGetterOnFrame: getter.call(same.navigator),
                frameGetterOnTop: frameGetter.call(navigator),
                topSourceViaFrame: same.Function.prototype.toString.call(getter),
                frameSourceViaTop: Function.prototype.toString.call(frameGetter),
            }} }};
        }})().catch(error => ({{error: String(error)}})).then(report =>
            fetch('/report', {{method: 'POST', body: JSON.stringify(report)}}));
        </script>"#,
        frame_source = json!(frame_page()).to_string().replace("</", "<\\/"),
    )
}

fn frame_page() -> String {
    format!(
        "<!doctype html><script>{WINDOW_PROBE}\
         parent.postMessage({{kind:'realm', label:window.name, probe:windowProbe()}}, '*');</script>"
    )
}

struct Server {
    origin: String,
    reports: mpsc::UnboundedReceiver<Value>,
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
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let page = page(&format!("http://localhost:{port}"));
        let (tx, reports) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let page = page.clone();
                        let tx = tx.clone();
                        requests.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(10), async {
                                let mut bytes = Vec::new();
                                let mut buffer = [0; 4096];
                                let (head_end, length) = loop {
                                    let count = socket.read(&mut buffer).await?;
                                    if count == 0 || bytes.len() > 65536 {
                                        return Ok::<_, std::io::Error>(());
                                    }
                                    bytes.extend_from_slice(&buffer[..count]);
                                    if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                                        let head = String::from_utf8_lossy(&bytes[..end]);
                                        let length = head.lines().find_map(|line| {
                                            let (key, value) = line.split_once(':')?;
                                            key.eq_ignore_ascii_case("content-length")
                                                .then(|| value.trim().parse::<usize>().unwrap())
                                        }).unwrap_or(0);
                                        break (end + 4, length);
                                    }
                                };
                                while bytes.len() < head_end + length {
                                    let count = socket.read(&mut buffer).await?;
                                    if count == 0 { return Ok(()); }
                                    bytes.extend_from_slice(&buffer[..count]);
                                    assert!(bytes.len() < 65536);
                                }
                                let frame = frame_page();
                                let (content_type, body) = if bytes.starts_with(b"POST /report ") {
                                    tx.send(serde_json::from_slice(&bytes[head_end..head_end + length]).unwrap()).unwrap();
                                    ("text/plain", "ok")
                                } else if bytes.starts_with(b"GET /worker.js ") {
                                    ("text/javascript", WORKER_PROBE)
                                } else if bytes.starts_with(b"GET /frame ") {
                                    ("text/html", &*frame)
                                } else {
                                    ("text/html", &*page)
                                };
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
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
            origin,
            reports,
            task,
        }
    }

    async fn report(&mut self) -> Value {
        let report = tokio::time::timeout(Duration::from_secs(60), self.reports.recv())
            .await
            .expect("local Firefox fixture did not report")
            .unwrap();
        assert!(report.get("error").is_none(), "{report}");
        report
    }
}

async fn call(browser: &Browser, args: Value) {
    match browser
        .run(args.clone(), &ToolCtx { cwd: ".".into() })
        .await
    {
        ToolOut::Done(done) => assert!(!done.is_error, "{args}: {}", done.text),
        ToolOut::Deferred(_) => panic!("browser action unexpectedly deferred"),
    }
}

fn assert_report(report: &Value, webdriver: bool) {
    for (kind, global) in [
        ("dedicated", "DedicatedWorkerGlobalScope"),
        ("shared", "SharedWorkerGlobalScope"),
    ] {
        assert_eq!(
            report[kind],
            json!({
                "global": global, "has": false, "own": false,
                "prototypeOwn": false, "type": "undefined", "value": null,
            }),
            "{kind} worker must keep Firefox's absent webdriver surface"
        );
    }
    let frames = report["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 3, "{report}");
    for probe in std::iter::once(&report["first"]).chain(frames) {
        assert_eq!(probe["value"], webdriver, "{probe}");
        assert_eq!(probe["own"], false);
        assert_eq!(probe["enumerable"], true);
        assert_eq!(probe["configurable"], true);
        assert_eq!(probe["setter"], "undefined");
        assert_eq!(probe["getterName"], "get webdriver");
        assert_eq!(probe["getterLength"], 0);
        assert_eq!(probe["getterOwnKeys"], json!(["name", "length"]));
        assert_eq!(probe["getterPrototype"], true);
        assert_eq!(
            probe["invalidReceivers"],
            json!([
                "TypeError",
                "TypeError",
                "TypeError",
                "TypeError",
                "TypeError",
                "TypeError"
            ])
        );
        assert_eq!(
            probe["getterSource"].as_str().unwrap(),
            "function webdriver() {\n    [native code]\n}",
            "{probe}"
        );
        assert_eq!(probe["unrelated"], report["first"]["unrelated"]);
        assert_eq!(
            probe["unrelated"]["toString"].as_str().unwrap(),
            "function toString() {\n    [native code]\n}",
            "{probe}"
        );
        for key in ["worker", "sharedWorker", "userAgentGetter"] {
            assert!(
                probe["unrelated"][key]
                    .as_str()
                    .unwrap()
                    .contains("[native code]")
            );
        }
    }
    assert_eq!(report["crossRealm"]["topGetterOnFrame"], webdriver);
    assert_eq!(report["crossRealm"]["frameGetterOnTop"], webdriver);
    let expected_cross_source = if webdriver {
        // Native getter in raw Firefox; in managed Firefox, cross-realm
        // Function.prototype.toString returns the same native string.
        "function webdriver() {\n    [native code]\n}"
    } else {
        "function webdriver() {\n    [native code]\n}"
    };
    for key in ["topSourceViaFrame", "frameSourceViaTop"] {
        assert_eq!(
            report["crossRealm"][key].as_str().unwrap(),
            expected_cross_source,
            "{report}"
        );
    }
}

struct RawFirefox(tokio::process::Child);

impl Drop for RawFirefox {
    fn drop(&mut self) {
        // Like the production launcher, clean up content processes too.
        if let Some(pid) = self
            .0
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .filter(|pid| *pid > 1)
        {
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

#[tokio::test]
#[ignore = "needs a real Firefox; synthetic profile and loopback only"]
async fn raw_firefox_worker_navigators_have_no_webdriver() {
    let mut server = Server::start().await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("user.js"),
        "user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
         user_pref(\"browser.aboutwelcome.enabled\", false);\n\
         user_pref(\"datareporting.policy.dataSubmissionEnabled\", false);\n",
    )
    .unwrap();
    let binary = std::env::var_os("BRUH_FIREFOX").unwrap_or_else(|| "firefox".into());
    // Deliberately no bruh preload or BiDi script: observe the native surfaces
    // under the same remote-debugging flag that enables window.webdriver.
    let _firefox = RawFirefox(
        tokio::process::Command::new(binary)
            .args(["--headless", "--no-remote", "--new-instance", "--profile"])
            .arg(profile.path())
            .args(["--remote-debugging-port", "0"])
            .arg(format!("{}/", server.origin))
            .process_group(0)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start independent Firefox"),
    );
    let report = server.report().await;
    println!("raw Firefox: {report}");
    assert_report(&report, true);
}

async fn check_compatibility(headless: bool) {
    let mut server = Server::start().await;
    let dir = tempfile::tempdir().unwrap();
    let browser = Browser::detect()
        .expect("Firefox required; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(headless)
        .with_shots_in(dir.path().join("shots"));
    call(
        &browser,
        json!({"action":"navigate", "url":format!("{}/", server.origin), "screenshot":false}),
    )
    .await;
    let report = server.report().await;
    println!("managed Firefox (headless={headless}): {report}");
    assert_report(&report, false);
    call(&browser, json!({"action":"close"})).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox; synthetic profile and loopback only"]
async fn compatibility_preserves_native_getter_and_worker_surfaces_headless() {
    check_compatibility(true).await;
}

#[tokio::test]
#[ignore = "needs a real Firefox and display; synthetic profile and loopback only"]
async fn compatibility_preserves_native_getter_and_worker_surfaces_headful() {
    check_compatibility(false).await;
}
