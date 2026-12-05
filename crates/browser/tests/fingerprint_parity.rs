//! End-to-end fingerprint parity contract test: plain headless Firefox vs
//! bruh-driven headless Firefox on the probe fixture over loopback.
//!
//! `cargo test -p bruh-browser --test fingerprint_parity -- --ignored --nocapture`
#![cfg(unix)]

use bruh_browser::Browser;
use bruh_core::tool::{Tool, ToolCtx, ToolOut};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const PROBE_HTML: &str = include_str!("fixtures/probe/probe.html");

const FRAME_HTML: &str = r#"<!doctype html><script>
const wdIntrospect = win => {
  const Nav = win.Navigator;
  const nav = win.navigator;
  const FnToStr = win.Function.prototype.toString;
  const d = win.Object.getOwnPropertyDescriptor(Nav.prototype, 'webdriver');
  const g = d && d.get;
  const invokeWd = rcv => {
    try {
      g.call(rcv);
      return { status: 'accepted' };
    } catch (e) {
      return {
        status: 'threw',
        name: e.name,
        message: e.message,
        stackLines: typeof e.stack === 'string' ? e.stack.split('\n').length : -1,
        firstFramePrefix: typeof e.stack === 'string' ? e.stack.split('\n')[0].split('@')[0] : '',
        hasApplyFrame: typeof e.stack === 'string' && /(^|\n)apply@/.test(e.stack),
      };
    }
  };
  return {
    value: nav.webdriver,
    own: win.Object.hasOwn(nav, 'webdriver'),
    descriptorKeys: d ? win.Object.keys(d) : null,
    enumerable: d?.enumerable,
    configurable: d?.configurable,
    hasSet: d ? ('set' in d) : false,
    setterType: d ? typeof d.set : null,
    getterType: typeof g,
    getterString: String(g),
    getterToString: g?.toString(),
    getterFnToStringCall: g ? FnToStr.call(g) : null,
    getterName: g?.name,
    getterNameDesc: g ? win.Object.getOwnPropertyDescriptor(g, 'name') : null,
    getterLength: g?.length,
    getterLengthDesc: g ? win.Object.getOwnPropertyDescriptor(g, 'length') : null,
    getterOwnKeys: g ? win.Reflect.ownKeys(g) : null,
    getterProtoIsFnProto: g ? win.Object.getPrototypeOf(g) === win.Function.prototype : null,
    hasToSource: 'toSource' in win.Function.prototype,
    getterToSourceType: typeof g?.toSource,
    fnToStringToString: FnToStr.toString(),
    fnToStringCallSelf: FnToStr.call(FnToStr),
    fnToStringName: FnToStr.name,
    fnToStringLength: FnToStr.length,
    fnToStringOwnKeys: win.Reflect.ownKeys(FnToStr),
    fnToStringProtoIsFnProto: win.Object.getPrototypeOf(FnToStr) === win.Function.prototype,
    fnToStringDesc: (() => {
      const desc = win.Object.getOwnPropertyDescriptor(win.Function.prototype, 'toString');
      return desc ? { hasValue: typeof desc.value === 'function', writable: desc.writable, enumerable: desc.enumerable, configurable: desc.configurable } : null;
    })(),
    illegalReceivers: [undefined, null, {}, Nav.prototype, win.Object.create(Nav.prototype), new win.Proxy(nav, {})].map(invokeWd),
  };
};
parent.postMessage({ __probeFrame: true, label: window.name, data: wdIntrospect(window) }, '*');
</script>"#;

const WORKER_JS: &str = r#"postMessage({
  global: self.constructor.name,
  has: 'webdriver' in navigator,
  own: Object.hasOwn(navigator, 'webdriver'),
  prototypeOwn: Object.hasOwn(WorkerNavigator.prototype, 'webdriver'),
  type: typeof navigator.webdriver,
  value: navigator.webdriver === undefined ? null : navigator.webdriver,
});"#;

struct Server {
    origin: String,
    reports: mpsc::UnboundedReceiver<(String, Value)>,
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
        let (tx, reports) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut requests = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (mut socket, _) = accepted.unwrap();
                        let tx = tx.clone();
                        requests.spawn(async move {
                            let _ = tokio::time::timeout(Duration::from_secs(15), async {
                                let mut bytes = Vec::new();
                                let mut buffer = [0; 4096];
                                let (head_end, length) = loop {
                                    let count = socket.read(&mut buffer).await?;
                                    if count == 0 || bytes.len() > 262_144 {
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
                                    assert!(bytes.len() < 262_144);
                                }
                                let head = String::from_utf8_lossy(&bytes[..head_end]);
                                let path = head
                                    .lines()
                                    .next()
                                    .and_then(|line| line.split_whitespace().nth(1))
                                    .unwrap_or("/");
                                let (content_type, body) = if let Some(rest) = path.strip_prefix("/report") {
                                    let mode = rest.split("mode=").nth(1).unwrap_or("unknown").to_string();
                                    let payload: Value = serde_json::from_slice(&bytes[head_end..head_end + length]).unwrap();
                                    tx.send((mode, payload)).unwrap();
                                    ("text/plain", "ok")
                                } else if path.starts_with("/worker.js") {
                                    ("text/javascript", WORKER_JS)
                                } else if path.starts_with("/frame") {
                                    ("text/html; charset=utf-8", FRAME_HTML)
                                } else {
                                    ("text/html; charset=utf-8", PROBE_HTML)
                                };
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            origin,
            reports,
            task,
        }
    }

    async fn report(&mut self) -> (String, Value) {
        tokio::time::timeout(Duration::from_secs(60), self.reports.recv())
            .await
            .expect("probe page did not report within 60s")
            .unwrap()
    }
}

struct PlainFirefox(tokio::process::Child);

impl Drop for PlainFirefox {
    fn drop(&mut self) {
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

async fn call(browser: &Browser, args: Value) -> bruh_core::tool::Done {
    match browser
        .run(args.clone(), &ToolCtx { cwd: ".".into() })
        .await
    {
        ToolOut::Done(done) => {
            assert!(!done.is_error, "{args}: {}", done.text);
            done
        }
        ToolOut::Deferred(_) => panic!("browser action unexpectedly deferred"),
    }
}

fn sorted_props(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .filter(|k| k != "__probe" && k.parse::<usize>().is_err())
        .collect()
}

fn png_size(path: &std::path::Path) -> (u32, u32) {
    let bytes = std::fs::read(path).unwrap();
    assert!(bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n");
    (
        u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
        u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
    )
}

#[tokio::test]
#[ignore = "needs a real Firefox"]
async fn headless_firefox_matches_plain_firefox_fingerprint_and_window_invariants() {
    let mut server = Server::start().await;

    // (a) Plain headless Firefox: no remote agent, fresh temporary profile.
    let plain_profile = tempfile::tempdir().unwrap();
    let binary = std::env::var_os("BRUH_FIREFOX").unwrap_or_else(|| "firefox".into());
    let plain_url = format!("{}/#plain", server.origin);
    let plain_proc = PlainFirefox(
        tokio::process::Command::new(binary)
            .args(["--headless", "--no-remote", "--profile"])
            .arg(plain_profile.path())
            .args(["--new-instance", &plain_url])
            .process_group(0)
            .kill_on_drop(true)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("launch plain headless Firefox"),
    );
    let (plain_mode, plain) = server.report().await;
    assert_eq!(plain_mode, "plain");
    drop(plain_proc);
    println!("plain headless: {plain}");

    // (b) bruh-driven headless Firefox on the exact same probe page.
    let dir = tempfile::tempdir().unwrap();
    let shots = dir.path().join("shots");
    let browser = Browser::detect()
        .expect("Firefox required; set BRUH_FIREFOX")
        .with_profile(dir.path().join("profile"))
        .with_headless(true)
        .with_shots_in(shots.clone());
    call(
        &browser,
        json!({
            "action": "navigate",
            "url": format!("{}/#bruh", server.origin),
            "screenshot": false
        }),
    )
    .await;
    let (bruh_mode, bruh) = server.report().await;
    assert_eq!(bruh_mode, "bruh");
    println!("bruh headless: {bruh}");

    // 1. WebDriver getter & Function.prototype.toString introspection identical to plain.
    assert_eq!(bruh["webdriver"], false);
    assert_eq!(
        bruh["wd"], plain["wd"],
        "top-level webdriver introspection mismatch"
    );
    assert_eq!(
        bruh["syncBlankFrame"], plain["syncBlankFrame"],
        "sync about:blank iframe & cross-realm introspection mismatch"
    );
    assert_eq!(
        bruh["frames"], plain["frames"],
        "iframe (same, srcdoc, sandboxed, cross) introspection mismatch"
    );
    assert_eq!(
        bruh["worker"], plain["worker"],
        "worker navigator surface mismatch"
    );

    // 1b. Nothing only a driven Firefox does: no logged value is read, no
    // window opens without a click, permissions are the real ones.
    assert_eq!(bruh["consoleReads"], 0, "logged values were read");
    for probe in [
        "consoleReads",
        "popupWithoutClick",
        "perm_geolocation",
        "perm_camera",
        "perm_microphone",
        "perm_persistent-storage",
        "perm_push",
        "orientationLock",
    ] {
        assert_eq!(
            bruh[probe], plain[probe],
            "{probe} differs from plain Firefox"
        );
    }

    // 2. Zero page-visible tool globals on initial load.
    assert_eq!(bruh["windowKeys"], "");
    assert_eq!(
        sorted_props(&bruh["windowOwnProps"]),
        sorted_props(&plain["windowOwnProps"]),
        "window own properties differ from plain Firefox"
    );

    // 3. Real window sizing: outer >= inner (+ chrome), screen > outer, dpr == 1.
    assert_eq!(bruh["dpr"], 1);
    let inner = bruh["inner"].as_array().unwrap();
    let outer = bruh["outer"].as_array().unwrap();
    let screen = bruh["screen"].as_array().unwrap();
    let iw = inner[0].as_u64().unwrap();
    let ih = inner[1].as_u64().unwrap();
    let ow = outer[0].as_u64().unwrap();
    let oh = outer[1].as_u64().unwrap();
    let sw = screen[0].as_u64().unwrap();
    let sh = screen[1].as_u64().unwrap();
    assert_eq!((iw, ih), (1280, 800));
    assert!(
        ow >= iw && oh > ih,
        "outer ({ow}x{oh}) must exceed inner ({iw}x{ih}) with chrome"
    );
    assert!(
        oh - ih >= 40,
        "expected realistic chrome delta, got {}",
        oh - ih
    );
    assert!(
        sw > ow && sh > oh,
        "screen ({sw}x{sh}) must be larger than outer ({ow}x{oh})"
    );

    // 4. Focus parity.
    assert_eq!(bruh["hasFocus"], true, "document.hasFocus() must be true");
    assert_eq!(bruh["visibility"], "visible");

    // 5. Headless desktop pointer capabilities parity.
    assert_eq!(
        bruh["hoverFine"],
        json!([true, true]),
        "headless must match desktop (hover:hover) and (pointer:fine)"
    );

    // 6. First navigation history length.
    assert_eq!(
        bruh["historyLen"], 1,
        "first navigation must have history.length === 1"
    );

    // Verify sandbox isolation AFTER exercising read_page, text, console, screenshot, and set_viewport.
    call(&browser, json!({ "action": "read_page" })).await;
    call(&browser, json!({ "action": "text" })).await;
    call(&browser, json!({ "action": "console" })).await;
    let dims_before_shot1 = call(
        &browser,
        json!({ "action": "eval", "script": "[innerWidth, innerHeight, outerWidth, outerHeight]" }),
    )
    .await
    .code_value(false)
    .unwrap();
    let d1 = dims_before_shot1["value"].as_array().unwrap();
    let expected_shot1 = (
        u32::try_from(d1[0].as_u64().unwrap()).unwrap(),
        u32::try_from(d1[1].as_u64().unwrap()).unwrap(),
    );
    assert!(d1[2].as_u64().unwrap() >= d1[0].as_u64().unwrap());
    assert!(d1[3].as_u64().unwrap() > d1[1].as_u64().unwrap());
    let shot1 = call(&browser, json!({ "action": "screenshot" })).await;
    let shot1_path = shot1
        .text
        .lines()
        .find_map(|l| l.strip_prefix("screenshot: "))
        .and_then(|rest| rest.rsplit_once(" (").map(|(p, _)| p))
        .unwrap_or_else(|| panic!("missing screenshot path: {}", shot1.text));
    assert_eq!(png_size(std::path::Path::new(shot1_path)), expected_shot1);

    let after_tools = call(
        &browser,
        json!({ "action": "eval", "script": "Object.getOwnPropertyNames(window)" }),
    )
    .await
    .code_value(false)
    .unwrap();
    assert_eq!(
        sorted_props(&after_tools["value"]),
        sorted_props(&plain["windowOwnProps"]),
        "tool actions leaked page-visible window globals"
    );

    // Verify set_viewport resizes the actual window (not viewport emulation).
    call(
        &browser,
        json!({ "action": "set_viewport", "viewport": "1024x768" }),
    )
    .await;
    let resized = call(
        &browser,
        json!({ "action": "eval", "script": "[innerWidth, innerHeight, outerWidth, outerHeight, screen.width, screen.height]" }),
    )
    .await
    .code_value(false)
    .unwrap();
    let r = resized["value"].as_array().unwrap();
    let riw = r[0].as_u64().unwrap();
    let rih = r[1].as_u64().unwrap();
    let row = r[2].as_u64().unwrap();
    let roh = r[3].as_u64().unwrap();
    let rsw = r[4].as_u64().unwrap();
    let rsh = r[5].as_u64().unwrap();
    assert_eq!((riw, rih), (1024, 768));
    assert!(row >= riw && roh > rih);
    assert!(rsw > row && rsh > roh);

    let shot2 = call(&browser, json!({ "action": "screenshot" })).await;
    let shot2_path = shot2
        .text
        .lines()
        .find_map(|l| l.strip_prefix("screenshot: "))
        .and_then(|rest| rest.rsplit_once(" (").map(|(p, _)| p))
        .unwrap_or_else(|| panic!("missing screenshot path: {}", shot2.text));
    assert_eq!(png_size(std::path::Path::new(shot2_path)), (1024, 768));

    call(&browser, json!({ "action": "close" })).await;
}
